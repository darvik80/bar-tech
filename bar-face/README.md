# bar-face

ESP32-S3 firmware for the virtual bartender face: wake word (esp-sr), display assets, Opus-over-UDP voice, MQTT via Cogitor IoT.

Forked from `embed-ai-assistant`. Protocol contracts (`cogitor.session.control`, UDP framing, `ui_state`) are unchanged. Phase-1 pour is RPC stub `bar.pour` only.

## Boards

| Board | Display | Audio | Switch |
|-------|---------|-------|--------|
| `ai` (default) | ST7789 | ES8311 | `.\tools\select-board.ps1 ai` |
| `gc9a01` | GC9A01 round | PWM GPIO13 | `.\tools\select-board.ps1 gc9a01` |

Pin maps: [HARDWARE.md](HARDWARE.md).

## Build

```powershell
idf.py set-target esp32s3
idf.py build flash monitor
```

Requires sibling `embed-framework` via `EXTRA_COMPONENT_DIRS` / `main/idf_component.yml`.
