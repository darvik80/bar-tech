# bar-core

Rust business service for bar-tech. Connects to **iot-platform-go as an external MQTT plugin** (rules bus), runs Opus UDP sessions, STT/TTS (local|cloud), RAG, OpenAI-compatible LLM dialog, pour stub.

The service is one package. During listening, it can stream PCM to sherpa-onnx over a WebSocket and receive partial recognition results. A session continues until silence marks the end of speech. Recorded sessions are written as WAV files under `data/recordings/`, and the files are rotated.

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

4. Start bar-core — it `POST /api/v1/plugins/external`, overwrites broker/user/pass in memory from the response, and skips registering on later runs. Registering rotates `mqtt_pass`, so paste the returned password into `config.yaml` (otherwise a run without `IOT_ADMIN_TOKEN` gets `NotAuthorized`).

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
| POST | `/v1/devices/{id}/dialog` | Text dialog (`{"text":"..."}`) → LLM + tools (needs `voice.phase: full`) |
| POST | `/v1/rag/reload` | Re-embed `data/knowledge/*.md` |

Open `http://127.0.0.1:8091/` while `cargo run` — same process, no extra app.

## Device tools

In `voice.phase: full` the dialog LLM gets `pour`, `list_devices` and `device_command`.
Device data come from platform external-plugin discovery over the rules bus
(`platform.list_devices`, `platform.invoke_rpc`; see platform docs
`docs/ru/20-external-plugin-discovery.md`):
`list_devices` syncs device ids, names and status from the platform, and
`device_command` queues the RPC through `platform.invoke_rpc` (`wait: false`) and
reports the `request_id`. `devices.aliases` lends human names the LLM can search by:

```yaml
devices:
  enabled: true
  aliases:                            # names the LLM can search by
    гирлянда: "esp32-s3-garland"
```

Aliases seed known ids with status `unknown` until discovery returns them. Devices
are addressed only by device id or alias — aliases are the only extra human names
bar-core keeps locally.

## Local stack

Any OpenAI-compatible server works for `llm` (local `llama-server` or a cloud provider —
OpenRouter, OpenAI, DeepSeek, Qwen/DashScope — only `base_url`/`model`/`api_key_env` change).
The key comes from `llm.api_key_env`, or from `llm.api_key` written straight into the
gitignored `config.yaml` (literal wins over the env var, an empty string falls back to it).
With `llm.provider: gemini`, bar-core stops forcing greedy decoding, because Gemini's
OpenAI layer honours `tool_choice: "required"` on its own; point `rag.embed_model` at a Gemini
embedding model too, since embeddings use the same `llm.base_url`, and `rag.reindex()` rebuilds
the stored vectors on the next start.
Local STT is whisper-server (`stt.local.base_url`, default `http://127.0.0.1:8082`),
local TTS is piper CLI (`tts.local.binary_path`, `model_dir`, `voice`).

Install/update local LLM and TTS (downloads a llama.cpp Windows build, GGUF model,
`piper-tts` package and piper voice model into the paths from `config.yaml`):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-ai.ps1
powershell -ExecutionPolicy Bypass -File scripts\install-ai.ps1 -Component llm -Backend cpu
powershell -ExecutionPolicy Bypass -File scripts\install-ai.ps1 -Component tts -Force
```

LLM paths come from `llm.server.binary_path` / `llm.server.model_path` (or `-LlamaDir` /
`-ModelPath`). TTS voice files go to `tts.local.model_dir` for `tts.local.voice` (or
`-PiperModelDir` / `-PiperVoice`); if `tts.local.binary_path` does not exist, pip installs
`piper-tts` and the script reports where `piper.exe` landed. Existing files are kept unless `-Force`
is passed. Defaults:
llama.cpp `b10470` (Vulkan) + `Qwen3-4B-Instruct-2507-Q4_K_M.gguf`; override with
`-Backend`, `-LlamaBuild`, `-ModelUrl`, `-VoiceUrl`, `-VoiceConfigUrl` or
`BAR_LLAMA_BACKEND`, `BAR_LLAMA_BUILD`, `BAR_LLM_MODEL_URL`. Downloads require `curl.exe`;
`piper-tts` installation requires Python 3.10+ with pip.

Start/stop/restart the local speech services (STT daemon + TTS self-test):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1            # restart STT + TTS self-test
powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1 -Action status
powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1 -Action stop
powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1 -Component stt
powershell -ExecutionPolicy Bypass -File scripts\restart-ai.ps1 -Component tts
```

The dialog LLM is not managed here — choose it in `config.yaml` (`llm.base_url`,
`llm.provider`), a local llama-server or a cloud provider. STT host/port/language come from
`stt.local.*`; the whisper-server binary, model and thread count from `stt.server.*`
(`binary_path`, `model_path`, `threads`), or accept `-WhisperServer`, `-WhisperModel`,
`-WhisperThreads` and `BAR_WHISPER_*` / `BAR_STT_*` env vars. Readiness is a live listener on
the STT port plus a running process, because the whisper.cpp server builds without a health
route. Piper is a one-shot CLI used per request, so TTS "restart" kills
lingering `piper` processes and runs a short synthesis self-test instead of starting a daemon.
Logs: `data/logs/whisper-server.log` and `data/logs/whisper-server.err.log`.

## Layout

Single package (no workspace). Modules under `src/`:

`config`, `mqtt`, `media/` (udp+opus), `voice/` (stt/tts), `llm`, `rag`, `dialog`, `devices`, `storage`, `api`, `main`.
