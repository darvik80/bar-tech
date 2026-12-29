#pragma once

/// VOL+/VOL- keys and the volume HUD, AI board only.
///
/// embed-framework had a ButtonService with slot-based events; the SDK has no
/// button layer, so this polls two input pins from the Loop and keeps the same
/// press-and-hold repeat the old service gave. The HUD itself is unchanged: it
/// reads the panel's soft framebuffer back and blends a glass strip over it.
///
/// The HUD is also driven by the vol+/vol- RPCs via showOverlay().
/// Everything here runs on the Loop thread.

#include <cstdint>

#include "cogitor/app/service.hpp"
#include "cogitor/core/loop.hpp"
#include "cogitor/core/result.hpp"
#include "cogitor/hal/esp32.hpp"

#include "bar_display/face_display.hpp"

namespace bar {

namespace audio {
class AudioBusService;
}

/// Steps the platform RPC and the keys share with each press.
constexpr int kVolStep = 8;

/// AI board volume keys: active-low to GND, internal pull-up.
constexpr int kVolUpGpio = 40;
constexpr int kVolDownGpio = 39;

/// How long the HUD keeps the bottom strip before the face is restored.
constexpr uint32_t kOverlayMs = 1800;

class VolumeKeys final : public cogitor::app::Service {
public:
    static constexpr uint32_t kScanMs = 20;
    static constexpr int kDebounceSamples = 2;
    static constexpr uint32_t kRepeatAfterMs = 450;
    static constexpr uint32_t kRepeatEveryMs = 180;

    VolumeKeys(cogitor::Loop& loop, audio::AudioBusService& bus,
               bar::display::FaceDisplay& face) noexcept;

    const char* name() const noexcept override { return "volkeys"; }

    bool init() noexcept override;
    bool start() noexcept override;
    void stop() noexcept override;

    /// Paint the volume strip for a 0..255 DAC value and start the overlay window.
    void showOverlay(uint8_t dacVolume) noexcept;

    /// True while the overlay owns the bottom strip, so the face slideshow waits.
    bool overlayBlocking() const noexcept;

    /// Consumes the one-shot "overlay just expired, redraw the face" flag.
    bool takeOverlayRestore() noexcept;

private:
    struct Key {
        cogitor::hal::esp32::GpioPin pin;
        int delta = 0;
        bool stable = false;
        int same = 0;
        uint32_t nextMs = 0;
    };

    void scanAll() noexcept;
    void expireOverlay() noexcept;
    void scan(Key& key) noexcept;
    void step(const Key& key) noexcept;

    cogitor::Loop& loop_;
    audio::AudioBusService& bus_;
    bar::display::FaceDisplay& face_;
    Key up_{cogitor::hal::esp32::GpioPin{kVolUpGpio}, kVolStep};
    Key down_{cogitor::hal::esp32::GpioPin{kVolDownGpio}, -kVolStep};
    cogitor::TimerId timer_id_ = 0;
    uint32_t overlayUntil_ = 0;
    bool needRestore_ = false;
    bool configured_ = false;
};

} // namespace bar
