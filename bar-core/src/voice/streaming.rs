use super::SttEngine;
use anyhow::Result;
use async_trait::async_trait;
use tracing::{info, warn};

/// Partial or final transcript from a streaming STT engine.
#[derive(Debug, Clone)]
pub struct SttResult {
    pub text: String,
    pub is_final: bool,
}

/// Chunked / streaming STT. First engines may batch internally (Whisper chunks).
#[async_trait]
pub trait StreamingSttEngine: Send + Sync {
    /// Push more PCM16 LE mono @16 kHz. May return a partial transcript.
    async fn push_pcm(&mut self, pcm_16k_mono: &[u8]) -> Result<Option<SttResult>>;
    /// Flush remaining audio; returns final text if any.
    async fn finish(&mut self) -> Result<Option<SttResult>>;
}

/// Accumulate ~`chunk_bytes` then call batch [`SttEngine::transcribe`].
pub struct ChunkedStreamingStt {
    inner: Box<dyn SttEngine>,
    buf: Vec<u8>,
    chunk_bytes: usize,
    device_id: String,
    session_id: String,
}

impl ChunkedStreamingStt {
    pub fn new(
        inner: Box<dyn SttEngine>,
        chunk_bytes: usize,
        device_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            chunk_bytes: chunk_bytes.max(3200), // >= 100 ms @ 16 kHz s16
            device_id: device_id.into(),
            session_id: session_id.into(),
        }
    }

    async fn flush_chunk(&mut self, is_final: bool) -> Result<Option<SttResult>> {
        if self.buf.is_empty() {
            return Ok(None);
        }
        let pcm = if is_final {
            std::mem::take(&mut self.buf)
        } else if self.buf.len() >= self.chunk_bytes {
            self.buf.drain(..self.chunk_bytes).collect()
        } else {
            return Ok(None);
        };
        match self.inner.transcribe(&pcm).await {
            Ok(text) => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    return Ok(None);
                }
                if is_final {
                    info!(
                        device_id = %self.device_id,
                        session = %self.session_id,
                        %text,
                        "stt final"
                    );
                } else {
                    info!(
                        device_id = %self.device_id,
                        session = %self.session_id,
                        %text,
                        "stt partial"
                    );
                }
                Ok(Some(SttResult { text, is_final }))
            }
            Err(e) => {
                warn!(
                    device_id = %self.device_id,
                    session = %self.session_id,
                    error = %e,
                    "stt chunk failed"
                );
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl StreamingSttEngine for ChunkedStreamingStt {
    async fn push_pcm(&mut self, pcm_16k_mono: &[u8]) -> Result<Option<SttResult>> {
        if pcm_16k_mono.is_empty() {
            return Ok(None);
        }
        self.buf.extend_from_slice(pcm_16k_mono);
        let mut last = None;
        while self.buf.len() >= self.chunk_bytes {
            if let Some(r) = self.flush_chunk(false).await? {
                last = Some(r);
            }
        }
        Ok(last)
    }

    async fn finish(&mut self) -> Result<Option<SttResult>> {
        self.flush_chunk(true).await
    }
}
