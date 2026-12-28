# Changelog

## 2026-12-28

### Changed

- `bar-face` builds on the sibling `cogitor-iot-sdk` instead of embed-framework: the face draws through `cogitor-display`, reaches the platform through `cogitor-iot`, and keeps its own task, queue, buffer and channel helpers in `bar_support`. Volume buttons now sit directly on the SDK's ESP32 HAL, because the SDK has no button service to subscribe to.
- `bar-core` resamples both synthesized and uploaded audio through one band-limited resampler, sends the answer on an absolute schedule behind a short pre-roll, and restarts the codec for every reply.
- A device is touched only when a guest names both the action and the thing to act on.

### Added

- `session_closed` carries the session id inside `data`, and the bridge can now close one session, close everything a device holds, or drop the audio with it.

### Why

The SDK components are the ones the rest of the firmware uses, so the face stops carrying private copies of an RTOS wrapper. One resampler keeps the answer from arriving tuned differently from the question, and pacing against a clock rather than sleeping between sends stops the ring buffer at the speaker from running dry — that was the stutter. Forcing a tool call on a single matching word made the bar pour light on the garland for requests that never mentioned it. `data` is the only place the platform's event ingest forwards a value, so an id kept at the top level never reached the bridge, which then had to guess which session to flush.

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
