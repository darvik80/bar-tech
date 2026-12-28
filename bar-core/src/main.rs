mod api;
mod config;
mod devices;
mod dialog;
mod discovery;
mod embed;
mod llm;
mod media;
mod mqtt;
mod pour;
mod rag;
mod storage;
mod voice;

use anyhow::{Context, Result};
use api::{router, start_voice_session, ApiState, VoiceSessionPurpose};
use config::{AppConfig, VoicePhase};
use devices::{DeviceRegistry, MqttDeviceController};
use dialog::{DeviceController, DialogEngine, PourExecutor};
use llm::LlmClient;
use media::{SpeechComplete, SttPcmChunk, UdpServer, WavRotateConfig};
use mqtt::{device_id_from_topic, product_id_from_topic, MqttEvent, MqttPlugin, SharedMqtt};
use pour::MqttPourExecutor;
use rag::RagIndex;
use serde_json::json;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use storage::Database;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use voice::{build_full_stt, build_stt, build_tts, SherpaStream, SttEngine, TtsEngine};

#[tokio::main]
async fn main() -> Result<()> {
    let boot = Instant::now();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,bar_core=debug".into()),
        )
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.yaml"));
    let cfg = AppConfig::load(&config_path).with_context(|| {
        format!(
            "load config from {} (copy config.example.yaml)",
            config_path.display()
        )
    })?;

    let db = Database::open(cfg.db.clone())?;
    db.purge_old()?;

    let llm = LlmClient::new(&cfg.llm, "")?;
    let rag = Arc::new(RagIndex::pending(cfg.rag.clone(), db.clone()));
    if cfg.voice.phase == VoicePhase::Full {
        // The ONNX session takes seconds to load; HTTP, MQTT and the UDP
        // listener must come up without waiting for it.
        let rag_bg = rag.clone();
        let rag_cfg = cfg.rag.clone();
        let llm_cfg = cfg.llm.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            info!(engine = ?rag_cfg.embedding.engine, model = %rag_cfg.embedding.model, "rag: loading embedding model");
            let loaded =
                tokio::task::spawn_blocking(move || embed::from_config(&rag_cfg, &llm_cfg)).await;
            let embedder = match loaded {
                Ok(Ok(e)) => e,
                Ok(Err(e)) => {
                    warn!(error = %e, "rag disabled — embedding model failed to load");
                    return;
                }
                Err(e) => {
                    warn!(error = %e, "rag disabled — embedding model loader failed");
                    return;
                }
            };
            if let Err(e) = rag_bg.install_embedder(embedder) {
                warn!(error = %e, "rag embedder already installed");
            }
            match rag_bg.reindex().await {
                Ok(stats) => info!(
                    docs = stats.docs,
                    chunks = stats.chunks,
                    embedded = stats.embedded,
                    reused = stats.reused,
                    failed = stats.failed,
                    model = rag_bg.model_id(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "rag ready"
                ),
                Err(e) => warn!(error = %e, "rag reindex skipped"),
            }
        });
    } else {
        info!(?cfg.voice.phase, "skip rag reindex");
    }

    let (mqtt, mut mqtt_rx) = MqttPlugin::connect(cfg.mqtt.clone()).await?;
    let mqtt: SharedMqtt = Arc::new(mqtt);

    let wav_rotate = if cfg.voice.write_wav {
        WavRotateConfig {
            dir: cfg.voice.recordings_dir.clone(),
            chunk_bytes: cfg.voice.wav_chunk_bytes(),
        }
    } else {
        WavRotateConfig::default()
    };

    let stream_url = cfg.stt.stream_url.trim().to_string();
    let use_stream = cfg.voice.phase == VoicePhase::Listen && !stream_url.is_empty();
    let (stt_tx, stt_rx) = if use_stream {
        let (tx, rx) = mpsc::channel::<SttPcmChunk>(256);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (udp, mut speech_rx) = UdpServer::bind(cfg.audio.clone(), wav_rotate, stt_tx).await?;
    let udp = Arc::new(udp);

    let phase = cfg.voice.phase;
    let registry = Arc::new(DeviceRegistry::new(&cfg.devices, &cfg.mqtt.product_id));
    let dialog: Option<Arc<DialogEngine>> = if phase == VoicePhase::Full {
        let pour: Arc<dyn PourExecutor> = Arc::new(MqttPourExecutor::new(mqtt.clone()));
        let devices: Arc<dyn DeviceController> =
            Arc::new(MqttDeviceController::new(mqtt.clone(), registry.clone()));
        // Fill the table before the first command arrives: discovery inside a turn
        // is a platform round trip paid from the guest's wait.
        let warm = devices.clone();
        tokio::spawn(async move {
            for attempt in 1..=3 {
                match warm.list_devices("").await {
                    Ok(_) => return,
                    Err(e) => warn!(error = %e, attempt, "device table warm-up failed"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
        let local_llm = match cfg.llm.local_chat() {
            Some(local_cfg) => {
                info!(base_url = %local_cfg.base_url, model = %local_cfg.model, "local mini-model enabled for device commands");
                Some(LlmClient::new(&local_cfg, "")?)
            }
            None => None,
        };
        Some(Arc::new(DialogEngine::new(
            db.clone(),
            llm,
            local_llm,
            rag.clone(),
            pour,
            devices,
        )))
    } else {
        None
    };

    let api_state = ApiState {
        db: db.clone(),
        rag: rag.clone(),
        udp: udp.clone(),
        mqtt: mqtt.clone(),
        dialog: dialog.clone(),
    };
    let app = router(api_state);
    let bind = format!("{}:{}", cfg.http.bind, cfg.http.port);
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    info!(%bind, "http listening");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            error!(error = %e, "http server failed");
        }
    });

    let mqtt_c = mqtt.clone();
    let udp_c = udp.clone();
    tokio::spawn(async move {
        while let Some(ev) = mqtt_rx.recv().await {
            if let Err(e) = handle_mqtt(&mqtt_c, &udp_c, ev).await {
                warn!(error = %e, "mqtt handler error");
            }
        }
    });

    let recordings_dir = cfg.voice.recordings_dir.clone();
    let write_wav = cfg.voice.write_wav;
    info!(?phase, %recordings_dir, write_wav, "voice pipeline");

    if write_wav {
        std::fs::create_dir_all(&recordings_dir)
            .with_context(|| format!("create recordings dir {recordings_dir}"))?;
    }

    match phase {
        VoicePhase::Record | VoicePhase::Listen => {
            if let Some(stt_rx) = stt_rx {
                let url = stream_url.clone();
                info!(%url, "listen STT: sherpa streaming partials");
                tokio::spawn(async move {
                    run_listen_stream(url, stt_rx).await;
                });
            }
            let mqtt_s = mqtt.clone();
            let udp_s = udp.clone();
            let voice_cfg = cfg.voice.clone();
            // Whisper on EOS only when streaming URL is empty.
            let stt_listen: Option<Arc<dyn SttEngine>> =
                if phase == VoicePhase::Listen && !use_stream {
                    Some(Arc::from(build_stt(&cfg.stt)?))
                } else {
                    None
                };
            tokio::spawn(async move {
                while let Some(speech) = speech_rx.recv().await {
                    if let Err(e) = process_speech_record(
                        &mqtt_s,
                        &udp_s,
                        &voice_cfg,
                        stt_listen.as_deref(),
                        speech,
                    )
                    .await
                    {
                        error!(error = %e, "record/listen pipeline error");
                    }
                }
            });
        }
        VoicePhase::Full => {
            let stt: Arc<dyn SttEngine> = Arc::from(build_full_stt(&cfg.stt)?);
            let tts: Arc<dyn TtsEngine> = Arc::from(build_tts(&cfg.tts)?);
            let dialog = dialog
                .clone()
                .ok_or_else(|| anyhow::anyhow!("dialog engine missing in full phase"))?;
            let mqtt_s = mqtt.clone();
            let udp_s = udp.clone();
            let voice_cfg = cfg.voice.clone();
            tokio::spawn(async move {
                while let Some(speech) = speech_rx.recv().await {
                    if let Err(e) = process_speech_full(
                        &mqtt_s, &udp_s, &dialog, &stt, &tts, &voice_cfg, speech,
                    )
                    .await
                    {
                        error!(error = %e, "speech pipeline error");
                    }
                }
            });
        }
    }

    info!(
        boot_ms = boot.elapsed().as_millis() as u64,
        "bar-core started"
    );
    tokio::signal::ctrl_c().await?;
    info!("shutting down");
    Ok(())
}

async fn handle_mqtt(mqtt: &SharedMqtt, udp: &Arc<UdpServer>, ev: MqttEvent) -> Result<()> {
    let topic = ev.topic;
    let payload = ev.payload;

    let want_product = mqtt.product_id();
    if !want_product.is_empty() {
        if let Some(p) = product_id_from_topic(&topic) {
            if p != want_product {
                return Ok(());
            }
        }
    }

    if topic.ends_with("/status") {
        if let Some(device_id) = device_id_from_topic(&topic) {
            let online = payload
                .get("online")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !online {
                warn!(%device_id, "device offline — drop sessions");
                udp.drop_device_sessions(&device_id).await;
            }
        }
        return Ok(());
    }

    if !topic.ends_with("/event") {
        return Ok(());
    }

    let Some(device_id) = device_id_from_topic(&topic) else {
        warn!(%topic, "cannot parse device_id");
        return Ok(());
    };

    let event_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match event_type {
        "wake_word" => {
            info!(%device_id, "wake_word — starting session");
            start_voice_session(mqtt, udp, &device_id, VoiceSessionPurpose::Listen).await?;
        }
        "session_closed" => {
            let sid = payload
                .get("session_id")
                .or_else(|| payload.get("data").and_then(|d| d.get("session_id")))
                .and_then(|v| v.as_str());
            match sid {
                Some(sid) => {
                    info!(%device_id, session_id = sid, "session_closed");
                    udp.close_session(sid).await;
                }
                None => {
                    // The firmware event predates the data.session_id field, so
                    // the id is often absent — flush whatever the device managed
                    // to uplink instead of throwing the utterance away.
                    warn!(%device_id, "session_closed without session_id — flush device session");
                    udp.close_device_sessions(&device_id).await;
                }
            }
        }
        other => {
            info!(%device_id, event = other, "unhandled event");
        }
    }
    Ok(())
}

struct LiveStt {
    stream: SherpaStream,
    device_id: String,
    last_partial: String,
    last_final: String,
    touched: Instant,
}

async fn run_listen_stream(url: String, mut rx: mpsc::Receiver<SttPcmChunk>) {
    let mut live: HashMap<String, LiveStt> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            chunk = rx.recv() => {
                let Some(chunk) = chunk else { break; };
                if chunk.eos {
                    if let Some(sess) = live.remove(&chunk.session_id) {
                        finish_live(&chunk.session_id, sess).await;
                    }
                    continue;
                }
                let sess = live.entry(chunk.session_id.clone()).or_insert_with(|| LiveStt {
                    stream: SherpaStream::new(url.clone()),
                    device_id: chunk.device_id.clone(),
                    last_partial: String::new(),
                    last_final: String::new(),
                    touched: Instant::now(),
                });
                sess.touched = Instant::now();
                sess.device_id = chunk.device_id.clone();
                match sess.stream.push_pcm(&chunk.pcm).await {
                    Ok(Some(r)) => log_stream(&chunk.device_id, &chunk.session_id, sess, r.text, r.is_final),
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            device_id = %chunk.device_id,
                            session = %chunk.session_id,
                            error = %e,
                            "sherpa stream failed"
                        );
                        live.remove(&chunk.session_id);
                    }
                }
            }
            _ = tick.tick() => {
                let stale: Vec<String> = live
                    .iter()
                    .filter(|(_, s)| s.touched.elapsed() > Duration::from_secs(3))
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in stale {
                    if let Some(sess) = live.remove(&id) {
                        warn!(session = %id, "sherpa stream idle — finish");
                        finish_live(&id, sess).await;
                    }
                }
            }
        }
    }
}

fn log_stream(device_id: &str, session_id: &str, sess: &mut LiveStt, text: String, is_final: bool) {
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    if is_final {
        if text != sess.last_final {
            info!(%device_id, session = %session_id, %text, "utterance");
            sess.last_final = text.clone();
            sess.last_partial.clear();
        }
        return;
    }
    // Keep the growing hypothesis for EOS fallback. Do not log it:
    // each partial repeats the whole phrase and looks like text collection.
    if text != sess.last_partial {
        sess.last_partial = text;
    }
}

async fn finish_live(session_id: &str, mut sess: LiveStt) {
    let device_id = sess.device_id.clone();
    match sess.stream.finish().await {
        Ok(Some(r)) => {
            let text = r.text.trim().to_string();
            if !text.is_empty() && text != sess.last_final {
                info!(%device_id, session = %session_id, %text, "utterance");
            } else if text.is_empty() && sess.last_final.is_empty() {
                if !sess.last_partial.is_empty() {
                    info!(%device_id, session = %session_id, text = %sess.last_partial, "utterance");
                } else {
                    info!(%device_id, session = %session_id, "utterance: (empty)");
                }
            }
        }
        Ok(None) => {
            if sess.last_final.is_empty() {
                if !sess.last_partial.is_empty() {
                    info!(%device_id, session = %session_id, text = %sess.last_partial, "utterance");
                } else {
                    info!(%device_id, session = %session_id, "utterance: (empty)");
                }
            }
        }
        Err(e) => warn!(%device_id, session = %session_id, error = %e, "sherpa finish failed"),
    }
}

/// Record: close session after EOS. Listen: keep UDP session open for /play.
async fn process_speech_record(
    mqtt: &SharedMqtt,
    udp: &Arc<UdpServer>,
    voice: &crate::config::VoicePipelineConfig,
    stt: Option<&dyn SttEngine>,
    speech: SpeechComplete,
) -> Result<()> {
    let device_id = speech.device_id.clone();
    let session_id = speech.session_id.clone();
    let ms = (speech.pcm.len() as f64 / (16000.0 * 2.0) * 1000.0) as u64;
    let rms = rms_i16(&speech.pcm);
    let min_bytes = ((voice.min_recording_ms as f64) * 16000.0 * 2.0 / 1000.0) as usize;

    if speech.pcm.len() < min_bytes {
        warn!(
            %device_id,
            session = %session_id,
            pcm_bytes = speech.pcm.len(),
            duration_ms = ms,
            min_recording_ms = voice.min_recording_ms,
            rms,
            "EOS tail short"
        );
    } else {
        info!(
            %device_id,
            session = %session_id,
            pcm_bytes = speech.pcm.len(),
            duration_ms = ms,
            rms,
            "EOS"
        );
    }

    if voice.phase == VoicePhase::Listen {
        if let Some(stt) = stt {
            if speech.pcm.len() >= min_bytes && rms >= voice.min_rms {
                match stt.transcribe(&speech.pcm).await {
                    Ok(text) => {
                        let text = text.trim().to_string();
                        if text.is_empty() {
                            info!(%device_id, session = %session_id, "utterance: (empty)");
                        } else {
                            info!(%device_id, session = %session_id, %text, "utterance");
                        }
                    }
                    Err(e) => {
                        warn!(%device_id, session = %session_id, error = %e, "utterance STT failed");
                    }
                }
            } else {
                info!(
                    %device_id,
                    session = %session_id,
                    pcm_bytes = speech.pcm.len(),
                    rms,
                    "utterance skipped (short/quiet)"
                );
            }
        }

        // Face waits in Playback; UI POST /play uses this live session.
        info!(%device_id, session = %session_id, "listen EOS — session stays open for /play");
        let _ = mqtt
            .publish_attributes(
                &device_id,
                json!({"ui_state": "thinking", "ui_text": "Ready for play"}),
            )
            .await;
        return Ok(());
    }

    info!(%device_id, session = %session_id, "EOS - session closing");
    udp.close_session(&session_id).await;
    mqtt.publish_attributes(
        &device_id,
        json!({
            "ui_state": "idle",
            "ui_text": "",
            "session_status": "closed",
            "session_id": session_id,
        }),
    )
    .await?;
    Ok(())
}

/// Where to speak the answer: the session the request came in on while it lives,
/// otherwise whatever session the face moved to, otherwise one core opens itself.
/// `None` means the device has no session and could not be asked for one.
async fn reply_target(
    udp: &Arc<UdpServer>,
    mqtt: &SharedMqtt,
    device_id: &str,
    asked_on: u32,
) -> Result<Option<u32>> {
    if udp.has_session(asked_on).await {
        return Ok(Some(asked_on));
    }
    if let Some(live) = udp.find_udp_session_id(device_id).await {
        info!(%device_id, asked_on, live, "reply follows the face into its current session");
        return Ok(Some(live));
    }
    info!(%device_id, asked_on, "reply session gone — opening a voice message");
    start_voice_session(mqtt, udp, device_id, VoiceSessionPurpose::Play).await?;
    Ok(udp.find_udp_session_id(device_id).await)
}

/// A re-armed session has no peer address until the face answers the RPC.
const ADDR_WAIT_MS: u64 = 6_000;
/// Let `ui_state=speaking` reach the face and enter Playback before frame one.
const PLAYBACK_SETTLE_MS: u64 = 400;

async fn process_speech_full(
    mqtt: &SharedMqtt,
    udp: &Arc<UdpServer>,
    dialog: &Arc<DialogEngine>,
    stt: &Arc<dyn SttEngine>,
    tts: &Arc<dyn TtsEngine>,
    voice: &crate::config::VoicePipelineConfig,
    speech: SpeechComplete,
) -> Result<()> {
    let device_id = speech.device_id.clone();
    let udp_session_id = speech.udp_session_id;
    let voice_min_rms = voice.min_rms;
    let min_pcm = ((voice.min_recording_ms as f64) * 16000.0 * 2.0 / 1000.0) as usize;

    let keepalive = {
        let udp = udp.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let _ = udp.send_keepalive(udp_session_id).await;
            }
        })
    };

    let result = async {
        mqtt.publish_attributes(
            &device_id,
            json!({"ui_state": "thinking", "ui_text": "Thinking..."}),
        )
        .await?;

        let text = if speech.pcm.len() < min_pcm {
            String::new()
        } else if rms_i16(&speech.pcm) < voice_min_rms {
            warn!(
                rms = rms_i16(&speech.pcm),
                min = voice_min_rms,
                "audio too quiet"
            );
            String::new()
        } else {
            match stt.transcribe(&speech.pcm).await {
                Ok(text) => text,
                Err(e) => {
                    warn!(%device_id, error = %e, "STT request failed");
                    String::new()
                }
            }
        };

        let reply = if text.trim().is_empty() {
            "Не расслышал, повтори пожалуйста".to_string()
        } else {
            info!(%device_id, %text, "stt ok");
            dialog.process_utterance(&device_id, &text).await?
        };

        let pcm = tts.synthesize(&reply).await?;

        // Synthesis outlives the take: the face leaves its session as soon as its
        // own audio is over, so the id this transcript arrived on is usually dead
        // by the time an answer exists. Speak on a session the device still has.
        let Some(target) = reply_target(udp, mqtt, &device_id, udp_session_id).await? else {
            info!(%device_id, "reply dropped — no session to speak on");
            return Ok(());
        };
        // A re-armed session only learns the peer address when the face answers
        // the RPC, and the frames are useless without it.
        if let Err(e) = udp.wait_device_addr(target, ADDR_WAIT_MS).await {
            warn!(%device_id, error = %e, "reply dropped — device never opened the socket");
            return Ok(());
        }

        mqtt.publish_attributes(
            &device_id,
            json!({"ui_state": "speaking", "ui_text": reply}),
        )
        .await?;
        // Entering Playback drains the queue, so frames sent before the attribute
        // lands would be thrown away.
        tokio::time::sleep(Duration::from_millis(PLAYBACK_SETTLE_MS)).await;

        udp.send_pcm_response(target, &pcm).await?;

        mqtt.publish_attributes(&device_id, json!({"ui_state": "idle", "ui_text": ""}))
            .await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    keepalive.abort();
    if let Err(e) = &result {
        let _ = mqtt
            .publish_attributes(
                &device_id,
                json!({
                    "ui_state": "idle",
                    "ui_text": "Error occurred",
                    "session_id": "",
                    "session_status": "closed"
                }),
            )
            .await;
        return Err(anyhow::anyhow!(e.to_string()));
    }
    Ok(())
}

fn rms_i16(pcm: &[u8]) -> f32 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let mut n = 0usize;
    for c in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([c[0], c[1]]) as f64;
        sum += s * s;
        n += 1;
    }
    if n == 0 {
        0.0
    } else {
        (sum / n as f64).sqrt() as f32
    }
}
