# bar-face hardware — two boards

Switch board (wipes `sdkconfig`, rebuilds defaults):

```powershell
.\tools\select-board.ps1 ai      # ST7789 + ES8311 (default)
.\tools\select-board.ps1 gc9a01  # round GC9A01 + PWM speaker
```

Or CMake: `-DBAR_FACE_BOARD=ai` / `-DBAR_FACE_BOARD=gc9a01` then delete `sdkconfig` and reconfigure.

---

## Board A — `ai` (embed-ai-assistant)

ST7789 + ES8311 (mic + speaker amp). **16 MB**, Octal PSRAM, `partitions_ota.csv`.

### Display ST7789 240×240

| Role | GPIO |
|------|------|
| SCK  | **14** |
| MOSI | **15** |
| DC   | **10** |
| CS   | **13** |
| RST  | **16** |
| BLK  | **21** |

SPI mode **3**, invert on, RGB order.

### Audio ES8311

| Role | GPIO |
|------|------|
| I2S MCLK | **5** |
| I2S BCK  | **4** |
| I2S WS   | **2** |
| I2S DOUT | **1** |
| I2S DIN  | **3** |
| AMP EN   | **8** |
| I2C SDA/SCL | **7** / **6** |

### Buttons (active-low → GND)

| Role | GPIO |
|------|------|
| BOOT (download only) | **0** |
| VOL+ | **40** |
| VOL− | **39** |

Short / hold: ±8 on ES8311 DAC register (also RPC `vol+` / `vol-`).

Speak: profile WAV (`barmen-speak.wav` / `cat-speak.wav`) → `AudioBusService` **once at boot** only.  
Voice on (`BAR_FACE_ENABLE_VOICE`): SessionManager + wake word + Opus UDP to bar-core.  
Profiles: menuconfig → Bar-face app → Face / voice profile.  
Do **not** PWM on GPIO13 — that is TFT CS.

---

## Board B — `gc9a01` (bench + round LCD)

GC9A01 1.28\" round colourful panel. **8 MB**, Quad PSRAM, `partitions_8mb.csv`.

### Display GC9A01

| Wire | Pad | Role |
|------|-----|------|
| Blue | **GND** | GND |
| Yellow | **GPIO12** | SCK |
| Orange | **GPIO11** | MOSI |
| Black | **GPIO10** | CS |
| Red | **GPIO9** | RST |
| Brown | **GPIO8** | DC |
| White + Green | **3V3** | VCC (BLK always on) |

Software: GC9A01, SPI mode 0, invert + BGR.

### Speaker (PWM)

| Wire | Pad |
|------|-----|
| One lead | **GPIO13** via **100–220 Ω** |
| Other | **GND** |

Speak: profile WAV via LEDC PWM (`PwmSpeaker`). Quiet without amp.

## Profiles (assets/)

| Profile | Faces | Speak |
|---------|-------|-------|
| `barmen` (default) | `barmen-{idle,listen,thinking,speaking}.png` | `barmen-speak.wav` |
| `cat` | `cat-{idle,listen,thinking,speaking}.png` | `cat-speak.wav` |
