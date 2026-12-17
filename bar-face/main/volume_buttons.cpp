#include "volume_buttons.hpp"

#include "audio_bus/audio_bus_service.hpp"
#include "display/display_service.hpp"
#include "embed/registry.hpp"

#include "driver/gpio.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#include <atomic>
#include <cstdio>
#include <cstring>

std::atomic<TickType_t> g_overlayUntil{0};
std::atomic<bool>       g_needRestore{false};

namespace {

constexpr char TAG[] = "VolBtn";

// LC-S3-WIFI-1.54TFT / embed-ai-assistant: active-low to GND, internal pull-up.
constexpr gpio_num_t kVolUpGpio   = GPIO_NUM_40;
constexpr gpio_num_t kVolDownGpio = GPIO_NUM_39;
constexpr int        kVolStep     = 8;
constexpr int        kDebounceMs  = 40;
constexpr int        kPollMs      = 20;
constexpr int        kRepeatMs    = 280;
constexpr int        kOverlayMs   = 1800;

bool pressed(gpio_num_t pin) {
    return gpio_get_level(pin) == 0;
}

constexpr uint16_t rgb(uint8_t r, uint8_t g, uint8_t b) {
    return static_cast<uint16_t>(((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3));
}

// 5×7 digits, bit0 = LEFT column (LTR — same axis as PNG blit).
constexpr uint8_t kDigit5x7[10][7] = {
    {0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E}, // 0
    {0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E}, // 1
    {0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F}, // 2
    {0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E}, // 3
    {0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02}, // 4
    {0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E}, // 5
    {0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E}, // 6
    {0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08}, // 7
    {0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E}, // 8
    {0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C}, // 9
};

// Magenta chroma — skipped on blit so face shows through.
constexpr uint16_t kClear = 0xF81F;

// Bayer 4×4 thresholds 0..15 — coverage ≈ level/16 (level 5 ≈ weak glass).
constexpr uint8_t kBayer4[4][4] = {
    { 0,  8,  2, 10},
    {12,  4, 14,  6},
    { 3, 11,  1,  9},
    {15,  7, 13,  5},
};

void putPx(uint16_t* buf, int stride, int x, int y, int w, int h, uint16_t c) {
    if (x < 0 || y < 0 || x >= w || y >= h) {
        return;
    }
    buf[y * stride + x] = c;
}

bool roundInside(int x, int y, int rw, int rh, int rad) {
    if (rad < 1) {
        return true;
    }
    const int r2 = rad * rad;
    if (x < rad && y < rad) {
        const int dx = rad - 1 - x;
        const int dy = rad - 1 - y;
        return dx * dx + dy * dy <= r2;
    }
    if (x >= rw - rad && y < rad) {
        const int dx = x - (rw - rad);
        const int dy = rad - 1 - y;
        return dx * dx + dy * dy <= r2;
    }
    if (x < rad && y >= rh - rad) {
        const int dx = rad - 1 - x;
        const int dy = y - (rh - rad);
        return dx * dx + dy * dy <= r2;
    }
    if (x >= rw - rad && y >= rh - rad) {
        const int dx = x - (rw - rad);
        const int dy = y - (rh - rad);
        return dx * dx + dy * dy <= r2;
    }
    return true;
}

void fillRect(uint16_t* buf, int stride, int w, int h,
              int x0, int y0, int rw, int rh, uint16_t c) {
    for (int y = y0; y < y0 + rh; ++y) {
        for (int x = x0; x < x0 + rw; ++x) {
            putPx(buf, stride, x, y, w, h, c);
        }
    }
}

void fillRoundRect(uint16_t* buf, int stride, int w, int h,
                   int x0, int y0, int rw, int rh, int rad, uint16_t c) {
    for (int y = 0; y < rh; ++y) {
        for (int x = 0; x < rw; ++x) {
            if (roundInside(x, y, rw, rh, rad)) {
                putPx(buf, stride, x0 + x, y0 + y, w, h, c);
            }
        }
    }
}

/// Weak frosted glass: dither dark pixels (~level/16), rest stay clear.
void fillRoundRectGlass(uint16_t* buf, int stride, int w, int h,
                        int x0, int y0, int rw, int rh, int rad,
                        uint16_t c, int level) {
    if (level < 0) {
        level = 0;
    }
    if (level > 16) {
        level = 16;
    }
    for (int y = 0; y < rh; ++y) {
        for (int x = 0; x < rw; ++x) {
            if (!roundInside(x, y, rw, rh, rad)) {
                continue;
            }
            if (kBayer4[y & 3][x & 3] < level) {
                putPx(buf, stride, x0 + x, y0 + y, w, h, c);
            }
        }
    }
}

/// Blit only opaque runs — clear chroma leaves face pixels untouched.
void blitChroma(embed::display::DisplayService* disp, int dstX, int dstY,
                int w, int h, const uint16_t* buf) {
    if (!disp || !buf) {
        return;
    }
    for (int y = 0; y < h; ++y) {
        const uint16_t* row = buf + y * w;
        int x = 0;
        while (x < w) {
            while (x < w && row[x] == kClear) {
                ++x;
            }
            if (x >= w) {
                break;
            }
            const int x0 = x;
            while (x < w && row[x] != kClear) {
                ++x;
            }
            disp->drawRgb565(dstX + x0, dstY + y, x - x0, 1, row + x0);
        }
    }
}

void blitDigit(uint16_t* buf, int stride, int w, int h,
               int x0, int y0, int dig, int scale, uint16_t fg) {
    if (dig < 0 || dig > 9) {
        return;
    }
    for (int row = 0; row < 7; ++row) {
        const uint8_t bits = kDigit5x7[dig][row];
        for (int col = 0; col < 5; ++col) {
            // bit4 = left … bit0 = right
            if ((bits >> (4 - col)) & 1) {
                fillRect(buf, stride, w, h,
                         x0 + col * scale, y0 + row * scale, scale, scale, fg);
            }
        }
    }
}

void blitPercent(uint16_t* buf, int stride, int w, int h,
                 int x0, int y0, int scale, uint16_t fg) {
    // compact "%" : two squares + diagonal
    fillRect(buf, stride, w, h, x0, y0, scale, scale, fg);
    fillRect(buf, stride, w, h, x0 + 3 * scale, y0 + 4 * scale, scale, scale, fg);
    for (int i = 0; i < 5 * scale; ++i) {
        const int t = i / scale;
        putPx(buf, stride, x0 + (4 - t) * scale + (i % scale),
              y0 + t * scale + (i % scale), w, h, fg);
    }
}

void blitSpeaker(uint16_t* buf, int stride, int w, int h,
                 int x0, int y0, uint16_t fg, uint16_t dim) {
    // Capsule body
    fillRoundRect(buf, stride, w, h, x0, y0 + 10, 8, 12, 2, fg);
    // Cone (triangle-ish wedges)
    for (int y = 0; y < 28; ++y) {
        const int inset = (y < 14) ? (14 - y) : (y - 13);
        const int xStart = x0 + 6;
        const int xEnd = x0 + 16 - inset / 2;
        for (int x = xStart; x < xEnd; ++x) {
            putPx(buf, stride, x, y0 + y, w, h, fg);
        }
    }
    // Arc ticks (no float)
    static const int8_t kArc[3][8][2] = {
        {{18, 6}, {20, 8}, {21, 11}, {21, 14}, {21, 17}, {20, 20}, {18, 22}, {0, 0}},
        {{22, 4}, {24, 7}, {25, 11}, {25, 14}, {25, 18}, {24, 21}, {22, 24}, {0, 0}},
        {{26, 2}, {28, 6}, {29, 11}, {29, 14}, {29, 19}, {28, 23}, {26, 26}, {0, 0}},
    };
    for (int a = 0; a < 3; ++a) {
        for (int i = 0; i < 7; ++i) {
            putPx(buf, stride, x0 + kArc[a][i][0], y0 + kArc[a][i][1], w, h, dim);
            putPx(buf, stride, x0 + kArc[a][i][0] + 1, y0 + kArc[a][i][1], w, h, dim);
        }
    }
}

void paintVolumeStrip(embed::display::DisplayService* disp, int pct) {
    if (!disp) {
        return;
    }
    if (pct < 0) {
        pct = 0;
    }
    if (pct > 100) {
        pct = 100;
    }

    constexpr int kW = 240;
    constexpr int kH = 72;
    constexpr int kY = 240 - kH;

    const uint16_t glass  = rgb(18, 22, 28);   // sparse frosted fill
    const uint16_t digBg  = rgb(10, 12, 16);   // denser under digits
    const uint16_t track  = rgb(48, 54, 61);
    const uint16_t accent = rgb(88, 166, 255); // soft blue
    const uint16_t text   = rgb(230, 237, 243);
    const uint16_t muted  = rgb(110, 118, 129);

    // Heap buffer — too big for task stack.
    auto* buf = static_cast<uint16_t*>(
        heap_caps_malloc(kW * kH * sizeof(uint16_t), MALLOC_CAP_8BIT));
    if (!buf) {
        ESP_LOGE(TAG, "volume hud OOM");
        return;
    }

    // Clear = skip on blit → face shows through.
    for (int i = 0; i < kW * kH; ++i) {
        buf[i] = kClear;
    }

    // Weak glass card (~5/16 coverage) — face shows through.
    fillRoundRectGlass(buf, kW, kW, kH, 10, 8, 220, 56, 10, glass, 5);
    // Slightly denser pad under digits for readability.
    fillRoundRectGlass(buf, kW, kW, kH, 88, 14, 100, 34, 6, digBg, 9);
    // Top hairline accent
    fillRect(buf, kW, kW, kH, 18, 8, 204, 2, accent);

    blitSpeaker(buf, kW, kW, kH, 24, 18, text, muted);

    // Big percent digits (scale 4 → 20×28)
    char num[4];
    std::snprintf(num, sizeof(num), "%d", pct);
    const int nlen = static_cast<int>(std::strlen(num));
    constexpr int scale = 4;
    constexpr int digW = 5 * scale + 4;
    const int blockW = nlen * digW + 3 * scale;
    int dx = (kW - blockW) / 2 + 20;
    const int dy = 16;
    for (int i = 0; i < nlen; ++i) {
        blitDigit(buf, kW, kW, kH, dx, dy, num[i] - '0', scale, text);
        dx += digW;
    }
    blitPercent(buf, kW, kW, kH, dx, dy + 8, 2, muted);

    // Progress pill
    constexpr int barX = 24;
    constexpr int barY = 52;
    constexpr int barW = 192;
    constexpr int barH = 8;
    fillRoundRect(buf, kW, kW, kH, barX, barY, barW, barH, 4, track);
    const int fillW = (barW * pct) / 100;
    if (fillW > 0) {
        fillRoundRect(buf, kW, kW, kH, barX, barY,
                      fillW < 8 ? 8 : fillW, barH, 4, accent);
    }

    blitChroma(disp, 0, kY, kW, kH, buf);
    heap_caps_free(buf);
}

void applyStep(int delta) {
    auto* bus = embed::ServiceRegistry::instance()
                    .getService<embed::audio::AudioBusService>();
    if (!bus) {
        ESP_LOGW(TAG, "AudioBus missing");
        return;
    }
    if (!bus->adjustDacVolume(delta)) {
        ESP_LOGW(TAG, "adjust failed");
        return;
    }
    ESP_LOGI(TAG, "%s volume=%u", delta > 0 ? "VOL+" : "VOL-",
             static_cast<unsigned>(bus->dacVolume()));
    showVolumeUi(bus->dacVolume());
}

void handleEdge(gpio_num_t pin, bool& wasDown, TickType_t& nextRepeat, int delta) {
    const bool down = pressed(pin);
    const TickType_t now = xTaskGetTickCount();
    if (down && !wasDown) {
        vTaskDelay(pdMS_TO_TICKS(kDebounceMs));
        if (!pressed(pin)) {
            return;
        }
        applyStep(delta);
        nextRepeat = now + pdMS_TO_TICKS(kRepeatMs);
        wasDown = true;
        return;
    }
    if (down && wasDown && now >= nextRepeat) {
        applyStep(delta);
        nextRepeat = now + pdMS_TO_TICKS(kRepeatMs);
        return;
    }
    if (!down) {
        wasDown = false;
    }
}

void volumeButtonTask(void*) {
    bool upDown = false;
    bool dnDown = false;
    TickType_t upNext = 0;
    TickType_t dnNext = 0;

    ESP_LOGI(TAG, "poll VOL+ = GPIO%d, VOL- = GPIO%d",
             static_cast<int>(kVolUpGpio), static_cast<int>(kVolDownGpio));

    for (;;) {
        handleEdge(kVolUpGpio, upDown, upNext, kVolStep);
        handleEdge(kVolDownGpio, dnDown, dnNext, -kVolStep);

        const TickType_t now = xTaskGetTickCount();
        const TickType_t until = g_overlayUntil.load();
        if (until != 0 && now >= until) {
            g_overlayUntil.store(0);
            g_needRestore.store(true);
        }

        vTaskDelay(pdMS_TO_TICKS(kPollMs));
    }
}

void showVolumeUiImpl(uint8_t dacVolume) {
    auto* disp = embed::ServiceRegistry::instance()
                     .getService<embed::display::DisplayService>();
    const int pct = (static_cast<int>(dacVolume) * 100 + 127) / 255;
    paintVolumeStrip(disp, pct);
    g_overlayUntil.store(xTaskGetTickCount() + pdMS_TO_TICKS(kOverlayMs));
    g_needRestore.store(false);
}

void startVolumeButtonsImpl() {
    gpio_config_t cfg{};
    cfg.pin_bit_mask = (1ULL << kVolUpGpio) | (1ULL << kVolDownGpio);
    cfg.mode         = GPIO_MODE_INPUT;
    cfg.pull_up_en   = GPIO_PULLUP_ENABLE;
    cfg.pull_down_en = GPIO_PULLDOWN_DISABLE;
    cfg.intr_type    = GPIO_INTR_DISABLE;
    ESP_ERROR_CHECK(gpio_config(&cfg));

    xTaskCreate(volumeButtonTask, "vol_btn", 4096, nullptr, 5, nullptr);
}

} // namespace

void showVolumeUi(uint8_t dacVolume) {
    showVolumeUiImpl(dacVolume);
}

bool volumeUiBlocking() {
    const TickType_t until = g_overlayUntil.load();
    return until != 0 && xTaskGetTickCount() < until;
}

bool volumeUiTakeRestore() {
    return g_needRestore.exchange(false);
}

void startVolumeButtons() {
    startVolumeButtonsImpl();
}
