use super::streaming::SttResult;
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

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
        let ws = self.ws.as_mut().ok_or_else(|| anyhow!("sherpa ws closed"))?;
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
            let msg = match tokio::time::timeout(std::time::Duration::from_millis(1), ws.next()).await
            {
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
