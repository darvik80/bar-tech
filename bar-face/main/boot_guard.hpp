#pragma once

/// Boot self-test for bar-face: an image that never reaches "healthy" rolls back.
///
/// Replaces embed-framework's `checkCrashLoopRollback()` / `failUnconfirmedFirmware()`.
/// Only the ESP-IDF rollback slot machine can decide whether a reboot is safe, so
/// nothing here restarts the device unless the running image is actually pending
/// verification; otherwise a boot loop would be the cure worse than the disease.

#include <cstddef>
#include <cstdint>
#include <span>

#include "sdkconfig.h"

#include "cogitor/app/service.hpp"
#include "cogitor/core/result.hpp"
#include "cogitor/hal/storage.hpp"
#include "bar_support/rtos.hpp"

#include "esp_log.h"
#include "esp_ota_ops.h"
#include "esp_system.h"

namespace bar {

class BootGuard final : public cogitor::app::Service {
public:
    static constexpr uint8_t kKeyMax = 8;
    static constexpr char TAG[] = "bootguard";

    explicit BootGuard(cogitor::hal::Storage& storage,
                       const char* key = "boots") noexcept
        : storage_(storage)
    {
        copyKey(key);
    }

    const char* name() const noexcept override { return "bootguard"; }

    bool init() noexcept override
    {
        const esp_partition_t* running = esp_ota_get_running_partition();
        esp_ota_img_states_t state = ESP_OTA_IMG_UNDEFINED;
        if (running != nullptr && esp_ota_get_state_partition(running, &state) == ESP_OK) {
            pending_ = state == ESP_OTA_IMG_PENDING_VERIFY;
        }
        if (!pending_) {
            ESP_LOGI(TAG, "image is not pending verification, self-test idle");
            return true;
        }

        uint8_t boots = 0;
        const auto got = storage_.get(key_, std::span<uint8_t>{&boots, sizeof(boots)});
        if (got && got.value() == sizeof(boots)) {
            boots_read_ = true;
        }
        if (boots_read_ && boots >= CONFIG_BAR_FACE_BOOT_LIMIT) {
            ESP_LOGE(TAG, "%u unconfirmed boots, rolling back", static_cast<unsigned>(boots));
            (void)storage_.erase(key_);
            (void)storage_.commit();
            // Marks the image invalid and restarts into the previous slot.
            const esp_err_t err = esp_ota_mark_app_invalid_rollback_and_reboot();
            ESP_LOGE(TAG, "rollback did not happen: %s", esp_err_to_name(err));
            return true; // unreachable: the call above restarts the chip
        }
        if (!writeCounter(boots + 1u)) {
            ESP_LOGW(TAG, "boot counter not persisted, self-test degraded");
        }
        return true;
    }

    bool start() noexcept override
    {
        if (!pending_) {
            return true;
        }
        if (!timer_.create(&BootGuard::onTimeout, this, "bf_boot")) {
            ESP_LOGW(TAG, "self-test timer unavailable");
            return true;
        }
        if (!timer_.startOnceUs(static_cast<uint64_t>(CONFIG_BAR_FACE_HEALTHY_TIMEOUT_MS) *
                                1000ull)) {
            ESP_LOGW(TAG, "self-test timer failed to arm");
            return true;
        }
        ESP_LOGI(TAG, "self-test armed for %d ms (limit %d boots)",
                 CONFIG_BAR_FACE_HEALTHY_TIMEOUT_MS, CONFIG_BAR_FACE_BOOT_LIMIT);
        return true;
    }

    void stop() noexcept override { timer_.reset(); }

    /// Called once the face is drawn and the link is usable.
    void confirm() noexcept
    {
        if (confirmed_) {
            return;
        }
        confirmed_ = true;
        timer_.stop();
        if (!pending_) {
            return;
        }
        (void)writeCounter(0);
        const esp_err_t err = esp_ota_mark_app_valid_cancel_rollback();
        if (err != ESP_OK) {
            ESP_LOGW(TAG, "mark valid failed: %s", esp_err_to_name(err));
        } else {
            ESP_LOGI(TAG, "firmware confirmed healthy");
        }
    }

    bool pending() const noexcept { return pending_; }

private:
    [[nodiscard]] bool writeCounter(uint8_t value) noexcept
    {
        if (storage_.set(key_, std::span<const uint8_t>{&value, sizeof(value)}) !=
            cogitor::Status::Ok) {
            return false;
        }
        return storage_.commit() == cogitor::Status::Ok;
    }

    static void onTimeout(void* arg) noexcept
    {
        auto* self = static_cast<BootGuard*>(arg);
        if (self->confirmed_) {
            return;
        }
        // A reboot while the image is pending verification is what the bootloader
        // reads as a failed self-test; it boots the previous slot next time up.
        ESP_LOGE(TAG, "not healthy within %d ms, rebooting to roll back",
                 CONFIG_BAR_FACE_HEALTHY_TIMEOUT_MS);
        esp_restart();
    }

    void copyKey(const char* key) noexcept
    {
        std::size_t i = 0;
        for (; key[i] != '\0' && i + 1 < kKeyMax; ++i) {
            key_[i] = key[i];
        }
        key_[i] = '\0';
    }

    cogitor::hal::Storage& storage_;
    Timer timer_;
    char key_[kKeyMax] = "boots";
    bool pending_ = false;
    bool boots_read_ = false;
    bool confirmed_ = false;
};

} // namespace bar
