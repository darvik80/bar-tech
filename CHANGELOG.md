# Changelog

## 2026-12-29 — SDK components from the repository root

### Changed

- `bar-face` pins the Cogitor IoT SDK managed components to `v0.1.1`, where the `cogitor-*` ESP-IDF components moved from `ports/esp32/components/` to the repository root `components/`. Only the `path:` entries in `main/idf_component.yml` changed; both board profiles build from the tag, with `ai` unchanged at `0x25D130` and `gc9a01` within 224 bytes of its `v0.1.0` image (`0x1BDD20`).

### Why

The SDK keeps one component layout for both ways of consuming it — `EXTRA_COMPONENT_DIRS` against a local checkout and `git:` + `path:` through the component manager — so the port directory no longer hides the IDF port's components, and the pin resolves the same tree the SDK examples build.

## 2026-12-29 — app-owned state, pinned SDK v0.1.0

### Changed

- `bar-face` now pins the Cogitor IoT SDK managed components to `v0.1.0` instead of `master`, and replaces the removed `ServiceManager` with an app-local service chain that starts services in dependency order and rolls back the successful prefix on failure.
- Device state is no longer carried by file-scope globals: `BarFaceApp` owns the boot guard, display and volume services, `VolumeKeys` owns its overlay state, `AudioBusService` owns the ES8311 device handle, and the face display is injected instead of reached through a process-wide singleton.
- The broker connection always uses TLS with the pinned Cogitor CA, and Cogitor topics always use the short `/v1/...` layout; the obsolete `BAR_FACE_IOT_TLS` and `BAR_FACE_IOT_TOPIC_STYLE` options were removed.

## 2026-12-29 — managed SDK components

### Changed

- `bar-face` pulls the Cogitor IoT SDK from GitHub as ESP-IDF managed components (`git:` + `path:` entries in `bar-face/main/idf_component.yml`) instead of relative sibling `path:` entries. The SDK component directories are now self-contained, so the component manager fetches each module directly and resolves the transitive `cogitor-coap`, `cogitor-http` and `cogitor-motor` dependencies from the same repository.

## 2026-12-28 — knowledge base

### Changed

- Embeddings moved off the cloud to `fastembed` running in-process on CPU, chosen in `rag.embedding` (`engine: fastembed | gemini`, `model`, `cache_dir`); `gemini` still routes through `llm.base_url`. The e5 default (`multilingual-e5-small`) needs no API key, and its cosine cut-off defaults to `0.83` (Gemini keeps `0.1`).
- SQLite is the source of truth for the knowledge base: `kb_doc` holds the documents, `rag_chunk` their derived vectors keyed by content hash plus embedder model, and `told` what a device has already heard. `data/knowledge/*.md` is imported once as a seed and later edits to those files never overwrite the database.
- Reindex is incremental: unchanged chunks keep their vectors, a changed chunk re-embeds alone, and switching the embedding model re-embeds everything under the new model id. The legacy `rag_chunk` table is dropped and rebuilt on first open.
- FAQ bullets are indexed one item per chunk, and rotation kinds (joke, phrase, story) stay out of similarity retrieval: before, one question pulled four jokes into the prompt at once. The e5 cut-off was calibrated on live bar queries (`0.83` separates facts from chit-chat; closing-hours, toilet and card answers score 0.85–0.89).
- Jokes, phrases and stories are picked fresh for every chat turn (one per turn, never repeating to the same device until all were told, then recycling the oldest) instead of relying on similarity alone.
- The barista's persona lives in the knowledge base (`kind: persona`) and is appended to the system prompt; the built-in prompt keeps only the rules.
- A chat turn remembers what the guest said (`kind: guest`, scoped to the device, pruned to 200 per device and aged out by `db.retention_days`), and a device command that actually applied is recorded as `kind: event` for the device.
- The embedding model loads in a background task after HTTP, MQTT and UDP are already up: the process starts in ~40 ms and logs `rag ready` with `elapsed_ms` (~5 s in a debug build) once the ONNX session is loaded and reindexed. Until then retrieval serves rotation items only and `/v1/rag/reload` answers with an error.

### Added

- `GET /v1/knowledge` lists documents; `POST /v1/knowledge` upserts one (`kind`, `title`, `body`, `tags`, `scope`) and indexes it at once. `POST /v1/rag/reload` now returns reindex stats (`seeded`, `docs`, `chunks`, `embedded`, `reused`, `removed`, `failed`).
- Optional local mini-model for device commands in `llm.local` (off by default): when enabled, device-action turns try the local llama-server first and fall back to the cloud model on error, timeout or a missing tool call; conversation turns always stay on the cloud model.
- Seed corpus for the bar: `persona.md`, `jokes.md`, `stories.md`, `phrases.md` next to the existing `menu.md` and `faq.md`.

### Why

Every reindex used to pay for cloud embeddings of the whole corpus, and editing a single FAQ line meant paying again for everything. Vectors are derived data the bar can compute locally in a couple of seconds on its own CPU, so they no longer depend on an API key or a network round trip at startup. Keeping documents, vectors and delivery history in SQLite lets a guest be remembered across turns and lets a joke stop repeating once told, which a read-only markdown seed could not do.

## 2026-12-28

### Changed

- `bar-face` builds on the sibling `cogitor-iot-sdk` instead of embed-framework: the face draws through `cogitor-display`, reaches the platform through `cogitor-iot`, and keeps its own task, queue, buffer and channel helpers in `bar_support`. Volume buttons now sit directly on the SDK's ESP32 HAL, because the SDK has no button service to subscribe to.
- `bar-core` resamples both synthesized and uploaded audio through one band-limited resampler, sends the answer on an absolute schedule behind a short pre-roll, and restarts the codec for every reply.
- A device is touched only when a guest names both the action and the thing to act on. A question about a device still gets the device table in the prompt, so reading costs one call instead of a lookup first.
- A read of device state waits for the device: `extension` with `config-get` answers with the live config in the first tool result instead of `pending`, and a write now waits too, so «готово» follows the device's own `code=0` rather than a queued publish. The platform call is held for five seconds to get the answer.
- `device_command` refuses an RPC the firmware would reject — `extension` without `action`, without `name`, or a `config-set` with no `config` never reaches the device, and the `params` schema now requires `action` and `name`.
- The bar answers a guest in its own voice: piper runs as a warm HTTP server, so a reply costs one synthesis instead of a model load, and the answer is spoken on whatever session the device lives on now, not on the one that died mid-turn.
- The full phase transcribes through the sherpa-onnx streaming server when `stt.stream_url` is set, and keeps whisper as the fallback: a 6 s clip went from 6,5 s of recognition to 389 ms.
- Every reply addresses the guest as «босс».

### Added

- `tts.local.base_url` — the piper HTTP server bar-core speaks through; empty falls back to the CLI.
- `session_closed` carries the session id inside `data`, and the bridge can now close one session, close everything a device holds, or drop the audio with it.
- `scripts/restart-ai.ps1` starts and stops the piper server, waits for `/health`, and pins `OPENBLAS_NUM_THREADS=1` around it.

### Why

The SDK components are the ones the rest of the firmware uses, so the face stops carrying private copies of an RTOS wrapper. One resampler keeps the answer from arriving tuned differently from the question, and pacing against a clock rather than sleeping between sends stops the ring buffer at the speaker from running dry — that was the stutter. Forcing a tool call on a single matching word made the bar pour light on the garland for requests that never mentioned it. `data` is the only place the platform's event ingest forwards a value, so an id kept at the top level never reached the bridge, which then had to guess which session to flush. Loading the voice per sentence took 8,5 s of the 15 s a guest waited to hear an answer that already existed, and whisper's fixed 30 s encoder window charged another five seconds for a question of three words. A state question used to end in `queued ... status=pending`: the model got no value, so it improvised another read or a write it was never asked for, and on the bench the device answers in 94–167 ms — one round trip the guest would happily pay for a true answer. The on/off complaints were the same hole from the other side: with `tool_choice` forced, five of seven voice commands in the log sent `params={}` — the smallest object the old schema accepted — the firmware answered 400, and the bar replied «Как скажешь» to a garland that never lit.

## 0.1.1 — 2026-12-19

### Changed

- `bar-face` waits for MultiNet initialization through `embed::BinarySemaphore`.
- `bar-face` uses the C++20 buffers from embed-framework and receives button events from the shared `ButtonService`.

### Why

The RTOS wrapper owns the semaphore lifetime, and the shared button service gives the product the same debounce and event delivery as the other firmware that uses embed-framework.

## 2026-12-18

### Added

- Microphone pre-roll, sent at the beginning of the uplink.
- Streaming recognition of the listening audio through sherpa-onnx on `bar-core`.

### Why

Pre-roll keeps the sound captured just before speech was detected, so the first syllables reach recognition. Streaming recognition returns partial text while the person is still speaking.

## 2026-12-17

### Added

- Release 0.1.1, with one version for `bar-face` and `bar-core`.
- Voice streaming until silence marks the end of speech.
- Rotation of WAV recordings on `bar-core`.

### Changed

- `bar-core` is a single package.
- The display dependency is `embed_display` from embed-framework.
- The VAD recording path was fixed.

### Why

One monorepo version keeps the device firmware and the server release together. Ending the stream on silence lets a complete utterance finish without a fixed recording length. Rotation limits the space used by saved recordings.
