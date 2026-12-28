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
/// Opus frame the face expects on the downlink: 960 samples @ 16 kHz.
const DOWNLINK_FRAME_MS: u64 = 60;
/// Frames sent back-to-back before real-time pacing starts (180 ms of cushion).
const PREROLL_FRAMES: u64 = 3;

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
    tx: mpsc::Sender<SpeechComplete>,
    wav: Arc<WavRotateConfig>,
    stt_tx: Arc<Option<mpsc::Sender<SttPcmChunk>>>,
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
        let tx_c = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_PACKET];
            loop {
                match sock_c.recv_from(&mut buf).await {
                    Ok((n, addr)) => {
                        if let Err(e) = handle_packet(
                            &sessions_c,
                            &tx_c,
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
                tx,
                wav,
                stt_tx,
            },
            rx,
        ))
    }

    pub fn port(&self) -> u16 {
        self.cfg.udp_port
    }

    /// Bound UDP address — differs from `port()` when the config asks for port 0.
    #[cfg(test)]
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.sock.local_addr()?)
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

    /// Close the session with this `session_id`, keeping its audio.
    pub async fn close_session(&self, session_id: &str) -> usize {
        self.close_sessions(Some(session_id), None, MIN_AUDIO_BYTES)
            .await
    }

    /// Close every session of this device, keeping their audio. Used when the
    /// face reports `session_closed` and the bridge cannot tell which session it
    /// meant — the buffered PCM still holds the utterance, so it must reach STT.
    pub async fn close_device_sessions(&self, device_id: &str) -> usize {
        self.close_sessions(None, Some(device_id), MIN_AUDIO_BYTES)
            .await
    }

    /// Close every session of this device and throw the audio away — the device
    /// is offline, so a transcript nobody can hear only burns an LLM turn.
    pub async fn drop_device_sessions(&self, device_id: &str) -> usize {
        self.close_sessions(None, Some(device_id), usize::MAX).await
    }

    /// `min_flush_bytes` gates the `SpeechComplete`: buffered audio shorter than
    /// it is a tail, not an utterance.
    async fn close_sessions(
        &self,
        session_id: Option<&str>,
        device_id: Option<&str>,
        min_flush_bytes: usize,
    ) -> usize {
        let pending = {
            let mut guard = self.sessions.lock().await;
            let keys: Vec<u32> = guard
                .iter()
                .filter(|(_, s)| {
                    session_id.map_or(true, |sid| s.session_id == sid)
                        && device_id.map_or(true, |d| s.device_id == d)
                })
                .map(|(k, _)| *k)
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.remove(&k))
                .map(|mut s| take_final(&mut s, min_flush_bytes))
                .collect::<Vec<_>>()
        };
        let closed = pending.len();
        if closed > 0 {
            info!(
                session = session_id.unwrap_or("-"),
                device_id = device_id.unwrap_or("-"),
                closed,
                "session closed"
            );
        }
        for f in pending.into_iter().flatten() {
            emit_final(&self.tx, &self.wav, self.stt_tx.as_ref().as_ref(), f).await;
        }
        closed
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

    /// Is this id still a session the device can be reached on? A transcript
    /// flushed by `session_closed` answers minutes later, and by then its own id
    /// is normally gone.
    pub async fn has_session(&self, udp_session_id: u32) -> bool {
        self.sessions.lock().await.contains_key(&udp_session_id)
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
            session.out_seq = session.out_seq.wrapping_add(frames.len() as u16);
            (addr, session.udp_session_id, start_seq, frames)
        };

        let total = frames.len();
        info!(
            udp_session_id,
            frames = total,
            pcm_bytes = pcm.len(),
            "downlink start (paced 60ms)"
        );
        // Absolute schedule anchored at `start`: sleeping 60 ms after each send
        // adds every send's own latency and Windows' timer slack to the frame
        // period, so the stream slips steadily behind real time and the device's
        // ~90 ms I2S ring runs dry — that gap is the stutter. A short burst first
        // gives the ring a cushion to spend while the pacing loop jitters.
        let start = tokio::time::Instant::now();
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
                let due = (i as u64 + 1).saturating_sub(PREROLL_FRAMES - 1);
                tokio::time::sleep_until(
                    start + std::time::Duration::from_millis(DOWNLINK_FRAME_MS * due),
                )
                .await;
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
        session.callback_called = false;
        if let Some(f) = take_final(session, 0) {
            drop(guard);
            emit_final(tx, wav, stt_tx, f).await;
        }
    }
    Ok(())
}

/// Audio handed over when an utterance ends, whether by `FLAG_END_OF_SPEECH` or
/// by the session being closed.
struct PendingFinal {
    udp_session_id: u32,
    session_id: String,
    device_id: String,
    pcm: Vec<u8>,
    part: u32,
    /// `SpeechComplete` is only worth emitting at or above this many bytes;
    /// 0 keeps a short tail, which the record phase needs to close its session.
    min_flush_bytes: usize,
}

/// Detach the buffered utterance and reset the session for the next one.
/// Returns `None` when nothing was decoded into the buffer, except on the EOS
/// path (`min_flush_bytes == 0`): the record phase closes its session on
/// `SpeechComplete`, so an empty EOS still has to reach it.
fn take_final(session: &mut AudioSession, min_flush_bytes: usize) -> Option<PendingFinal> {
    if session.pcm_buffer.is_empty() && min_flush_bytes != 0 {
        return None;
    }
    let f = PendingFinal {
        udp_session_id: session.udp_session_id,
        session_id: session.session_id.clone(),
        device_id: session.device_id.clone(),
        pcm: std::mem::take(&mut session.pcm_buffer),
        part: session.wav_part,
        min_flush_bytes,
    };
    session.wav_part = 0;
    session.speech_ended = false;
    session.callback_called = false;
    session.speech_started = false;
    session.uplink_frames = 0;
    session.created_at = std::time::Instant::now();
    Some(f)
}

async fn emit_final(
    tx: &mpsc::Sender<SpeechComplete>,
    wav: &WavRotateConfig,
    stt_tx: Option<&mpsc::Sender<SttPcmChunk>>,
    f: PendingFinal,
) {
    let PendingFinal {
        udp_session_id,
        session_id,
        device_id,
        pcm,
        part,
        min_flush_bytes,
    } = f;

    // A stream that never saw EOS still has a hypothesis to flush.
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

    if pcm.len() < min_flush_bytes {
        warn!(
            session = %session_id,
            bytes = pcm.len(),
            min_bytes = min_flush_bytes,
            "close flush below threshold — audio dropped"
        );
        return;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::opus::OpusCodec;

    /// `frames` 60 ms opus packets of a 440 Hz tone, as the face would send them.
    fn uplink_frames(frames: usize) -> Vec<Vec<u8>> {
        let mut codec = OpusCodec::new().unwrap();
        let fs = OpusCodec::frame_samples();
        let pcm: Vec<u8> = (0..frames * fs)
            .map(|i| {
                let s = 9_000.0
                    * (2.0 * std::f64::consts::PI * 440.0 * i as f64
                        / OpusCodec::sample_rate() as f64)
                        .sin();
                (s.round() as i16).to_le_bytes()
            })
            .flatten()
            .collect();
        codec.encode_pcm_bytes(&pcm).unwrap()
    }

    /// The failure the user kept hitting: the face times out into Idle and
    /// publishes `session_closed` without ever setting FLAG_END_OF_SPEECH. The
    /// utterance it already sent must still reach the pipeline.
    #[tokio::test]
    async fn a_session_closed_without_eos_still_delivers_the_utterance() {
        let cfg = AudioConfig {
            udp_bind: "127.0.0.1".to_string(),
            udp_port: 0,
            advertise_ip: "127.0.0.1".to_string(),
        };
        let (server, mut rx) = UdpServer::bind(cfg, WavRotateConfig::default(), None)
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let info = server.create_session("esp32-s3-ai").await.unwrap();

        let frames = uplink_frames(6);
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for (i, frame) in frames.iter().enumerate() {
            let flags = if i == 0 { FLAG_START_OF_SPEECH } else { 0 };
            let packet = pack_header(info.udp_session_id, i as u16, flags, frame);
            sock.send_to(&packet, addr).await.unwrap();
        }
        // Let the receive task decode them; the close must not race the uplink.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        assert_eq!(server.close_device_sessions("esp32-s3-ai").await, 1);

        let done = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("no EOS means no utterance reached the pipeline")
            .unwrap();
        assert_eq!(done.session_id, info.session_id);
        assert_eq!(done.device_id, "esp32-s3-ai");
        assert_eq!(done.udp_session_id, info.udp_session_id);
        // 6 frames x 960 samples x 2 bytes, minus nothing: the whole utterance.
        assert_eq!(
            done.pcm.len(),
            6 * OpusCodec::frame_samples() * 2,
            "decoded audio is not the full utterance"
        );
        assert!(server.list_live().await.is_empty(), "session must be gone");
    }

    #[tokio::test]
    async fn an_offline_device_drops_audio_without_triggering_a_turn() {
        let cfg = AudioConfig {
            udp_bind: "127.0.0.1".to_string(),
            udp_port: 0,
            advertise_ip: "127.0.0.1".to_string(),
        };
        let (server, mut rx) = UdpServer::bind(cfg, WavRotateConfig::default(), None)
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let info = server.create_session("esp32-s3-ai").await.unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for (i, frame) in uplink_frames(6).iter().enumerate() {
            let flags = if i == 0 { FLAG_START_OF_SPEECH } else { 0 };
            sock.send_to(
                &pack_header(info.udp_session_id, i as u16, flags, frame),
                addr,
            )
            .await
            .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        assert_eq!(server.drop_device_sessions("esp32-s3-ai").await, 1);
        assert!(server.list_live().await.is_empty());
        assert!(
            rx.try_recv().is_err(),
            "an offline device must not queue a reply nobody hears"
        );
    }

    /// An answer is synthesized after the face has already stopped listening, so
    /// the reply path has to tell a dead id from the session the device is on now.
    #[tokio::test]
    async fn a_reply_only_goes_to_a_session_that_still_exists() {
        let cfg = AudioConfig {
            udp_bind: "127.0.0.1".to_string(),
            udp_port: 0,
            advertise_ip: "127.0.0.1".to_string(),
        };
        let (server, _rx) = UdpServer::bind(cfg, WavRotateConfig::default(), None)
            .await
            .unwrap();
        let asked = server.create_session("esp32-s3-ai").await.unwrap();
        assert!(server.has_session(asked.udp_session_id).await);

        server.close_session(&asked.session_id).await;
        assert!(!server.has_session(asked.udp_session_id).await);
        assert_eq!(server.find_udp_session_id("esp32-s3-ai").await, None);

        // The next wake replaces the take, so the reply can follow it.
        let live = server.create_session("esp32-s3-ai").await.unwrap();
        assert!(server.has_session(live.udp_session_id).await);
        assert_eq!(
            server.find_udp_session_id("esp32-s3-ai").await,
            Some(live.udp_session_id)
        );
    }

    /// The face buffers ~90 ms of I2S, so a downlink that slips past its frame
    /// period underruns the ring and the voice stutters. Measure the actual
    /// inter-packet arrivals instead of trusting the sleep call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn downlink_holds_its_period_and_opens_with_a_preroll() {
        let cfg = AudioConfig {
            udp_bind: "127.0.0.1".to_string(),
            udp_port: 0,
            advertise_ip: "127.0.0.1".to_string(),
        };
        let (server, _rx) = UdpServer::bind(cfg, WavRotateConfig::default(), None)
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let info = server.create_session("esp32-s3-ai").await.unwrap();

        // A reply only has a destination once the device has sent something.
        let face = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        face.send_to(
            &pack_header(info.udp_session_id, 0, FLAG_START_OF_SPEECH, &[]),
            addr,
        )
        .await
        .unwrap();
        server
            .wait_device_addr(info.udp_session_id, 1000)
            .await
            .unwrap();

        const FRAMES: usize = 8;
        let (ttx, mut trx) = mpsc::channel(FRAMES);
        let t0 = std::time::Instant::now();
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET];
            let mut got = 0;
            while got < FRAMES {
                if face.recv_from(&mut buf).await.is_ok() {
                    let ms = t0.elapsed().as_millis() as u64;
                    if ttx.send(ms).await.is_err() {
                        break;
                    }
                    got += 1;
                }
            }
        });

        let pcm = vec![0u8; OpusCodec::frame_samples() * 2 * FRAMES];
        server
            .send_pcm_response(info.udp_session_id, &pcm)
            .await
            .unwrap();
        reader.await.unwrap();

        let mut times = Vec::new();
        while let Ok(ms) = trx.try_recv() {
            times.push(ms);
        }
        assert_eq!(times.len(), FRAMES, "arrivals: {times:?}");

        // Cushion first: the pre-roll frames land together, before the drain. A
        // paced pre-roll would put the last one at 2 * 60 ms, so one interval
        // plus Windows timer slack is the tightest bound that still tells them apart.
        assert!(
            times[(PREROLL_FRAMES - 1) as usize] < DOWNLINK_FRAME_MS + 30,
            "no pre-roll cushion: {times:?}"
        );
        // Then a steady 60 ms with no accumulation across the utterance.
        let spaced = times[PREROLL_FRAMES as usize..].to_vec();
        for w in spaced.windows(2) {
            let gap = w[1] as i64 - w[0] as i64;
            assert!(
                (gap - DOWNLINK_FRAME_MS as i64).abs() <= 15,
                "frame gap {gap} ms: {times:?}"
            );
        }
        let drift = times[FRAMES - 1] as i64
            - (times[PREROLL_FRAMES as usize - 1] as i64
                + ((FRAMES as u64 - PREROLL_FRAMES) * DOWNLINK_FRAME_MS) as i64);
        assert!(drift.abs() < 20, "cumulative drift {drift} ms: {times:?}");
    }

    fn session(id: &str, udp_id: u32, pcm_bytes: usize) -> AudioSession {
        let mut s = AudioSession::new(id.to_string(), udp_id, "esp32-s3-ai".to_string()).unwrap();
        s.pcm_buffer = vec![0u8; pcm_bytes];
        s
    }

    #[tokio::test]
    async fn closing_a_session_flushes_the_audio_it_held() {
        let (tx, mut rx) = mpsc::channel(4);
        let (stt_tx, mut stt_rx) = mpsc::channel(4);
        let mut s = session("sess_1", 7, MIN_AUDIO_BYTES + 1);
        let f = take_final(&mut s, MIN_AUDIO_BYTES).expect("buffered audio flushes");
        assert!(s.pcm_buffer.is_empty(), "buffer must be handed over");

        emit_final(&tx, &WavRotateConfig::default(), Some(&stt_tx), f).await;

        let done = rx.recv().await.expect("utterance reaches the pipeline");
        assert_eq!(done.session_id, "sess_1");
        assert_eq!(done.udp_session_id, 7);
        assert_eq!(done.device_id, "esp32-s3-ai");
        let chunk = stt_rx.recv().await.expect("stream gets its EOS");
        assert!(chunk.eos && chunk.session_id == "sess_1");
    }

    #[tokio::test]
    async fn a_short_tail_on_close_is_not_an_utterance() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut s = session("sess_2", 8, 100);
        let f = take_final(&mut s, MIN_AUDIO_BYTES).unwrap();
        emit_final(&tx, &WavRotateConfig::default(), None, f).await;
        assert!(
            rx.try_recv().is_err(),
            "post-EOS tail must not trigger a turn"
        );
    }

    #[test]
    fn eos_with_no_audio_still_emits_so_the_record_phase_can_close() {
        let mut s = session("sess_3", 9, 0);
        let f = take_final(&mut s, 0).expect("EOS path flushes an empty buffer too");
        assert!(f.pcm.is_empty());
    }

    #[test]
    fn close_with_nothing_buffered_is_a_no_op() {
        let mut s = session("sess_4", 10, 0);
        assert!(take_final(&mut s, MIN_AUDIO_BYTES).is_none());
    }
}
