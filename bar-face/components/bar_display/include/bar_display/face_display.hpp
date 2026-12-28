#pragma once

/// Face renderer for bar-face: embedded PNG assets onto an SPI RGB565 panel.
///
/// cogitor-iot-sdk ships panel driving only (`cogitor::display::Lcd` /
/// `display::esp32::Esp32Lcd`), so the asset table, PNG decode and the software
/// framebuffer that the volume HUD reads back live here.
///
/// Every public call is safe from any task: one mutex guards the panel and the
/// soft framebuffer. Draws go to the framebuffer first, then one blit, so the
/// panel and the mirror never diverge.

#include <cstddef>
#include <cstdint>

#include "bar_support/mem.hpp"
#include "bar_support/rtos.hpp"
#include "cogitor/display/esp32_lcd.hpp"

namespace bar::display {

class FaceDisplay final {
public:
    FaceDisplay() = default;
    FaceDisplay(const FaceDisplay&) = delete;
    FaceDisplay& operator=(const FaceDisplay&) = delete;

    /// Initialises the panel and allocates the software framebuffer.
    bool begin() noexcept;

    /// Blit the embedded "<name>.png", aspect-fit and centred on the panel.
    /// Returns false when the asset is missing, the decode failed or the panel
    /// rejected the blit, leaving the previous image up. Repeating the current
    /// name is a no-op.
    bool showAsset(const char* name) noexcept;

    /// Re-decode the current asset, undoing an overlay (the volume HUD) that
    /// painted over it. False when no face is on screen yet.
    bool repaint() noexcept;

    /// Flat colour over the whole panel, invalidating the cached face. False when
    /// the panel rejects the blit.
    bool fillColour(uint16_t rgb565) noexcept;
    /// Flat colour straight from the panel driver, skipping the software
    /// framebuffer. Diagnostic: separates the display port from the face pipeline.
    bool fillDirect(uint16_t rgb565) noexcept;
    /// Drive the backlight line without touching the framebuffer.
    bool setBacklight(bool on) noexcept;
    void drawText(int x, int y, const char* text, uint16_t colour) noexcept;

    /// Native-RGB565 blit of a w*h buffer with row stride == w.
    bool drawRgb565(int x, int y, int w, int h, const uint16_t* native) noexcept;
    /// Copy native RGB565 out of the framebuffer. False without a framebuffer.
    bool readRgb565(int x, int y, int w, int h, uint16_t* out) const noexcept;

    int width() const noexcept { return width_; }
    int height() const noexcept { return height_; }
    bool ready() const noexcept { return lcd_.lcd().begun(); }
    bool hasSoftFramebuffer() const noexcept { return softFb_ != nullptr; }

private:
    void stamp(int x, int y, int w, int h, const uint16_t* native, int stride) noexcept;
    bool present() noexcept;
    bool presentRect(int x, int y, int w, int h) noexcept;

    cogitor::display::esp32::Esp32Lcd lcd_{
        cogitor::display::esp32::default_pins(),
        cogitor::display::esp32::default_config()};
    mutable Mutex lock_;
    Bytes softStore_;
    uint16_t* softFb_ = nullptr;
    Bytes lineStore_;
    uint16_t* lineBuf_ = nullptr;
    int width_ = 0;
    int height_ = 0;
    char currentAsset_[48] = {};
};

/// Process-wide face display. Bar-face has exactly one panel, shared by the UI
/// loop and the session display task.
FaceDisplay& faceDisplay() noexcept;

} // namespace bar::display
