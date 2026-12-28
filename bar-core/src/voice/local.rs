use super::wav::{pcm16_to_wav, resample_i16_to_16k};
use super::{SttEngine, TtsEngine};
use crate::config::{SttLocalConfig, TtsLocalConfig};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;
use tracing::{info, warn};

pub struct LocalStt {
    http: Client,
    base_url: String,
    language: String,
}

impl LocalStt {
    pub fn new(cfg: &SttLocalConfig) -> Result<Self> {
        Ok(Self {
            http: Client::new(),
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            language: cfg.language.clone(),
        })
    }
}

#[async_trait]
impl SttEngine for LocalStt {
    async fn transcribe(&self, pcm_16k_mono: &[u8]) -> Result<String> {
        let wav = pcm16_to_wav(pcm_16k_mono, 16000);
        let part = reqwest::multipart::Part::bytes(wav)
            .file_name("audio.wav")
            .mime_str("audio/wav")?;
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("language", self.language.clone())
            .text("response_format", "json")
            .text("no_context", "true");
        let url = format!("{}/inference", self.base_url);
        let resp = self.http.post(&url).multipart(form).send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(anyhow!("local stt {status}: {body}"));
        }
        // whisper.cpp server returns {"text":"..."} or plain text
        let text = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
            v.get("text")
                .and_then(|x| x.as_str())
                .map(|t| t.trim().to_string())
                .unwrap_or_else(|| body.trim().to_string())
        } else {
            body.trim().to_string()
        };
        Ok(text)
    }
}

pub struct LocalTts {
    binary: PathBuf,
    model_path: PathBuf,
}
impl LocalTts {
    pub fn new(cfg: &TtsLocalConfig) -> Result<Self> {
        let model = PathBuf::from(&cfg.model_dir).join(format!("{}.onnx", cfg.voice));
        Ok(Self {
            binary: PathBuf::from(&cfg.binary_path),
            model_path: model,
        })
    }
}

#[async_trait]
impl TtsEngine for LocalTts {
    async fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        if !self.binary.exists() {
            warn!(path = %self.binary.display(), "piper binary missing — returning silence");
            return Ok(vec![0u8; 16000 * 2]); // 1s silence
        }
        let dir = tempfile::tempdir()?;
        let out_wav = dir.path().join("out.wav");
        let mut child = Command::new(&self.binary)
            .arg("--model")
            .arg(&self.model_path)
            .arg("--output_file")
            .arg(&out_wav)
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("OMP_NUM_THREADS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn piper")?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(text.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
        }
        let output = child.wait_with_output().await?;
        if !output.status.success() || !out_wav.exists() {
            let err = String::from_utf8_lossy(&output.stderr);
            let short: String = err.chars().take(300).collect();
            return Err(anyhow!("piper failed ({}): {short}", output.status));
        }
        let wav = tokio::fs::read(&out_wav).await?;
        let pcm = parse_wav_to_i16(&wav)?;
        let rate = wav_sample_rate(&wav).unwrap_or(22050);
        info!(src_rate = rate, "piper synth ok");
        Ok(resample_i16_to_16k(&pcm, rate))
    }
}

/// Piper's own HTTP server (`python -m piper_tts.http_server`) holds the voice in
/// memory, so an answer costs one synthesis instead of a Python interpreter, an
/// ONNX model load and a phonemizer for every sentence — measured here at 1,2 s
/// warm against 3,2 s cold and 8,5 s under load.
pub struct PiperHttpTts {
    http: Client,
    url: String,
}

impl PiperHttpTts {
    pub fn new(cfg: &TtsLocalConfig) -> Result<Self> {
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(anyhow!("tts.local.base_url is empty"));
        }
        Ok(Self {
            http: Client::new(),
            url: format!("{base}/synthesize"),
        })
    }
}

#[async_trait]
impl TtsEngine for PiperHttpTts {
    async fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        let started = std::time::Instant::now();
        let resp = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await
            .context("piper http server unreachable")?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            let short: String = String::from_utf8_lossy(&body).chars().take(200).collect();
            return Err(anyhow!("local tts {status}: {short}"));
        }
        let pcm = parse_wav_to_i16(&body)?;
        let rate = wav_sample_rate(&body).unwrap_or(22050);
        info!(
            src_rate = rate,
            ms = started.elapsed().as_millis(),
            "piper http synth ok"
        );
        Ok(resample_i16_to_16k(&pcm, rate))
    }
}

fn wav_sample_rate(wav: &[u8]) -> Option<u32> {
    if wav.len() < 28 {
        return None;
    }
    Some(u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]))
}

fn parse_wav_to_i16(wav: &[u8]) -> Result<Vec<i16>> {
    let data_pos = wav
        .windows(4)
        .position(|w| w == b"data")
        .ok_or_else(|| anyhow!("no data chunk"))?;
    let start = data_pos + 8;
    if start >= wav.len() {
        return Err(anyhow!("bad wav"));
    }
    let pcm = &wav[start..];
    Ok(pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn cfg(base_url: &str) -> TtsLocalConfig {
        TtsLocalConfig {
            binary_path: String::new(),
            model_dir: String::new(),
            voice: String::new(),
            base_url: base_url.to_string(),
        }
    }

    async fn serve_wav(wav: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: audio/wav\r\ncontent-length: {}\r\n\r\n",
                wav.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&wav).await;
        });
        port
    }

    /// The voice answers at its own rate; the face only understands 16 kHz, so a
    /// reply that skips resampling arrives sped up and unreadable.
    #[tokio::test]
    async fn a_warm_piper_reply_lands_at_the_faces_rate() {
        let tone: Vec<u8> = (0..22050)
            .flat_map(|i| (((i as f64 * 0.05).sin() * 8000.0) as i16).to_le_bytes())
            .collect();
        let port = serve_wav(pcm16_to_wav(&tone, 22050)).await;

        let tts = PiperHttpTts::new(&cfg(&format!("http://127.0.0.1:{port}/"))).unwrap();
        let out = tts.synthesize("здесь я, за стойкой").await.unwrap();
        let secs = out.len() as f64 / (16000.0 * 2.0);
        assert!(
            (secs - 1.0).abs() < 0.15,
            "expected ~1s of 16k pcm, got {secs}s"
        );
    }

    #[tokio::test]
    async fn a_serverless_config_is_rejected_before_any_request() {
        assert!(PiperHttpTts::new(&cfg("")).is_err());
    }
}
