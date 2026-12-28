#pragma once

/// Logs connectivity, platform session and resource state.
///
/// Replaces the embed-framework MonitorService, which hooked eight per-service
/// signals. The SDK reports most of that itself (IotService logs connects,
/// MetricsService publishes telemetry), so what is left worth printing is the
/// link transitions, the wake word, and a slow periodic health line.
///
/// Runs entirely on the Loop thread.

#include <cstdint>

#include "cogitor/app/iot_service.hpp"
#include "cogitor/app/service.hpp"
#include "cogitor/core/loop.hpp"
#include "cogitor/hal/system.hpp"

#include "bar_support/rtos.hpp"
#include "voice_detection/voice_detection_service.hpp"

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_system.h"

namespace bar {

class MonitorService final : public cogitor::app::Service {
public:
    static constexpr uint32_t kHealthPeriodMs = 30'000;

    MonitorService(cogitor::Loop& loop, const cogitor::app::IotService& iot,
                   audio::VoiceDetectionService* voice) noexcept
        : loop_(loop), iot_(iot), voice_(voice)
    {}

    const char* name() const noexcept override { return "monitor"; }

    bool start() noexcept override
    {
        net_up_sub_ = loop_.subscribe(cogitor::SystemEvent::NetUp,
                                      cogitor::bind<&MonitorService::onNetUp>(this));
        net_down_sub_ = loop_.subscribe(cogitor::SystemEvent::NetDown,
                                        cogitor::bind<&MonitorService::onNetDown>(this));
        if (net_up_sub_ == 0 || net_down_sub_ == 0) {
            return false;
        }
        if (voice_ != nullptr && !voice_->onWakeWord.listen(&MonitorService::onWake, this)) {
            ESP_LOGW(TAG, "no wake-word slot left");
        }
        timer_id_ = loop_.add_timer(kHealthPeriodMs, true,
                                    cogitor::bind<&MonitorService::healthLine>(this));
        return timer_id_ != 0;
    }

    void stop() noexcept override
    {
        if (timer_id_ != 0) {
            loop_.cancel_timer(timer_id_);
            timer_id_ = 0;
        }
        if (net_up_sub_ != 0) {
            loop_.unsubscribe(net_up_sub_);
            net_up_sub_ = 0;
        }
        if (net_down_sub_ != 0) {
            loop_.unsubscribe(net_down_sub_);
            net_down_sub_ = 0;
        }
        if (voice_ != nullptr) {
            voice_->onWakeWord.ignore(&MonitorService::onWake);
        }
    }

private:
    void onNetUp(const cogitor::SystemEventData& data) noexcept
    {
        ESP_LOGI(TAG, "WiFi UP ip=%s", data.ip != nullptr ? data.ip : "?");
    }

    void onNetDown(const cogitor::SystemEventData&) noexcept
    {
        ESP_LOGI(TAG, "WiFi DOWN");
    }

    static void onWake(const audio::WakeWordDetected& msg, void*) noexcept
    {
        ESP_LOGI(TAG, "wake word id=%u threshold=%d", static_cast<unsigned>(msg.wakeWordId),
                 static_cast<int>(msg.threshold));
    }

    void healthLine() noexcept
    {
        const auto& stats = iot_.stats();
        ESP_LOGI(TAG,
                 "heap=%u dram=%u psram=%u uptime=%us net=%d online=%d "
                 "up=%u down=%u retry=%u ntp=%u metrics=%u",
                 static_cast<unsigned>(esp_get_free_heap_size()),
                 static_cast<unsigned>(heap_caps_get_free_size(MALLOC_CAP_INTERNAL)),
                 static_cast<unsigned>(heap_caps_get_free_size(MALLOC_CAP_SPIRAM)),
                 static_cast<unsigned>(cogitor::hal::uptime_s()),
                 iot_.net_available() ? 1 : 0, iot_.online() ? 1 : 0,
                 static_cast<unsigned>(stats.connects),
                 static_cast<unsigned>(stats.disconnects),
                 static_cast<unsigned>(stats.reconnects),
                 static_cast<unsigned>(stats.ntp_syncs),
                 static_cast<unsigned>(stats.metrics_sent));
    }

    cogitor::Loop& loop_;
    const cogitor::app::IotService& iot_;
    audio::VoiceDetectionService* voice_;
    cogitor::TimerId timer_id_ = 0;
    cogitor::SubId net_up_sub_ = 0;
    cogitor::SubId net_down_sub_ = 0;

    static constexpr char TAG[] = "monitor";
};

} // namespace bar
