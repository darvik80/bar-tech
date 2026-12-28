# Changelog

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
