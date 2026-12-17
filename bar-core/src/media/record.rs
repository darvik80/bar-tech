use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::info;

use crate::voice::pcm16_to_wav;

/// Write one PCM16 mono chunk as a WAV under `dir`.
/// `part` is 0-based chunk index within the same session (rotation).
pub fn write_wav_chunk(
    dir: &str,
    device_id: &str,
    session_id: &str,
    part: u32,
    pcm: &[u8],
) -> Result<PathBuf> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_device = sanitize(device_id);
    let safe_sess = sanitize(session_id);
    let name = format!("{safe_device}_{safe_sess}_p{part:03}_{ts}.wav");
    let path = Path::new(dir).join(name);
    let wav = pcm16_to_wav(pcm, 16000);
    std::fs::write(&path, &wav).with_context(|| format!("write {}", path.display()))?;
    let ms = (pcm.len() as f64 / (16000.0 * 2.0) * 1000.0) as u64;
    info!(
        path = %path.display(),
        part,
        pcm_bytes = pcm.len(),
        duration_ms = ms,
        "wav chunk written"
    );
    Ok(path)
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
