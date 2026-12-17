# Smoke checklist

## Phase 1 (record)

- [x] iot-platform MQTT broker running; plugin `bar-core` online
- [x] `bar-core` `voice.phase: record` — logs `voice pipeline phase=Record`
- [x] `GET http://127.0.0.1:8091/health` → `{"ok":true,"service":"bar-core"}`
- [x] Firmware build with `CONFIG_BAR_FACE_ENABLE_VOICE=y` (`bar-face.bin` ready)
- [ ] Flash device (USB COM must be present), boot hear `*-speak` **once**
- [ ] Wake word → face listen; bar-core logs `wake_word` + `session.control start`
- [ ] Speak → `END_OF_SPEECH` → file `data/recordings/{device}_{session}_{ts}.wav`
- [ ] Face returns to idle (`ui_state=idle`); **no** slideshow speak loop

```powershell
cd D:\Projects\cpp\embed-dev\bar-tech\bar-core
$env:OPUS_BUNDLED = "1"
cargo run -- config.yaml

cd D:\Projects\cpp\embed-dev\bar-tech\bar-face
idf.py -p COMxx flash monitor
```

## Full pipeline (later)

- [ ] `voice.phase: full` + STT/TTS backends
- [ ] Spoken reply → face speaking
- [ ] Ask «налей триста лагера» → tool `pour` → device RPC stub
- [ ] `POST /v1/rag/reload` after editing knowledge md
