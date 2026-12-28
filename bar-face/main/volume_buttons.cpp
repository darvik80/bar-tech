#include "volume_buttons.hpp"

#include <atomic>
#include <cstdio>
#include <cstring>

#include "cogitor/core/function_ref.hpp"
#include "cogitor/hal/system.hpp"

#include "audio_bus/audio_bus_service.hpp"
#include "bar_support/mem.hpp"

#include "esp_heap_caps.h"
#include "esp_log.h"

namespace bar {
namespace {

constexpr char TAG[] = "vol.btn";

std::atomic<uint32_t> g_overlayUntil{0};
std::atomic<bool> g_needRestore{false};

/// Wrap-safe compare against the Loop's 32-bit monotonic clock.
bool overlayLive(uint32_t until) noexcept
{
    return until != 0 && static_cast<int32_t>(until - cogitor::hal::now_ms()) > 0;
}

uint16_t rgb(uint8_t r, uint8_t g, uint8_t b) noexcept
{
    return static_cast<uint16_t>(((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3));
}

// 5x7 digits, bit4 = LEFT column - same axis as the PNG blit.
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

void putPx(uint16_t* buf, int stride, int x, int y, int w, int h, uint16_t c) noexcept
{
    if (x < 0 || y < 0 || x >= w || y >= h) {
        return;
    }
    buf[y * stride + x] = c;
}

bool roundInside(int x, int y, int rw, int rh, int rad) noexcept
{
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

/// Blend `over` onto `under` with opacity a (0..255).
uint16_t blend565(uint16_t under, uint16_t over, int a) noexcept
{
    if (a <= 0) {
        return under;
    }
    if (a >= 255) {
        return over;
    }
    const int ur = (under >> 11) & 0x1F;
    const int ug = (under >> 5) & 0x3F;
    const int ub = under & 0x1F;
    const int or_ = (over >> 11) & 0x1F;
    const int og = (over >> 5) & 0x3F;
    const int ob = over & 0x1F;
    const int ia = 255 - a;
    const int r = (or_ * a + ur * ia) / 255;
    const int g = (og * a + ug * ia) / 255;
    const int b = (ob * a + ub * ia) / 255;
    return static_cast<uint16_t>((r << 11) | (g << 5) | b);
}

void fillRect(uint16_t* buf, int stride, int w, int h, int x0, int y0, int rw, int rh,
              uint16_t c) noexcept
{
    for (int y = y0; y < y0 + rh; ++y) {
        for (int x = x0; x < x0 + rw; ++x) {
            putPx(buf, stride, x, y, w, h, c);
        }
    }
}

void fillRoundRect(uint16_t* buf, int stride, int w, int h, int x0, int y0, int rw, int rh,
                   int rad, uint16_t c) noexcept
{
    for (int y = 0; y < rh; ++y) {
        for (int x = 0; x < rw; ++x) {
            if (roundInside(x, y, rw, rh, rad)) {
                putPx(buf, stride, x0 + x, y0 + y, w, h, c);
            }
        }
    }
}

/// Soft glass: alpha-blend a tint over the underlay already in buf.
void blendRoundRect(uint16_t* buf, int stride, int w, int h, int x0, int y0, int rw, int rh,
                    int rad, uint16_t tint, int alpha) noexcept
{
    for (int y = 0; y < rh; ++y) {
        for (int x = 0; x < rw; ++x) {
            if (!roundInside(x, y, rw, rh, rad)) {
                continue;
            }
            const int px = x0 + x;
            const int py = y0 + y;
            if (px < 0 || py < 0 || px >= w || py >= h) {
                continue;
            }
            uint16_t* p = &buf[py * stride + px];
            *p = blend565(*p, tint, alpha);
        }
    }
}

void blitDigit(uint16_t* buf, int stride, int w, int h, int x0, int y0, int dig, int scale,
               uint16_t fg) noexcept
{
    if (dig < 0 || dig > 9) {
        return;
    }
    for (int row = 0; row < 7; ++row) {
        const uint8_t bits = kDigit5x7[dig][row];
        for (int col = 0; col < 5; ++col) {
            if ((bits >> (4 - col)) & 1) {
                fillRect(buf, stride, w, h, x0 + col * scale, y0 + row * scale, scale, scale, fg);
            }
        }
    }
}

void blitPercent(uint16_t* buf, int stride, int w, int h, int x0, int y0, int scale,
                 uint16_t fg) noexcept
{
    // compact "%" : two dots + a diagonal
    fillRect(buf, stride, w, h, x0, y0, scale, scale, fg);
    fillRect(buf, stride, w, h, x0 + 3 * scale, y0 + 4 * scale, scale, scale, fg);
    for (int i = 0; i < 5 * scale; ++i) {
        const int t = i / scale;
        putPx(buf, stride, x0 + (4 - t) * scale + (i % scale), y0 + t * scale + (i % scale), w, h,
              fg);
    }
}

void blitSpeaker(uint16_t* buf, int stride, int w, int h, int x0, int y0, uint16_t fg,
                 uint16_t dim) noexcept
{
    fillRoundRect(buf, stride, w, h, x0, y0 + 10, 8, 12, 2, fg);
    for (int y = 0; y < 28; ++y) {
        const int inset = (y < 14) ? (14 - y) : (y - 13);
        const int xEnd = x0 + 16 - inset / 2;
        for (int x = x0 + 6; x < xEnd; ++x) {
            putPx(buf, stride, x, y0 + y, w, h, fg);
        }
    }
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

void paintVolumeStrip(display::FaceDisplay& disp, int pct) noexcept
{
    if (pct < 0) {
        pct = 0;
    }
    if (pct > 100) {
        pct = 100;
    }
    const int kW = disp.width();
    constexpr int kH = 72;
    const int kY = disp.height() - kH;
    if (kW <= 0 || kY < 0) {
        return;
    }

    const uint16_t glass = rgb(16, 20, 28);
    const uint16_t digBg = rgb(8, 10, 14);
    const uint16_t track = rgb(48, 54, 61);
    const uint16_t accent = rgb(88, 166, 255);
    const uint16_t text = rgb(230, 237, 243);
    const uint16_t muted = rgb(110, 118, 129);

    auto* buf = static_cast<uint16_t*>(
        mallocPreferPsram(static_cast<std::size_t>(kW) * kH * sizeof(uint16_t)));
    if (buf == nullptr) {
        ESP_LOGE(TAG, "volume hud OOM");
        return;
    }

    // Underlay = the face already on the soft framebuffer, so the glass is real.
    if (!disp.readRgb565(0, kY, kW, kH, buf)) {
        for (int i = 0; i < kW * kH; ++i) {
            buf[i] = rgb(12, 14, 20);
        }
        ESP_LOGW(TAG, "no soft FB - opaque volume strip");
    }

    const int pad = kW / 24;
    blendRoundRect(buf, kW, kW, kH, pad, 8, kW - 2 * pad, 56, 10, glass, 90);
    blendRoundRect(buf, kW, kW, kH, 88, 14, 100, 34, 6, digBg, 140);
    fillRect(buf, kW, kW, kH, 18, 8, kW - 2 * 18, 2, accent);

    blitSpeaker(buf, kW, kW, kH, 24, 18, text, muted);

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

    const int barX = 24;
    const int barY = 52;
    const int barW = kW - 2 * barX;
    constexpr int barH = 8;
    fillRoundRect(buf, kW, kW, kH, barX, barY, barW, barH, 4, track);
    const int fillW = (barW * pct) / 100;
    if (fillW > 0) {
        fillRoundRect(buf, kW, kW, kH, barX, barY, fillW < 8 ? 8 : fillW, barH, 4, accent);
    }

    disp.drawRgb565(0, kY, kW, kH, buf);
    bar::free(buf);
}

} // namespace

void showVolumeUi(uint8_t dacVolume) noexcept
{
    paintVolumeStrip(display::faceDisplay(), (static_cast<int>(dacVolume) * 100 + 127) / 255);
    uint32_t until = cogitor::hal::now_ms() + kOverlayMs;
    if (until == 0) {
        until = 1; // 0 is the "no overlay" sentinel
    }
    g_overlayUntil.store(until);
    g_needRestore.store(false);
}

bool volumeUiBlocking() noexcept
{
    return overlayLive(g_overlayUntil.load());
}

bool volumeUiTakeRestore() noexcept
{
    return g_needRestore.exchange(false);
}

VolumeKeys::VolumeKeys(cogitor::Loop& loop, audio::AudioBusService& bus,
                       display::FaceDisplay& face) noexcept
    : loop_(loop), bus_(bus), face_(face)
{}

bool VolumeKeys::init() noexcept
{
    const bool up = up_.pin.begin(false, false, cogitor::hal::esp32::Pull::Up) ==
                    cogitor::Status::Ok;
    const bool down = down_.pin.begin(false, false, cogitor::hal::esp32::Pull::Up) ==
                      cogitor::Status::Ok;
    if (!up || !down) {
        // The RPCs still work, so a dead key input must not take the device down.
        ESP_LOGE(TAG, "volume GPIO configure failed up=%d down=%d", static_cast<int>(up),
                 static_cast<int>(down));
        return true;
    }
    configured_ = true;
    return true;
}

bool VolumeKeys::start() noexcept
{
    if (!configured_) {
        return true;
    }
    timer_id_ = loop_.add_timer(kScanMs, true, cogitor::bind<&VolumeKeys::scanAll>(this));
    if (timer_id_ == 0) {
        ESP_LOGE(TAG, "no Loop timer slot for the key scan");
        return true;
    }
    ESP_LOGI(TAG, "VOL+ gpio=%d VOL- gpio=%d", kVolUpGpio, kVolDownGpio);
    return true;
}

void VolumeKeys::stop() noexcept
{
    if (timer_id_ != 0) {
        loop_.cancel_timer(timer_id_);
        timer_id_ = 0;
    }
}

void VolumeKeys::scanAll() noexcept
{
    expireOverlay();
    scan(up_);
    scan(down_);
}

void VolumeKeys::expireOverlay() noexcept
{
    const uint32_t until = g_overlayUntil.load();
    if (until != 0 && !overlayLive(until)) {
        g_overlayUntil.store(0);
        g_needRestore.store(true);
        if (face_.ready()) {
            // Nothing else owns the strip, so hand the face back immediately.
            face_.repaint();
        }
    }
}

void VolumeKeys::scan(Key& key) noexcept
{
    const bool raw = !key.pin.read(); // active-low
    if (raw != key.stable) {
        if (++key.same < kDebounceSamples) {
            return;
        }
        key.same = 0;
        key.stable = raw;
        if (!raw) {
            key.nextMs = 0;
            return;
        }
        key.nextMs = cogitor::hal::now_ms() + kRepeatAfterMs;
        step(key);
        return;
    }
    key.same = 0;
    if (!key.stable || key.nextMs == 0) {
        return;
    }
    const uint32_t now = cogitor::hal::now_ms();
    if (static_cast<int32_t>(now - key.nextMs) >= 0) {
        key.nextMs = now + kRepeatEveryMs;
        step(key);
    }
}

void VolumeKeys::step(const Key& key) noexcept
{
    if (!bus_.adjustDacVolume(key.delta)) {
        ESP_LOGW(TAG, "adjust failed");
        return;
    }
    ESP_LOGI(TAG, "%s volume=%u", key.delta > 0 ? "VOL+" : "VOL-",
             static_cast<unsigned>(bus_.dacVolume()));
    showVolumeUi(bus_.dacVolume());
}

} // namespace bar
