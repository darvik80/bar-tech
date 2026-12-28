use super::streaming::SttResult;
use super::SttEngine;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tracing::warn;

/// One sherpa-onnx online websocket session (16 kHz mono PCM16 in, JSON partials out).
pub struct SherpaStream {
    url: String,
    ws: Option<WebSocketStream<MaybeTlsStream<TcpStream>>>,
}

impl SherpaStream {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ws: None,
        }
    }

    pub async fn push_pcm(&mut self, pcm_16k_mono: &[u8]) -> Result<Option<SttResult>> {
        if pcm_16k_mono.len() < 2 {
            return Ok(None);
        }
        self.ensure_connected().await?;
        let bytes = pcm16_to_f32_le(pcm_16k_mono);
        let ws = self
            .ws
            .as_mut()
            .ok_or_else(|| anyhow!("sherpa ws closed"))?;
        ws.send(Message::Binary(bytes.into()))
            .await
            .context("sherpa send pcm")?;
        self.drain(false).await
    }

    pub async fn finish(&mut self) -> Result<Option<SttResult>> {
        if self.ws.is_none() {
            return Ok(None);
        }
        {
            let ws = self.ws.as_mut().unwrap();
            ws.send(Message::Text("Done".into()))
                .await
                .context("sherpa send Done")?;
        }
        let result = self.drain(true).await?;
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.close(None).await;
        }
        Ok(result)
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if self.ws.is_some() {
            return Ok(());
        }
        let (ws, _) = connect_async(&self.url)
            .await
            .with_context(|| format!("sherpa connect {}", self.url))?;
        self.ws = Some(ws);
        Ok(())
    }

    /// `wait_eof`: keep reading until `is_eof` or the socket closes.
    async fn drain(&mut self, wait_eof: bool) -> Result<Option<SttResult>> {
        let mut last: Option<SttResult> = None;
        let deadline = tokio::time::Instant::now()
            + if wait_eof {
                std::time::Duration::from_secs(5)
            } else {
                std::time::Duration::from_millis(25)
            };
        loop {
            let Some(ws) = self.ws.as_mut() else {
                break;
            };
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let msg = match tokio::time::timeout(left, ws.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => return Err(anyhow!("sherpa read: {e}")),
                Ok(None) => {
                    self.ws = None;
                    break;
                }
                Err(_) => break,
            };
            match msg {
                Message::Text(text) => {
                    if let Some(parsed) = parse_partial(&text) {
                        let eof = parsed.is_eof;
                        last = keep_text(last, parsed);
                        if eof {
                            if let Some(r) = last.as_mut() {
                                r.is_final = true;
                            }
                            break;
                        }
                    }
                }
                Message::Close(_) => {
                    self.ws = None;
                    break;
                }
                Message::Ping(p) => {
                    if let Some(ws) = self.ws.as_mut() {
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                }
                _ => {}
            }
            if !wait_eof {
                // After the first reply, keep taking anything already queued.
                let drained = self.drain_ready().await?;
                if drained.is_some() {
                    last = drained;
                }
                break;
            }
        }
        Ok(last.filter(|r| !r.text.is_empty() || r.is_final))
    }

    async fn drain_ready(&mut self) -> Result<Option<SttResult>> {
        let mut last = None;
        loop {
            let Some(ws) = self.ws.as_mut() else {
                break;
            };
            let msg =
                match tokio::time::timeout(std::time::Duration::from_millis(1), ws.next()).await {
                    Ok(Some(Ok(m))) => m,
                    Ok(Some(Err(e))) => return Err(anyhow!("sherpa read: {e}")),
                    Ok(None) => {
                        self.ws = None;
                        break;
                    }
                    Err(_) => break,
                };
            if let Message::Text(text) = msg {
                if let Some(parsed) = parse_partial(&text) {
                    let eof = parsed.is_eof;
                    last = keep_text(last, parsed);
                    if eof {
                        if let Some(r) = last.as_mut() {
                            r.is_final = true;
                        }
                        break;
                    }
                }
            }
        }
        Ok(last)
    }
}

/// Whisper reads a fixed 30 s window, so a short question costs about five
/// seconds no matter how little was said; the streaming model answers the same
/// clip in under a second. A server that is down or slow must not eat the turn,
/// so the batch engine stays as the fallback.
pub struct SherpaFinalStt {
    url: String,
    fallback: Arc<dyn SttEngine>,
}

impl SherpaFinalStt {
    pub fn new(url: impl Into<String>, fallback: Arc<dyn SttEngine>) -> Self {
        Self {
            url: url.into(),
            fallback,
        }
    }
}

const CHUNK_BYTES: usize = 16000 * 2 / 4;
const ATTEMPT_TIMEOUT_SEC: u64 = 10;

/// Feed the whole utterance, then take the final segment.
async fn stream_final(url: &str, pcm_16k_mono: &[u8]) -> Result<String> {
    let mut stream = SherpaStream::new(url);
    let mut segments: Vec<String> = Vec::new();
    let mut partial = String::new();
    for chunk in pcm_16k_mono.chunks(CHUNK_BYTES) {
        if let Some(r) = stream.push_pcm(chunk).await? {
            if r.is_final {
                if !r.text.is_empty() {
                    segments.push(r.text);
                }
            } else {
                partial = r.text;
            }
        }
    }
    if let Some(r) = stream.finish().await? {
        if !r.text.is_empty() {
            if r.is_final {
                segments.push(r.text);
            } else {
                partial = r.text;
            }
        }
    }
    if segments.is_empty() {
        return Ok(partial);
    }
    Ok(segments.join(" "))
}

#[async_trait]
impl SttEngine for SherpaFinalStt {
    async fn transcribe(&self, pcm_16k_mono: &[u8]) -> Result<String> {
        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(ATTEMPT_TIMEOUT_SEC),
            stream_final(&self.url, pcm_16k_mono),
        )
        .await;
        match attempt {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(e)) => {
                warn!(error = %e, url = %self.url, "streaming stt failed — asking whisper");
                self.fallback.transcribe(pcm_16k_mono).await
            }
            Err(_) => {
                warn!(url = %self.url, "streaming stt silent — asking whisper");
                self.fallback.transcribe(pcm_16k_mono).await
            }
        }
    }
}

struct Parsed {
    text: String,
    is_final: bool,
    is_eof: bool,
}

/// Empty `is_eof` must not wipe the last non-empty hypothesis.
fn keep_text(prev: Option<SttResult>, parsed: Parsed) -> Option<SttResult> {
    if parsed.text.is_empty() {
        if let Some(mut prev) = prev {
            if parsed.is_final || parsed.is_eof {
                prev.is_final = true;
            }
            return Some(prev);
        }
    }
    Some(SttResult {
        text: parsed.text,
        is_final: parsed.is_final || parsed.is_eof,
    })
}

fn parse_partial(raw: &str) -> Option<Parsed> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let is_final = v.get("is_final").and_then(|x| x.as_bool()).unwrap_or(false);
    let is_eof = v.get("is_eof").and_then(|x| x.as_bool()).unwrap_or(false);
    Some(Parsed {
        text,
        is_final,
        is_eof,
    })
}

fn pcm16_to_f32_le(pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for c in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(&'static str);

    #[async_trait]
    impl SttEngine for Fixed {
        async fn transcribe(&self, _pcm_16k_mono: &[u8]) -> Result<String> {
            Ok(self.0.to_string())
        }
    }

    /// A recognition server that never answers must not cost the guest the turn.
    #[tokio::test]
    async fn a_dead_stream_server_falls_back_to_the_batch_engine() {
        let stt = SherpaFinalStt::new("ws://127.0.0.1:1", Arc::new(Fixed("здесь я")));
        assert_eq!(stt.transcribe(&[0u8; 3200]).await.unwrap(), "здесь я");
    }
}
