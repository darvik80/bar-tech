//! Decode uploaded audio (WAV/MP3) to PCM16 LE mono @ 16 kHz.

use anyhow::{anyhow, Context, Result};
use std::io::Cursor;
use std::process::Stdio;
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::process::Command;
use tracing::{info, warn};

/// Decode bytes to PCM16 mono 16 kHz.
/// Order: simple WAV → symphonia (mp3/wav/…) → optional ffmpeg CLI.
pub async fn decode_to_pcm16_16k(data: &[u8], filename_hint: &str) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Err(anyhow!("empty audio"));
    }
    if looks_like_wav(data) {
        if let Ok(pcm) = decode_wav_pcm16(data) {
            info!(bytes = pcm.len(), "decoded wav in-process");
            return Ok(pcm);
        }
    }

    match decode_via_symphonia(data, filename_hint) {
        Ok(pcm) if !pcm.is_empty() => {
            info!(bytes = pcm.len(), file = %filename_hint, "decoded via symphonia");
            return Ok(pcm);
        }
        Ok(_) => warn!(file = %filename_hint, "symphonia produced empty pcm"),
        Err(e) => warn!(error = %e, file = %filename_hint, "symphonia decode failed"),
    }

    match decode_via_ffmpeg(data, filename_hint).await {
        Ok(pcm) => {
            info!(bytes = pcm.len(), "decoded via ffmpeg");
            Ok(pcm)
        }
        Err(e) => Err(anyhow!(
            "decode failed ({filename_hint}): symphonia/ffmpeg unavailable — {e}"
        )),
    }
}

fn looks_like_wav(data: &[u8]) -> bool {
    data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE"
}

fn decode_wav_pcm16(wav: &[u8]) -> Result<Vec<u8>> {
    let data_pos = wav
        .windows(4)
        .position(|w| w == b"data")
        .ok_or_else(|| anyhow!("no data chunk"))?;
    let start = data_pos + 8;
    if start >= wav.len() || wav.len() < 44 {
        return Err(anyhow!("bad wav"));
    }
    let channels = u16::from_le_bytes([wav[22], wav[23]]);
    let rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
    let bits = u16::from_le_bytes([wav[34], wav[35]]);
    if bits != 16 {
        return Err(anyhow!("wav bits={bits}, need 16"));
    }
    let pcm = &wav[start..];
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    let mono: Vec<i16> = if channels <= 1 {
        samples
    } else {
        samples
            .chunks_exact(channels as usize)
            .map(|ch| {
                let sum: i32 = ch.iter().map(|&s| s as i32).sum();
                (sum / channels as i32) as i16
            })
            .collect()
    };
    Ok(resample_i16_to_16k_bytes(&mono, rate))
}

fn decode_via_symphonia(data: &[u8], filename_hint: &str) -> Result<Vec<u8>> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(data.to_vec())), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = std::path::Path::new(filename_hint)
        .extension()
        .and_then(|e| e.to_str())
    {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("symphonia probe")?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("no audio track"))?
        .clone();
    let track_id = track.id;
    let sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| anyhow!("no sample rate"))?;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("symphonia decoder")?;

    let mut mono: Vec<i16> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::IoError(_)) => break,
            Err(e) => return Err(anyhow!("symphonia packet: {e}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(anyhow!("symphonia decode: {e}")),
        };
        append_mono_i16(&mut mono, &decoded);
    }
    if mono.is_empty() {
        return Err(anyhow!("no samples"));
    }
    Ok(resample_i16_to_16k_bytes(&mono, sample_rate))
}

fn append_mono_i16(out: &mut Vec<i16>, buf: &AudioBufferRef<'_>) {
    match buf {
        AudioBufferRef::F32(b) => {
            let chans = b.spec().channels.count();
            let frames = b.frames();
            for i in 0..frames {
                let mut acc = 0.0f32;
                for c in 0..chans {
                    acc += b.chan(c)[i];
                }
                let s = (acc / chans as f32).clamp(-1.0, 1.0);
                out.push((s * i16::MAX as f32) as i16);
            }
        }
        AudioBufferRef::S16(b) => {
            let chans = b.spec().channels.count();
            let frames = b.frames();
            for i in 0..frames {
                let mut acc = 0i32;
                for c in 0..chans {
                    acc += b.chan(c)[i] as i32;
                }
                out.push((acc / chans as i32) as i16);
            }
        }
        AudioBufferRef::S32(b) => {
            let chans = b.spec().channels.count();
            let frames = b.frames();
            for i in 0..frames {
                let mut acc = 0i64;
                for c in 0..chans {
                    acc += b.chan(c)[i] as i64;
                }
                out.push(((acc / chans as i64) >> 16) as i16);
            }
        }
        AudioBufferRef::U8(b) => {
            let chans = b.spec().channels.count();
            let frames = b.frames();
            for i in 0..frames {
                let mut acc = 0i32;
                for c in 0..chans {
                    acc += (b.chan(c)[i] as i32 - 128) << 8;
                }
                out.push((acc / chans as i32) as i16);
            }
        }
        _ => {
            warn!("unsupported sample format — skip packet");
        }
    }
}

fn resample_i16_to_16k_bytes(samples: &[i16], src_rate: u32) -> Vec<u8> {
    if src_rate == 0 || src_rate == 16000 {
        return samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    }
    let ratio = src_rate as f64 / 16000.0;
    let out_len = ((samples.len() as f64) / ratio) as usize;
    let mut out = Vec::with_capacity(out_len * 2);
    for i in 0..out_len {
        let src = (i as f64) * ratio;
        let i0 = src.floor() as usize;
        let i1 = (i0 + 1).min(samples.len().saturating_sub(1));
        let frac = src - i0 as f64;
        let s = samples[i0] as f64 * (1.0 - frac) + samples[i1] as f64 * frac;
        out.extend_from_slice(&(s as i16).to_le_bytes());
    }
    out
}

async fn decode_via_ffmpeg(data: &[u8], filename_hint: &str) -> Result<Vec<u8>> {
    let ext = std::path::Path::new(filename_hint)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");
    let dir = tempfile::tempdir().context("tempdir")?;
    let in_path = dir.path().join(format!("in.{ext}"));
    let out_path = dir.path().join("out.raw");
    tokio::fs::write(&in_path, data).await?;
    let status = Command::new("ffmpeg")
        .arg("-y")
        .arg("-i")
        .arg(&in_path)
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-f")
        .arg("s16le")
        .arg(&out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .await
        .context("ffmpeg not on PATH")?;
    if !status.success() {
        return Err(anyhow!("ffmpeg exit {status}"));
    }
    let pcm = tokio::fs::read(&out_path).await?;
    if pcm.is_empty() {
        return Err(anyhow!("ffmpeg produced empty pcm"));
    }
    Ok(pcm)
}
