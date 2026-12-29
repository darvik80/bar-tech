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

The Cogitor IoT SDK components are pulled from GitHub by the ESP-IDF component manager:
`main/idf_component.yml` declares each `cogitor-*` module with `git:` +
`path: components/cogitor-<name>` + a pinned tag, and the component manager resolves the
remaining transitive modules (coap, http, motor) from the same repository. No sibling
`cogitor-iot-sdk` checkout and no `EXTRA_COMPONENT_DIRS` are needed.

## Platform

Broker, credentials and Wi-Fi keys live in an untracked `sdkconfig.defaults.local`
(appended last by the top-level `CMakeLists.txt`), so committed defaults carry no
secrets. Both Cogitor brokers are issued by a private CA: `main/certs/cogitor_ca.pem`
is tracked and `main/certs/local_ca.pem` (bench root) is untracked; the two are
concatenated and embedded, and `IotService` verifies against that bundle rather than
the esp-idf public one. To move the device to another instance, create it there, drop
the new host and token into `sdkconfig.defaults.local`, and add that instance's root
certificate as `main/certs/local_ca.pem`.

```
CONFIG_BAR_FACE_IOT_HOST="iot.darvik.synology.me"
CONFIG_BAR_FACE_IOT_PORT=8883
CONFIG_BAR_FACE_IOT_ACCESS_TOKEN="<token shown once at device creation>"
```

The SDK supplies the Loop, the MQTT session and the SPI display/OTA backends. What the
framework used to do that the SDK does not is local: `bar_support` gives the C++20 buffer,
queue, task and mutex wrappers plus `LoopChannel` (the old `embed::Signal`), `bar_display`
decodes and paints the face assets, `boot_guard.hpp` counts boots and rolls a bad OTA image
back with `esp_ota_mark_app_invalid_rollback_and_reboot`, and the volume keys debounce
GPIO in `volume_buttons.cpp` over `cogitor::hal::esp32::GpioPin` and a Loop timer.
MultiNet init waits on `bar::Semaphore`. Voice capture keeps a pre-roll ring in PSRAM and
sends it at the start of the uplink. Streaming continues until silence ends the utterance.
Every audio, codec, model or transport failure degrades to "voice off" instead of stopping
the platform session.
