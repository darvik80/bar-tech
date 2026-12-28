mod cloud;
mod local;
mod sherpa;
mod streaming;
mod wav;

use crate::config::{SttConfig, TtsConfig, VoiceMode};
use anyhow::Result;
use async_trait::async_trait;
use cloud::{CloudStt, CloudTts};
use local::{LocalStt, LocalTts};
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
        VoiceMode::Local => Ok(Box::new(LocalTts::new(&cfg.local)?)),
        VoiceMode::Cloud => Ok(Box::new(CloudTts::new(&cfg.cloud)?)),
    }
}

pub use wav::{pcm16_to_wav, resample_i16_to_16k};
