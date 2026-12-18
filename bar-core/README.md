# bar-core

Rust business service for bar-tech. Connects to **iot-platform-go as an external MQTT plugin** (rules bus), runs Opus UDP sessions, STT/TTS (local|cloud), RAG, OpenAI-compatible LLM dialog, pour stub.

See platform docs: `iot-platform-go/docs/ru/08-external-plugins.md`.

## External plugin wiring

```
bar-core  ──MQTT──►  iot-platform broker
  sub  {rules_bus}/events/{account_slug}/{product}/#
  pub  {rules_bus}/commands/{account_slug}/{product}/{device}/rpc
       {rules_bus}/commands/{account_slug}/{product}/{device}/attributes/desired
```

Username always `extplg_{account_slug}_{plugin_id}` (ACL scoped to that account).

### Register

**A. Auto (preferred for first run)**

1. Copy `config.example.yaml` → `config.yaml`
2. Set `mqtt.platform_url` (e.g. `https://iot.cogitor.dev`)
3. Put admin JWT in env:

```powershell
$env:IOT_ADMIN_TOKEN = "<admin jwt>"
```

4. Start bar-core — it `POST /api/v1/plugins/external` and overwrites broker/user/pass from the response.

**B. Manual**

Settings → External Plugins → Add `bar-core`, copy `mqtt_user` / `mqtt_pass` into yaml (password shown once). Or:

```bash
curl -s -X POST https://iot.cogitor.dev/api/v1/plugins/external \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"id":"bar-core","name":"bar-core","description":"bartender voice core"}'
```

New password: `POST .../plugins/external/bar-core/regenerate-mqtt`.

## Build

Requires CMake (bundled libopus):

```powershell
$env:OPUS_BUNDLED = "1"
cargo build
```

## Run

```powershell
copy config.example.yaml config.yaml
# edit mqtt / advertise_ip / paths / keys
$env:OPUS_BUNDLED = "1"
# optional first-time register:
# $env:IOT_ADMIN_TOKEN = "..."
cargo run
```

Config path: `cargo run -- path\to\config.yaml`

### Voice phase 1 (record)

`voice.phase: record` (default in example): on `END_OF_SPEECH` writes
`data/recordings/{device}_{session}_{ts}.wav` and sets `ui_state=idle`.
No STT/LLM/TTS. Set `voice.phase: full` for the dialog pipeline.

## HTTP

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/` | Simple UI: live device + upload wav/mp3 |
| GET | `/health` | Liveness |
| GET | `/v1/devices` | Known devices |
| GET | `/v1/devices/live` | Open UDP sessions |
| POST | `/v1/devices/{id}/play` | Decode wav/mp3 → Opus UDP downlink |
| POST | `/v1/rag/reload` | Re-embed `data/knowledge/*.md` |

Open `http://127.0.0.1:8091/` while `cargo run` — same process, no extra app.

## Layout

Single package (no workspace). Modules under `src/`:

`config`, `mqtt`, `media/` (udp+opus), `voice/` (stt/tts), `llm`, `rag`, `dialog`, `storage`, `api`, `main`.
