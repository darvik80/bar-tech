#pragma once

/// Polls a HAL netlink and republishes it as Loop system events.
///
/// cogitor-iot-sdk has one loop-wide event channel (`SystemEvent::NetUp/NetDown`)
/// and no port that drives it: `WifiSta` only exposes `link_up()`. Services that
/// react to connectivity (IotService, voice detection, this app's monitor) subscribe
/// to the Loop, so the watcher has to run first.
///
/// The first tick always reports the current state, so a link that came up before
/// `Loop::run()` was entered is not missed by subscriptions made during bring-up.

#include <cstdint>

#include "cogitor/app/service.hpp"
#include "cogitor/core/loop.hpp"
#include "cogitor/hal/netlink.hpp"
#include "cogitor/hal/system.hpp"

#include "esp_log.h"

namespace bar {

class LinkWatcher final : public cogitor::app::Service {
public:
    static constexpr uint32_t kPollMs = 500;

    LinkWatcher(cogitor::Loop& loop, cogitor::hal::NetLink& link) noexcept
        : loop_(loop), link_(link)
    {}

    const char* name() const noexcept override { return "link"; }

    bool start() noexcept override
    {
        timer_id_ = loop_.add_timer(kPollMs, true, cogitor::bind<&LinkWatcher::poll>(this));
        return timer_id_ != 0;
    }

    void stop() noexcept override
    {
        if (timer_id_ != 0) {
            loop_.cancel_timer(timer_id_);
            timer_id_ = 0;
        }
    }

    bool ip(char* out, std::size_t len) const noexcept
    {
        const auto addr = cogitor::hal::net_ip();
        if (!addr) {
            return false;
        }
        const auto view = addr.value().view();
        if (view.size() + 1 > len) {
            return false;
        }
        for (std::size_t i = 0; i < view.size(); ++i) {
            out[i] = view[i];
        }
        out[view.size()] = '\0';
        return true;
    }

    bool up() const noexcept { return up_; }

private:
    void poll() noexcept
    {
        const bool now = link_.link_up();
        const bool up = now && !up_;
        const bool down = !now && up_;
        up_ = now;
        if (!up && !down) {
            return;
        }
        char buf[16] = {};
        if (up_ && !ip(buf, sizeof(buf))) {
            buf[0] = '\0';
        }
        const cogitor::SystemEventData data{up_ ? buf : nullptr};
        loop_.emit(up_ ? cogitor::SystemEvent::NetUp : cogitor::SystemEvent::NetDown, data);
        ESP_LOGI(TAG, "link %s%s%s", up_ ? "UP" : "DOWN",
                 (up_ && buf[0] != '\0') ? " ip=" : "", up_ ? buf : "");
    }

    cogitor::Loop& loop_;
    cogitor::hal::NetLink& link_;
    cogitor::TimerId timer_id_ = 0;
    bool up_ = false;

    static constexpr char TAG[] = "link";
};

} // namespace bar
