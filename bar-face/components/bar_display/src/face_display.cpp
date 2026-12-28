#include "bar_display/face_display.hpp"

#include "asset_table.h"
#include "decoders/png_decoder.hpp"

#include "cogitor/display/font.hpp"
#include "esp_log.h"

#include <cstring>
#include <cstdio>
#include <span>

namespace bar::display {
namespace {

constexpr char TAG[] = "face";

/// Letterbox colour behind a scaled face.
constexpr uint16_t backdrop() noexcept { return 0xFFFF; }

inline uint16_t to565(uint8_t r, uint8_t g, uint8_t b) noexcept
{
    return static_cast<uint16_t>(((r & 0xF8u) << 8) | ((g & 0xFCu) << 3) | (b >> 3));
}

/// The PNG faces carry soft alpha; compositing over the panel's dark bezel keeps
/// the anti-aliased edge from turning into a halo on white.
constexpr int kBgR = 11;
constexpr int kBgG = 14;
constexpr int kBgB = 17;

} // namespace

FaceDisplay& faceDisplay() noexcept
{
    static FaceDisplay instance;
    return instance;
}

bool FaceDisplay::begin() noexcept
{
    LockGuard guard(lock_);
    if (lcd_.lcd().begun()) {
        return true;
    }
    if (lcd_.begin() != cogitor::Status::Ok) {
        ESP_LOGE(TAG, "panel init failed");
        return false;
    }
    width_ = lcd_.lcd().width();
    height_ = lcd_.lcd().height();
    if (width_ <= 0 || height_ <= 0) {
        ESP_LOGE(TAG, "bad panel geometry %dx%d", width_, height_);
        return false;
    }
    const size_t pixels = static_cast<size_t>(width_) * static_cast<size_t>(height_);
    softStore_ = Bytes::calloc(pixels * sizeof(uint16_t));
    softFb_ = reinterpret_cast<uint16_t*>(softStore_.data);
    lineStore_ = Bytes::alloc(static_cast<size_t>(width_) * sizeof(uint16_t));
    lineBuf_ = reinterpret_cast<uint16_t*>(lineStore_.data);
    if (softFb_ == nullptr || lineBuf_ == nullptr) {
        ESP_LOGE(TAG, "face buffers OOM");
        return false;
    }
    const auto& p = lcd_.pins();
    ESP_LOGI(TAG, "panel %dx%d ctrl=%d inv=%d bgr=%d sck=%d mosi=%d dc=%d cs=%d "
                  "rst=%d blk=%d %dMHz mode=%d, soft FB %u B",
             width_, height_, static_cast<int>(COGITOR_DISPLAY_CONTROLLER),
             static_cast<int>(COGITOR_DISPLAY_INVERT), static_cast<int>(COGITOR_DISPLAY_BGR),
             p.sck, p.mosi, p.dc, p.cs, p.rst, p.blk, COGITOR_DISPLAY_SPI_MHZ,
             COGITOR_DISPLAY_SPI_MODE, static_cast<unsigned>(pixels * sizeof(uint16_t)));
    return true;
}

void FaceDisplay::stamp(int x, int y, int w, int h, const uint16_t* native,
                        int stride) noexcept
{
    if (softFb_ == nullptr || native == nullptr || w <= 0 || h <= 0) {
        return;
    }
    int x1 = x;
    int y1 = y;
    int x2 = x + w;
    int y2 = y + h;
    if (x1 < 0) {
        x1 = 0;
    }
    if (y1 < 0) {
        y1 = 0;
    }
    if (x2 > width_) {
        x2 = width_;
    }
    if (y2 > height_) {
        y2 = height_;
    }
    if (x1 >= x2 || y1 >= y2) {
        return;
    }
    if (stride < w) {
        stride = w;
    }
    for (int row = y1; row < y2; ++row) {
        const uint16_t* src = native + static_cast<size_t>(row - y) * stride + (x1 - x);
        uint16_t* dst = softFb_ + static_cast<size_t>(row) * width_ + x1;
        std::memcpy(dst, src, static_cast<size_t>(x2 - x1) * sizeof(uint16_t));
    }
}

bool FaceDisplay::presentRect(int x, int y, int w, int h) noexcept
{
    if (!lcd_.lcd().begun() || softFb_ == nullptr) {
        return false;
    }
    int x1 = x;
    int y1 = y;
    int x2 = x + w;
    int y2 = y + h;
    if (x1 < 0) {
        x1 = 0;
    }
    if (y1 < 0) {
        y1 = 0;
    }
    if (x2 > width_) {
        x2 = width_;
    }
    if (y2 > height_) {
        y2 = height_;
    }
    if (x1 >= x2 || y1 >= y2) {
        return true;
    }
    for (int row = y1; row < y2; ++row) {
        const uint16_t* src = softFb_ + static_cast<size_t>(row) * width_ + x1;
        std::memcpy(lineBuf_, src, static_cast<size_t>(x2 - x1) * sizeof(uint16_t));
        const std::span<const uint16_t> pixels(lineBuf_, static_cast<size_t>(x2 - x1));
        if (lcd_.lcd().draw_bitmap(x1, row, x2 - x1, 1, pixels) != cogitor::Status::Ok) {
            return false;
        }
    }
    return true;
}

bool FaceDisplay::present() noexcept
{
    if (!lcd_.lcd().begun() || softFb_ == nullptr) {
        return false;
    }
    const size_t pixels = static_cast<size_t>(width_) * static_cast<size_t>(height_);
    const cogitor::Status st = lcd_.lcd().draw_bitmap(
        0, 0, width_, height_, std::span<const uint16_t>(softFb_, pixels));
    if (st != cogitor::Status::Ok) {
        ESP_LOGE(TAG, "panel blit failed: %d", static_cast<int>(st));
        return false;
    }
    return true;
}

bool FaceDisplay::fillColour(uint16_t rgb565) noexcept
{
    LockGuard guard(lock_);
    if (softFb_ == nullptr) {
        return false;
    }
    const size_t n = static_cast<size_t>(width_) * static_cast<size_t>(height_);
    for (size_t i = 0; i < n; ++i) {
        softFb_[i] = rgb565;
    }
    // The flat colour is what the panel shows now, so the cached face name must go:
    // keeping it would let the next showAsset short-circuit over a blank screen.
    currentAsset_[0] = '\0';
    return present();
}

bool FaceDisplay::fillDirect(uint16_t rgb565) noexcept
{
    LockGuard guard(lock_);
    if (!lcd_.lcd().begun()) {
        return false;
    }
    currentAsset_[0] = '\0';
    return lcd_.lcd().fill(rgb565) == cogitor::Status::Ok;
}

bool FaceDisplay::setBacklight(bool on) noexcept
{
    LockGuard guard(lock_);
    return lcd_.lcd().set_backlight(on) == cogitor::Status::Ok;
}

bool FaceDisplay::drawRgb565(int x, int y, int w, int h,
                             const uint16_t* native) noexcept
{
    if (native == nullptr || w <= 0 || h <= 0) {
        return false;
    }
    LockGuard guard(lock_);
    stamp(x, y, w, h, native, w);
    return presentRect(x, y, w, h);
}

bool FaceDisplay::readRgb565(int x, int y, int w, int h, uint16_t* out) const noexcept
{
    if (out == nullptr || softFb_ == nullptr || w <= 0 || h <= 0) {
        return false;
    }
    LockGuard guard(lock_);
    int x1 = x;
    int y1 = y;
    int x2 = x + w;
    int y2 = y + h;
    if (x1 < 0 || y1 < 0 || x2 > width_ || y2 > height_ || x1 >= x2 || y1 >= y2) {
        return false;
    }
    for (int row = y1; row < y2; ++row) {
        const uint16_t* src = softFb_ + static_cast<size_t>(row) * width_ + x1;
        std::memcpy(out + static_cast<size_t>(row - y) * w, src,
                    static_cast<size_t>(x2 - x1) * sizeof(uint16_t));
    }
    return true;
}

void FaceDisplay::drawText(int x, int y, const char* text, uint16_t colour) noexcept
{
    if (text == nullptr) {
        return;
    }
    namespace fnt = cogitor::display;
    LockGuard guard(lock_);
    constexpr int kW = fnt::kFontWidth;
    constexpr int kH = fnt::kFontHeight;
    uint16_t glyph[kW * kH];
    int pen = x;
    int line_top = y;
    for (const char* p = text; *p != '\0'; ++p) {
        if (*p == '\n') {
            presentRect(x, line_top, pen - x, kH);
            pen = x;
            line_top += kH;
            continue;
        }
        const uint8_t* rows = fnt::glyph8x8(static_cast<unsigned char>(*p));
        for (int row = 0; row < kH; ++row) {
            for (int col = 0; col < kW; ++col) {
                glyph[row * kW + col] = ((rows[row] >> (7 - col)) & 1u) ? colour : 0x0000;
            }
        }
        stamp(pen, line_top, kW, kH, glyph, kW);
        pen += kW;
    }
    presentRect(x, line_top, pen - x, kH);
}

bool FaceDisplay::showAsset(const char* name) noexcept
{
    if (name == nullptr || name[0] == '\0') {
        return false;
    }
    LockGuard guard(lock_);
    if (currentAsset_[0] != '\0' && std::strcmp(currentAsset_, name) == 0) {
        return true;
    }
    if (!lcd_.lcd().begun() || softFb_ == nullptr) {
        return false;
    }

    char file[64];
    std::snprintf(file, sizeof(file), "%s.png", name);
    const ImageAsset* img = findImage(file);
    if (img == nullptr) {
        ESP_LOGW(TAG, "asset missing: %s", file);
        return false;
    }

    Bytes rgba;
    uint32_t pw = 0;
    uint32_t ph = 0;
    const int err = png_decode_rgba(std::span<const uint8_t>(img->data, img->size), rgba,
                                    &pw, &ph);
    if (err != 0 || rgba.data == nullptr || pw == 0 || ph == 0) {
        ESP_LOGE(TAG, "PNG decode failed: %d", err);
        return false;
    }

    // Aspect-fit, centred, then bilinear-resampled one row at a time.
    int dw = static_cast<int>(static_cast<int64_t>(pw) * height_ / static_cast<int64_t>(ph));
    int dh = height_;
    if (dw > width_) {
        dw = width_;
        dh = static_cast<int>(static_cast<int64_t>(ph) * width_ / static_cast<int64_t>(pw));
    }
    if (dw < 1) {
        dw = 1;
    }
    if (dh < 1) {
        dh = 1;
    }
    const int ox = (width_ - dw) / 2;
    const int oy = (height_ - dh) / 2;

    const uint16_t bg = backdrop();
    const size_t total = static_cast<size_t>(width_) * static_cast<size_t>(height_);
    for (size_t i = 0; i < total; ++i) {
        softFb_[i] = bg;
    }

    for (int dy = 0; dy < dh; ++dy) {
        const int ly = oy + dy;
        if (ly < 0 || ly >= height_) {
            continue;
        }
        const uint32_t sy_num = static_cast<uint32_t>(dy) * ph;
        const uint32_t sy0_raw = sy_num / static_cast<uint32_t>(dh);
        const uint32_t fy = ((sy_num % static_cast<uint32_t>(dh)) << 16) /
                            static_cast<uint32_t>(dh);
        const uint32_t ify = 65536u - fy;
        const uint32_t sy0 = sy0_raw < ph ? sy0_raw : ph - 1u;
        const uint32_t sy1 = (sy0 + 1u) < ph ? sy0 + 1u : ph - 1u;
        const uint8_t* row0 = rgba.data + static_cast<size_t>(sy0) * pw * 4u;
        const uint8_t* row1 = rgba.data + static_cast<size_t>(sy1) * pw * 4u;

        for (int dx = 0; dx < dw; ++dx) {
            const uint32_t sx_num = static_cast<uint32_t>(dx) * pw;
            const uint32_t sx0_raw = sx_num / static_cast<uint32_t>(dw);
            const uint32_t fx = ((sx_num % static_cast<uint32_t>(dw)) << 16) /
                                static_cast<uint32_t>(dw);
            const uint32_t ifx = 65536u - fx;
            const uint32_t sx0 = sx0_raw < pw ? sx0_raw : pw - 1u;
            const uint32_t sx1 = (sx0 + 1u) < pw ? sx0 + 1u : pw - 1u;
            const uint8_t* p00 = row0 + sx0 * 4u;
            const uint8_t* p10 = row0 + sx1 * 4u;
            const uint8_t* p01 = row1 + sx0 * 4u;
            const uint8_t* p11 = row1 + sx1 * 4u;

            int chan[4];
            for (int c = 0; c < 4; ++c) {
                const int v0 = (p00[c] * static_cast<int>(ifx) +
                                p10[c] * static_cast<int>(fx)) >> 16;
                const int v1 = (p01[c] * static_cast<int>(ifx) +
                                p11[c] * static_cast<int>(fx)) >> 16;
                chan[c] = (v0 * static_cast<int>(ify) + v1 * static_cast<int>(fy)) >> 16;
            }
            int r = chan[0];
            int g = chan[1];
            int b = chan[2];
            const int a = chan[3];
            if (a < 255) {
                r = (r * a + kBgR * (255 - a)) / 255;
                g = (g * a + kBgG * (255 - a)) / 255;
                b = (b * a + kBgB * (255 - a)) / 255;
            }
            lineBuf_[dx] = to565(static_cast<uint8_t>(r), static_cast<uint8_t>(g),
                                 static_cast<uint8_t>(b));
        }

        int lx = ox;
        int x2 = ox + dw;
        if (lx < 0) {
            lx = 0;
        }
        if (x2 > width_) {
            x2 = width_;
        }
        if (lx < x2) {
            stamp(lx, ly, x2 - lx, 1, lineBuf_ + (lx - ox), dw);
        }
    }

    const bool blitted = present();
    if (blitted) {
        std::snprintf(currentAsset_, sizeof(currentAsset_), "%s", name);
    }
    ESP_LOGI(TAG, "face %s (%ux%u -> %dx%d) blit=%d", name, pw, ph, dw, dh,
             static_cast<int>(blitted));
    return blitted;
}

bool FaceDisplay::repaint() noexcept
{
    char name[sizeof(currentAsset_)];
    {
        LockGuard guard(lock_);
        if (currentAsset_[0] == '\0') {
            return false;
        }
        std::snprintf(name, sizeof(name), "%s", currentAsset_);
        currentAsset_[0] = '\0'; // the showAsset short-circuit would skip the redraw
    }
    return showAsset(name);
}

} // namespace bar::display
