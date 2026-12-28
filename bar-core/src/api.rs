use crate::dialog::DialogEngine;
use crate::media::{decode_to_pcm16_16k, LiveDevice, UdpServer};
use crate::mqtt::SharedMqtt;
use crate::rag::{RagIndex, ReindexStats};
use crate::storage::{Database, Device, KbDoc};
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct ApiState {
    pub db: Database,
    pub rag: Arc<RagIndex>,
    pub udp: Arc<UdpServer>,
    pub mqtt: SharedMqtt,
    pub dialog: Option<Arc<DialogEngine>>,
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/", get(ui_page))
        .route("/health", get(health))
        .route("/v1/devices", get(list_devices))
        .route("/v1/devices/live", get(list_live_devices))
        .route("/v1/devices/{device_id}/play", post(play_audio))
        .route("/v1/devices/{device_id}/dialog", post(text_dialog))
        .route("/v1/rag/reload", post(reload_rag))
        .route("/v1/knowledge", get(list_knowledge).post(upsert_knowledge))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Bootstrap UI: live device + upload wav/mp3 → POST /play (same process).
async fn ui_page() -> Html<&'static str> {
    Html(UI_HTML)
}

async fn health() -> Json<Value> {
    Json(json!({"ok": true, "service": "bar-core"}))
}

const UI_HTML: &str = r#"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>bar-core</title>
<link href="https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/css/bootstrap.min.css" rel="stylesheet"
  integrity="sha384-QWTKZyjpPEjISv5WaRU9OFeRpok6YctnYmDr5pNlyT2bRjXh0JMhjY6hW+ALEwIH" crossorigin="anonymous"/>
<style>
  body { min-height: 100vh; background: linear-gradient(160deg, #0f172a 0%, #1e293b 45%, #0f766e 100%); }
  .card-log { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: .8rem;
              max-height: 16rem; overflow-y: auto; white-space: pre-wrap; }
  .brand-mark { letter-spacing: .04em; }
</style>
</head>
<body class="text-light">
<nav class="navbar navbar-dark bg-dark bg-opacity-50 border-bottom border-secondary border-opacity-25">
  <div class="container py-1">
    <span class="navbar-brand mb-0 h1 brand-mark fs-5">bar-core</span>
    <span class="badge text-bg-success" id="status-badge">ready</span>
  </div>
</nav>
<main class="container py-4" style="max-width: 40rem;">
  <div class="card shadow-lg border-0 bg-dark bg-opacity-75 text-light mb-3">
    <div class="card-body p-4">
      <h2 class="h5 card-title mb-1">Voice message</h2>
      <p class="card-text text-secondary small mb-4">
        Opens UDP session if needed, then Opus downlink to the device.
      </p>
      <div class="mb-3">
        <label class="form-label" for="device">Device</label>
        <div class="input-group">
          <input type="text" class="form-control form-control-lg" id="device" list="device-list"
                 placeholder="device_id" autocomplete="off"/>
          <button type="button" class="btn btn-outline-light" id="refresh" title="Refresh live list">↻</button>
        </div>
        <datalist id="device-list"></datalist>
        <div class="form-text text-secondary">Live sessions + known devices from DB</div>
      </div>
      <div class="mb-4">
        <label class="form-label" for="file">Audio</label>
        <input type="file" class="form-control" id="file" accept=".wav,.mp3,audio/*"/>
        <div class="form-text text-secondary">WAV or MP3 → PCM 16&nbsp;kHz mono</div>
      </div>
      <button type="button" class="btn btn-teal btn-lg w-100 btn-success" id="send">
        Send to device
      </button>
    </div>
  </div>
  <div class="card border-0 bg-dark bg-opacity-50">
    <div class="card-header d-flex justify-content-between align-items-center py-2 small text-secondary">
      <span>Log</span>
      <button type="button" class="btn btn-sm btn-link text-secondary text-decoration-none p-0" id="clear-log">clear</button>
    </div>
    <div class="card-body py-2">
      <div id="log" class="card-log text-info-emphasis text-light opacity-75"></div>
    </div>
  </div>
</main>
<script src="https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/js/bootstrap.bundle.min.js"
  integrity="sha384-YvpcrYf0tY3lHB60NNkmXc5s9fDVZLESaAA55NDzOxhy9GkcIdslK1eN7N6jIeHz" crossorigin="anonymous"></script>
<script>
const logEl = document.getElementById('log');
const badge = document.getElementById('status-badge');
function setStatus(text, cls) {
  badge.className = 'badge ' + (cls || 'text-bg-secondary');
  badge.textContent = text;
}
function log(m) {
  const t = new Date().toLocaleTimeString();
  logEl.textContent += '[' + t + '] ' + m + '\n';
  logEl.scrollTop = logEl.scrollHeight;
}
document.getElementById('clear-log').onclick = () => { logEl.textContent = ''; };
async function refresh() {
  setStatus('refresh…', 'text-bg-warning');
  const [liveR, knownR] = await Promise.all([
    fetch('/v1/devices/live'),
    fetch('/v1/devices')
  ]);
  const live = await liveR.json();
  const known = await knownR.json();
  const dl = document.getElementById('device-list');
  dl.innerHTML = '';
  const seen = new Set();
  for (const d of live) {
    seen.add(d.device_id);
    const o = document.createElement('option');
    o.value = d.device_id;
    o.label = d.session_id + (d.has_addr ? ' · UDP' : ' · no addr');
    dl.appendChild(o);
  }
  for (const d of known) {
    if (seen.has(d.device_id)) continue;
    const o = document.createElement('option');
    o.value = d.device_id;
    o.label = 'known';
    dl.appendChild(o);
  }
  if (live.length === 1 && !document.getElementById('device').value) {
    document.getElementById('device').value = live[0].device_id;
  }
  setStatus('live ' + live.length, live.length ? 'text-bg-success' : 'text-bg-secondary');
  log('live=' + live.length + ' known=' + known.length);
}
document.getElementById('refresh').onclick = () => refresh().catch(e => {
  setStatus('error', 'text-bg-danger');
  log('err ' + e);
});
document.getElementById('send').onclick = async () => {
  const id = document.getElementById('device').value.trim();
  const f = document.getElementById('file').files[0];
  if (!id) { log('no device'); setStatus('no device', 'text-bg-warning'); return; }
  if (!f) { log('no file'); setStatus('no file', 'text-bg-warning'); return; }
  const fd = new FormData();
  fd.append('file', f, f.name);
  const btn = document.getElementById('send');
  btn.disabled = true;
  setStatus('sending…', 'text-bg-primary');
  log('POST /v1/devices/' + id + '/play …');
  try {
    const r = await fetch('/v1/devices/' + encodeURIComponent(id) + '/play', { method: 'POST', body: fd });
    const t = await r.text();
    log(r.status + ' ' + t);
    setStatus(r.ok ? 'sent' : 'fail ' + r.status, r.ok ? 'text-bg-success' : 'text-bg-danger');
  } catch (e) {
    log('err ' + e);
    setStatus('error', 'text-bg-danger');
  } finally {
    btn.disabled = false;
  }
};
refresh().catch(e => { setStatus('error', 'text-bg-danger'); log('err ' + e); });
</script>
</body>
</html>
"#;

async fn list_devices(State(st): State<ApiState>) -> Json<Vec<Device>> {
    Json(st.db.list_devices().unwrap_or_default())
}

async fn list_live_devices(State(st): State<ApiState>) -> Json<Vec<LiveDevice>> {
    Json(st.udp.list_live().await)
}

async fn text_dialog(
    State(st): State<ApiState>,
    Path(device_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let dialog = st.dialog.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "voice.phase is not full".to_string(),
    ))?;
    let text = body
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "text required".into()));
    }
    let reply = dialog
        .process_utterance(&device_id, text)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "reply": reply})))
}

async fn reload_rag(
    State(st): State<ApiState>,
) -> Result<Json<ReindexStats>, (StatusCode, String)> {
    st.rag
        .reindex()
        .await
        .map(Json)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn list_knowledge(State(st): State<ApiState>) -> Json<Vec<KbDoc>> {
    Json(st.db.list_docs().unwrap_or_default())
}

#[derive(Deserialize)]
struct KnowledgeBody {
    kind: String,
    #[serde(default)]
    title: String,
    body: String,
    #[serde(default)]
    tags: String,
    /// device_id for per-device memory; empty = global knowledge.
    #[serde(default)]
    scope: String,
}

/// Add or replace a knowledge doc (`kind` menu|faq|fact|joke|story|phrase|
/// persona); the same kind+title+scope is updated in place. Indexed at once.
async fn upsert_knowledge(
    State(st): State<ApiState>,
    Json(req): Json<KnowledgeBody>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let kind = req.kind.trim();
    if kind.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "kind required".into()));
    }
    if req.body.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "body required".into()));
    }
    let title = if req.title.trim().is_empty() {
        kind.to_string()
    } else {
        req.title.trim().to_string()
    };
    let id = st
        .rag
        .add_doc(kind, &title, &req.body, req.tags.trim(), req.scope.trim())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    info!(kind, %title, id, "knowledge doc upserted");
    Ok(Json(json!({"ok": true, "id": id})))
}

#[derive(Serialize)]
struct PlayResp {
    ok: bool,
    device_id: String,
    pcm_bytes: usize,
    message: String,
}

async fn play_audio(
    State(st): State<ApiState>,
    Path(device_id): Path<String>,
    mut multipart: Multipart,
) -> Result<Json<PlayResp>, (StatusCode, String)> {
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = String::from("audio.bin");

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "audio" || name.is_empty() {
            if let Some(fname) = field.file_name().map(|s| s.to_string()) {
                filename = fname;
            }
            let data = field
                .bytes()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            file_bytes = Some(data.to_vec());
            break;
        }
    }

    let data = file_bytes.ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "multipart field 'file' required".into(),
        )
    })?;

    let pcm = decode_to_pcm16_16k(&data, &filename)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("decode: {e}")))?;

    let _ = st.db.get_or_create_device(&device_id);

    let mut udp_id = st.udp.find_udp_session_id(&device_id).await;
    if udp_id.is_none() {
        info!(%device_id, "play: core initiates voice-message session");
        start_voice_session(&st.mqtt, &st.udp, &device_id, VoiceSessionPurpose::Play)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        udp_id = st.udp.find_udp_session_id(&device_id).await;
    }

    let udp_session_id = udp_id.ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "session not created".into(),
        )
    })?;

    if let Err(e) = st.udp.wait_device_addr(udp_session_id, 15_000).await {
        warn!(%device_id, error = %e, "play: waiting for device addr");
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            format!("device has no UDP yet (offline / RPC missed): {e}"),
        ));
    }

    let _ = st
        .mqtt
        .publish_attributes(
            &device_id,
            json!({"ui_state": "speaking", "ui_text": "Voice message"}),
        )
        .await;
    // Let MQTT ui_state=speaking reach the device and enter Playback
    // before the first Opus packet (Playback entry used to drain the queue).
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    if let Err(e) = st.udp.send_pcm_response(udp_session_id, &pcm).await {
        error!(%device_id, error = %e, "play send failed");
        let _ = st
            .mqtt
            .publish_attributes(&device_id, json!({"ui_state": "idle", "ui_text": ""}))
            .await;
        return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    let _ = st
        .mqtt
        .publish_attributes(&device_id, json!({"ui_state": "idle", "ui_text": ""}))
        .await;

    info!(%device_id, pcm_bytes = pcm.len(), file = %filename, "play ok");
    Ok(Json(PlayResp {
        ok: true,
        device_id,
        pcm_bytes: pcm.len(),
        message: format!("sent {filename}"),
    }))
}

#[derive(Debug, Clone, Copy)]
pub enum VoiceSessionPurpose {
    /// Device mic uplink (wake_word / listen).
    Listen,
    /// Core → device voice message (downlink only).
    Play,
}

impl VoiceSessionPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Listen => "listen",
            Self::Play => "play",
        }
    }
}

/// Open UDP session + `cogitor.session.control` start (wake or core-initiated play).
pub async fn start_voice_session(
    mqtt: &SharedMqtt,
    udp: &Arc<UdpServer>,
    device_id: &str,
    purpose: VoiceSessionPurpose,
) -> anyhow::Result<()> {
    let session = udp.create_session(device_id).await?;
    mqtt.publish_attributes(
        device_id,
        json!({
            "session_id": session.session_id,
            "session_status": "open",
        }),
    )
    .await?;
    mqtt.publish_command(
        device_id,
        "cogitor.session.control",
        json!({
            "action": "start",
            "purpose": purpose.as_str(),
            "session_id": session.session_id,
            "udp_session_id": session.udp_session_id,
            "server_ip": udp.advertise_ip(),
            "udp_port": udp.port(),
            "opus": {
                "sample_rate": 16000,
                "channels": 1,
                "bitrate": "auto",
                "frame_ms": 60
            }
        }),
    )
    .await?;
    info!(
        %device_id,
        purpose = purpose.as_str(),
        session = %session.session_id,
        server = %format!("{}:{}", udp.advertise_ip(), udp.port()),
        "session.control start sent"
    );
    Ok(())
}
