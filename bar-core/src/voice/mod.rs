mod cloud;
mod local;
mod sherpa;
mod streaming;
mod wav;

use crate::config::{SttConfig, TtsConfig, VoiceMode};
use anyhow::Result;
use async_trait::async_trait;
use cloud::{CloudStt, CloudTts};
use local::{LocalStt, LocalTts, PiperHttpTts};
use sherpa::SherpaFinalStt;
use std::sync::Arc;
use streaming::ChunkedStreamingStt;

pub use sherpa::SherpaStream;
pub use streaming::StreamingSttEngine;

#[async_trait]
pub trait SttEngine: Send + Sync {
    async fn transcribe(&self, pcm_16k_mono: &[u8]) -> Result<String>;
}

#[async_trait]
pub trait TtsEngine: Send + Sync {
    async fn synthesize(&self, text: &str) -> Result<Vec<u8>>;
}

pub fn build_stt(cfg: &SttConfig) -> Result<Box<dyn SttEngine>> {
    match cfg.mode {
        VoiceMode::Local => Ok(Box::new(LocalStt::new(&cfg.local)?)),
        VoiceMode::Cloud => Ok(Box::new(CloudStt::new(&cfg.cloud)?)),
    }
}

/// Full-phase STT. The streaming model that follows the utterance as it arrives
/// answers in under a second; whisper's fixed 30 s window costs about five for
/// any clip. With no stream server configured the batch engine is used directly,
/// and it stays as the fallback inside the wrapper.
pub fn build_full_stt(cfg: &SttConfig) -> Result<Box<dyn SttEngine>> {
    let batch = build_stt(cfg)?;
    let url = cfg.stream_url.trim();
    if url.is_empty() {
        return Ok(batch);
    }
    Ok(Box::new(SherpaFinalStt::new(
        url.to_string(),
        Arc::from(batch),
    )))
}

/// Streaming STT from `stt.mode` (chunked Whisper first; more engines later).
pub fn build_streaming_stt(
    cfg: &SttConfig,
    chunk_bytes: usize,
    device_id: &str,
    session_id: &str,
) -> Result<Box<dyn StreamingSttEngine>> {
    let batch = build_stt(cfg)?;
    Ok(Box::new(ChunkedStreamingStt::new(
        batch,
        chunk_bytes,
        device_id,
        session_id,
    )))
}

pub fn build_tts(cfg: &TtsConfig) -> Result<Box<dyn TtsEngine>> {
    match cfg.mode {
        // A server that already holds the voice answers in about a second; the
        // CLI is only for a machine where no server is running.
        VoiceMode::Local if !cfg.local.base_url.trim().is_empty() => {
            Ok(Box::new(PiperHttpTts::new(&cfg.local)?))
        }
        VoiceMode::Local => Ok(Box::new(LocalTts::new(&cfg.local)?)),
        VoiceMode::Cloud => Ok(Box::new(CloudTts::new(&cfg.cloud)?)),
    }
}

pub use wav::{pcm16_to_wav, resample_i16_to_16k};
