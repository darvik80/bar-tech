use super::record::write_wav_chunk;
use super::session::{AudioSession, SessionState};
use crate::config::AudioConfig;
use anyhow::{anyhow, Result};
use rand::Rng;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};
use uuid::Uuid;

pub const HEADER_SIZE: usize = 8;
pub const FLAG_START_OF_SPEECH: u8 = 0x01;
pub const FLAG_END_OF_SPEECH: u8 = 0x02;
pub const FLAG_START_OF_RESPONSE: u8 = 0x01;
pub const FLAG_END_OF_RESPONSE: u8 = 0x02;

const MAX_CONCURRENT: usize = 3;
const MAX_PACKET: usize = 2048;
const MIN_AUDIO_BYTES: usize = 8000;
const SESSION_TIMEOUT_SECS: u64 = 600;
/// 16 kHz s16 mono: force STT if face never sends EOS (VAD stuck).
const MAX_UTTERANCE_BYTES: usize = 16000 * 2 * 20;

/// Live WAV rotation while the device keeps uplinking (record phase).
#[derive(Clone, Debug, Default)]
pub struct WavRotateConfig {
    pub dir: String,
    /// Bytes of PCM16 mono before opening a new file. 0 = only flush on EOS.
    pub chunk_bytes: usize,
}

/// PCM slice for streaming STT (listen phase).
#[derive(Clone, Debug)]
pub struct SttPcmChunk {
    pub session_id: String,
    pub device_id: String,
    pub pcm: Vec<u8>,
    pub eos: bool,
}

#[derive(Clone)]
pub struct SpeechComplete {
    pub udp_session_id: u32,
    pub session_id: String,
    pub device_id: String,
    pub pcm: Vec<u8>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LiveDevice {
    pub device_id: String,
    pub session_id: String,
    pub udp_session_id: u32,
    pub has_addr: bool,
    pub state: String,
}

pub struct UdpServer {
    cfg: AudioConfig,
    sock: Arc<UdpSocket>,
    sessions: Arc<Mutex<HashMap<u32, AudioSession>>>,
}

impl UdpServer {
    pub async fn bind(
        cfg: AudioConfig,
        wav: WavRotateConfig,
        stt_tx: Option<mpsc::Sender<SttPcmChunk>>,
    ) -> Result<(Self, mpsc::Receiver<SpeechComplete>)> {
        let sock = UdpSocket::bind(format!("{}:{}", cfg.udp_bind, cfg.udp_port)).await?;
        info!(
            addr = %sock.local_addr()?,
            wav_dir = %wav.dir,
            chunk_bytes = wav.chunk_bytes,
            stt_feed = stt_tx.is_some(),
            "udp audio listening"
        );
        let sock = Arc::new(sock);
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel(16);
        let wav = Arc::new(wav);
        let stt_tx = Arc::new(stt_tx);

        let sock_c = sock.clone();
        let sessions_c = sessions.clone();
        let wav_c = wav.clone();
        let stt_c = stt_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_PACKET];
            loop {
                match sock_c.recv_from(&mut buf).await {
                    Ok((n, addr)) => {
                        if let Err(e) = handle_packet(
                            &sessions_c,
                            &tx,
                            &wav_c,
                            stt_c.as_ref().as_ref(),
                            &buf[..n],
                            addr,
                        )
                        .await
                        {
                            warn!(error = %e, "udp packet error");
                        }
                    }
                    Err(e) => warn!(error = %e, "udp recv error"),
                }
            }
        });

        let sessions_cleanup = sessions.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let mut guard = sessions_cleanup.lock().await;
                let stale: Vec<u32> = guard
                    .iter()
                    .filter(|(_, s)| s.is_timed_out(SESSION_TIMEOUT_SECS))
                    .map(|(k, _)| *k)
                    .collect();
                for id in stale {
                    warn!(udp_session_id = id, "session timed out");
                    guard.remove(&id);
                }
            }
        });

        Ok((
            Self {
                cfg,
                sock,
                sessions,
            },
            rx,
        ))
    }

    pub fn port(&self) -> u16 {
        self.cfg.udp_port
    }

    pub fn advertise_ip(&self) -> &str {
        &self.cfg.advertise_ip
    }

    pub async fn create_session(&self, device_id: &str) -> Result<SessionInfo> {
        let mut guard = self.sessions.lock().await;

        // One live UDP session per device: wake / play replace leftovers
        // (listen phase keeps EOS open for /play, so without this wake piles up).
        let stale: Vec<u32> = guard
            .iter()
            .filter(|(_, s)| s.device_id == device_id)
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            if let Some(old) = guard.remove(&k) {
                info!(
                    %device_id,
                    old_session = %old.session_id,
                    "replace prior session"
                );
            }
        }

        if guard.len() >= MAX_CONCURRENT {
            // Evict oldest by last_activity so a new wake is never blocked forever.
            if let Some((oldest_id, oldest_sid)) = guard
                .iter()
                .min_by_key(|(_, s)| s.last_activity)
                .map(|(id, s)| (*id, s.session_id.clone()))
            {
                guard.remove(&oldest_id);
                warn!(
                    evicted = %oldest_sid,
                    udp_session_id = oldest_id,
                    "evict oldest session (at max concurrent)"
                );
            }
        }

        if guard.len() >= MAX_CONCURRENT {
            return Err(anyhow!("max concurrent audio sessions reached"));
        }

        let session_id = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let udp_session_id: u32 = rand::thread_rng().gen();
        let session = AudioSession::new(session_id.clone(), udp_session_id, device_id.to_string())?;
        guard.insert(udp_session_id, session);
        info!(%session_id, udp_session_id, %device_id, "session created");
        Ok(SessionInfo {
            session_id,
            udp_session_id,
            device_id: device_id.to_string(),
        })
    }

    pub async fn remove_session_by_session_id(&self, session_id: &str) {
        let mut guard = self.sessions.lock().await;
        if let Some((k, _)) = guard.iter().find(|(_, s)| s.session_id == session_id) {
            let k = *k;
            guard.remove(&k);
            info!(%session_id, "session removed");
        }
    }

    pub async fn remove_sessions_by_device_id(&self, device_id: &str) {
        let mut guard = self.sessions.lock().await;
        let keys: Vec<u32> = guard
            .iter()
            .filter(|(_, s)| s.device_id == device_id)
            .map(|(k, _)| *k)
            .collect();
        for k in keys {
            guard.remove(&k);
        }
    }

    pub async fn list_live(&self) -> Vec<LiveDevice> {
        let guard = self.sessions.lock().await;
        guard
            .values()
            .map(|s| LiveDevice {
                device_id: s.device_id.clone(),
                session_id: s.session_id.clone(),
                udp_session_id: s.udp_session_id,
                has_addr: s.device_addr.is_some(),
                state: format!("{:?}", s.state),
            })
            .collect()
    }

    pub async fn find_udp_session_id(&self, device_id: &str) -> Option<u32> {
        let guard = self.sessions.lock().await;
        guard
            .values()
            .find(|s| s.device_id == device_id)
            .map(|s| s.udp_session_id)
    }

    /// Wait until the session has a device UDP addr (first uplink packet).
    pub async fn wait_device_addr(&self, udp_session_id: u32, timeout_ms: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            {
                let guard = self.sessions.lock().await;
                if let Some(s) = guard.get(&udp_session_id) {
                    if s.device_addr.is_some() {
                        return Ok(());
                    }
                } else {
                    return Err(anyhow!("session not found while waiting for addr"));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow!("timeout waiting for device UDP addr"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    pub async fn send_pcm_response(&self, udp_session_id: u32, pcm: &[u8]) -> Result<()> {
        // Encode under the lock, then pace sends at ~60 ms/frame.
        // Face playback pool is 64 frames (~3.8 s); a burst drops the rest.
        let (addr, sid, start_seq, frames) = {
            let mut guard = self.sessions.lock().await;
            let session = guard
                .get_mut(&udp_session_id)
                .ok_or_else(|| anyhow!("session not found"))?;
            let addr = session
                .device_addr
                .ok_or_else(|| anyhow!("device addr unknown"))?;
            let frames = session.opus.encode_pcm_bytes(pcm)?;
            let start_seq = session.out_seq;
            session.out_seq = session
                .out_seq
                .wrapping_add(frames.len() as u16);
            (addr, session.udp_session_id, start_seq, frames)
        };

        let total = frames.len();
        info!(
            udp_session_id,
            frames = total,
            pcm_bytes = pcm.len(),
            "downlink start (paced 60ms)"
        );
        for (i, frame) in frames.iter().enumerate() {
            let mut flags = 0u8;
            if i == 0 {
                flags |= FLAG_START_OF_RESPONSE;
            }
            if i + 1 == total {
                flags |= FLAG_END_OF_RESPONSE;
            }
            let seq = start_seq.wrapping_add(i as u16);
            let packet = pack_header(sid, seq, flags, frame);
            self.sock.send_to(&packet, addr).await?;
            if i + 1 < total {
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            }
        }
        info!(udp_session_id, frames = total, "downlink done");
        Ok(())
    }

    pub async fn send_keepalive(&self, udp_session_id: u32) -> Result<()> {
        let guard = self.sessions.lock().await;
        let session = guard
            .get(&udp_session_id)
            .ok_or_else(|| anyhow!("session not found"))?;
        let addr = session
            .device_addr
            .ok_or_else(|| anyhow!("device addr unknown"))?;
        let packet = pack_header(session.udp_session_id, 0, 0, &[]);
        self.sock.send_to(&packet, addr).await?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub udp_session_id: u32,
    pub device_id: String,
}

async fn handle_packet(
    sessions: &Arc<Mutex<HashMap<u32, AudioSession>>>,
    tx: &mpsc::Sender<SpeechComplete>,
    wav: &WavRotateConfig,
    stt_tx: Option<&mpsc::Sender<SttPcmChunk>>,
    data: &[u8],
    addr: SocketAddr,
) -> Result<()> {
    if data.len() < HEADER_SIZE {
        return Ok(());
    }
    let (udp_session_id, frame_seq, flags) = unpack_header(data);
    let payload = &data[HEADER_SIZE..];

    let mut guard = sessions.lock().await;
    let Some(session) = guard.get_mut(&udp_session_id) else {
        // Device may still TX for a few packets after SpeechComplete remove —
        // rate-limit so one stuck uplink cannot drown the log.
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        static LAST_ID: AtomicU32 = AtomicU32::new(0);
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        static SUPPRESSED: AtomicU32 = AtomicU32::new(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let prev_id = LAST_ID.swap(udp_session_id, Ordering::Relaxed);
        let prev_ms = LAST_MS.swap(now_ms, Ordering::Relaxed);
        if prev_id == udp_session_id && now_ms.saturating_sub(prev_ms) < 1000 {
            SUPPRESSED.fetch_add(1, Ordering::Relaxed);
        } else {
            let n = SUPPRESSED.swap(0, Ordering::Relaxed);
            if n > 0 {
                warn!(udp_session_id, %addr, suppressed = n, "unknown udp session");
            } else {
                warn!(udp_session_id, %addr, "unknown udp session");
            }
        }
        return Ok(());
    };
    if !session.validate_sequence(frame_seq) {
        return Ok(());
    }
    if session.device_addr.is_none() {
        session.device_addr = Some(addr);
        session.state = SessionState::Streaming;
        info!(session = %session.session_id, %addr, "first udp packet (STT after EOS / pause)");
    }
    session.touch();
    session.uplink_frames = session.uplink_frames.saturating_add(1);
    if session.uplink_frames == 1 || session.uplink_frames % 50 == 0 {
        info!(
            session = %session.session_id,
            frames = session.uplink_frames,
            pcm_bytes = session.pcm_buffer.len(),
            "uplink"
        );
    }

    if flags & FLAG_START_OF_SPEECH != 0 {
        session.speech_started = true;
    }
    if flags & FLAG_END_OF_SPEECH != 0 {
        session.speech_ended = true;
        info!(
            session = %session.session_id,
            pcm_bytes = session.pcm_buffer.len(),
            "eos packet"
        );
    } else if session.pcm_buffer.len() >= MAX_UTTERANCE_BYTES && !session.callback_called {
        warn!(
            session = %session.session_id,
            pcm_bytes = session.pcm_buffer.len(),
            "max utterance — force EOS (no FLAG_END_OF_SPEECH)"
        );
        session.speech_ended = true;
    }

    let mut decoded_pcm = Vec::new();
    if !payload.is_empty() {
        match session.opus.decode(payload) {
            Ok(pcm) => {
                for s in pcm {
                    let bytes = s.to_le_bytes();
                    session.pcm_buffer.extend_from_slice(&bytes);
                    decoded_pcm.extend_from_slice(&bytes);
                }
            }
            Err(e) => warn!(error = %e, "opus decode failed"),
        }
    }

    // Feed streaming STT without requiring WAV.
    if let Some(stt) = stt_tx {
        if !decoded_pcm.is_empty() {
            if stt
                .try_send(SttPcmChunk {
                    session_id: session.session_id.clone(),
                    device_id: session.device_id.clone(),
                    pcm: decoded_pcm,
                    eos: false,
                })
                .is_err()
            {
                warn!(
                    session = %session.session_id,
                    "stt feed full — PCM drop (STT too slow?)"
                );
            }
        }
    }

    // Mid-stream rotation: reopen WAV while device keeps sending (no EOS yet).
    if wav.chunk_bytes > 0 && !wav.dir.is_empty() && !session.speech_ended {
        while session.pcm_buffer.len() >= wav.chunk_bytes {
            let chunk: Vec<u8> = session.pcm_buffer.drain(..wav.chunk_bytes).collect();
            let part = session.wav_part;
            session.wav_part = session.wav_part.saturating_add(1);
            let sid = session.session_id.clone();
            let did = session.device_id.clone();
            if let Err(e) = write_wav_chunk(&wav.dir, &did, &sid, part, &chunk) {
                warn!(error = %e, part, "wav chunk rotate failed");
            }
        }
    }

    if session.speech_ended && !session.callback_called {
        session.callback_called = true;
        let pcm = std::mem::take(&mut session.pcm_buffer);
        let part = session.wav_part;
        let session_id = session.session_id.clone();
        let device_id = session.device_id.clone();
        session.wav_part = 0;
        session.speech_ended = false;
        session.callback_called = false;
        session.speech_started = false;
        session.uplink_frames = 0;
        session.created_at = std::time::Instant::now();
        drop(guard);

        if let Some(stt) = stt_tx {
            let _ = stt
                .send(SttPcmChunk {
                    session_id: session_id.clone(),
                    device_id: device_id.clone(),
                    pcm: Vec::new(),
                    eos: true,
                })
                .await;
        }

        // Final (or only) chunk on EOS when record-phase dir is set.
        if !pcm.is_empty() && !wav.dir.is_empty() {
            if let Err(e) = write_wav_chunk(&wav.dir, &device_id, &session_id, part, &pcm) {
                warn!(error = %e, part, "final wav chunk failed");
            }
        }

        if pcm.len() < MIN_AUDIO_BYTES && part == 0 {
            warn!(
                session = %session_id,
                bytes = pcm.len(),
                "speech short - still emit SpeechComplete for record/close"
            );
        }
        let evt = SpeechComplete {
            udp_session_id,
            session_id,
            device_id,
            pcm,
        };
        let _ = tx.send(evt).await;
    }
    Ok(())
}

fn pack_header(session_id: u32, seq: u16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(&session_id.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.push(flags);
    out.push(0);
    out.extend_from_slice(payload);
    out
}

fn unpack_header(data: &[u8]) -> (u32, u16, u8) {
    let session_id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let seq = u16::from_be_bytes([data[4], data[5]]);
    let flags = data[6];
    (session_id, seq, flags)
}
