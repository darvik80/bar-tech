#include "pwm_speaker.hpp"
#include "wav_play.hpp"

#include "embed/heap.hpp"
#include "driver/ledc.h"
#include "esp_err.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_rom_sys.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#include <cstring>

namespace {

constexpr char TAG[] = "pwm.spk";

constexpr ledc_mode_t      kMode    = LEDC_LOW_SPEED_MODE;
constexpr ledc_timer_t     kTimer   = LEDC_TIMER_0;
constexpr ledc_channel_t   kChannel = LEDC_CHANNEL_0;
constexpr ledc_timer_bit_t kRes     = LEDC_TIMER_10_BIT;
constexpr uint32_t         kPwmHz   = 32000;
constexpr uint32_t         kDutyMax = (1u << 10) - 1u;  // 1023

uint16_t rd16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0] | (p[1] << 8));
}

uint32_t rd32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0] | (p[1] << 8) | (p[2] << 16) | (p[3] << 24));
}

} // namespace

bool PwmSpeaker::init(int gpio) {
    if (gpio < 0) {
        ESP_LOGE(TAG, "invalid gpio %d", gpio);
        return false;
    }

    ledc_timer_config_t timer = {};
    timer.speed_mode      = kMode;
    timer.duty_resolution = kRes;
    timer.timer_num       = kTimer;
    timer.freq_hz         = kPwmHz;
    timer.clk_cfg         = LEDC_AUTO_CLK;

    esp_err_t err = ledc_timer_config(&timer);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "ledc_timer_config: %s", esp_err_to_name(err));
        return false;
    }

    ledc_channel_config_t ch = {};
    ch.gpio_num   = gpio;
    ch.speed_mode = kMode;
    ch.channel    = kChannel;
    ch.intr_type  = LEDC_INTR_DISABLE;
    ch.timer_sel  = kTimer;
    ch.duty       = kDutyMax / 2;
    ch.hpoint     = 0;

    err = ledc_channel_config(&ch);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "ledc_channel_config: %s", esp_err_to_name(err));
        return false;
    }

    ready_ = true;
    ESP_LOGI(TAG, "LEDC PWM ready on GPIO%d @ %lu Hz / 10-bit", gpio,
             static_cast<unsigned long>(kPwmHz));
    return true;
}

bool PwmSpeaker::playPcm16(const int16_t* samples, size_t count, int sampleRate) {
    if (!ready_ || !samples || count == 0 || sampleRate <= 0) return false;

    const uint32_t periodUs = 1'000'000u / static_cast<uint32_t>(sampleRate);

    for (size_t i = 0; i < count; ++i) {
        const int32_t s = samples[i];
        const uint32_t duty =
            static_cast<uint32_t>(((s + 32768) * static_cast<int32_t>(kDutyMax)) / 65535);

        ledc_set_duty(kMode, kChannel, duty);
        ledc_update_duty(kMode, kChannel);
        esp_rom_delay_us(periodUs);
    }

    ledc_set_duty(kMode, kChannel, kDutyMax / 2);
    ledc_update_duty(kMode, kChannel);
    return true;
}

bool PwmSpeaker::playWav(const uint8_t* data, size_t size) {
    if (!ready_ || !data || size < 44) {
        ESP_LOGW(TAG, "wav: too small (%u)", static_cast<unsigned>(size));
        return false;
    }
    if (std::memcmp(data, "RIFF", 4) != 0 || std::memcmp(data + 8, "WAVE", 4) != 0) {
        ESP_LOGW(TAG, "wav: not RIFF/WAVE");
        return false;
    }

    const uint8_t* fmt    = nullptr;
    uint32_t       fmtLen = 0;
    const uint8_t* pcm    = nullptr;
    uint32_t       pcmLen = 0;

    size_t off = 12;
    while (off + 8 <= size) {
        const uint8_t* chunk = data + off;
        const uint32_t id    = rd32(chunk);
        const uint32_t len   = rd32(chunk + 4);
        const size_t   body  = off + 8;
        if (body + len > size) {
            ESP_LOGW(TAG, "wav: truncated chunk");
            return false;
        }
        if (id == 0x20746d66u) {  // "fmt "
            fmt    = data + body;
            fmtLen = len;
        } else if (id == 0x61746164u) {  // "data"
            pcm    = data + body;
            pcmLen = len;
        }
        off = body + len + (len & 1u);  // word-align
    }

    if (!fmt || fmtLen < 16 || !pcm || pcmLen == 0) {
        ESP_LOGW(TAG, "wav: missing fmt/data");
        return false;
    }

    const uint16_t audioFormat = rd16(fmt + 0);
    const uint16_t channels    = rd16(fmt + 2);
    const uint32_t sampleRate  = rd32(fmt + 4);
    const uint16_t bits        = rd16(fmt + 14);

    if (audioFormat != 1) {
        ESP_LOGW(TAG, "wav: need PCM (format=%u)", audioFormat);
        return false;
    }
    if (channels < 1 || channels > 2) {
        ESP_LOGW(TAG, "wav: channels=%u unsupported", channels);
        return false;
    }
    if (bits != 8 && bits != 16) {
        ESP_LOGW(TAG, "wav: bits=%u unsupported", bits);
        return false;
    }
    if (sampleRate == 0 || sampleRate > 48000) {
        ESP_LOGW(TAG, "wav: bad rate %lu", static_cast<unsigned long>(sampleRate));
        return false;
    }

    const size_t bytesPerFrame = (bits / 8) * channels;
    if (bytesPerFrame == 0 || pcmLen < bytesPerFrame) return false;
    const size_t frames = pcmLen / bytesPerFrame;

    // Decode to mono int16 (heap - short FX only).
    auto* mono = static_cast<int16_t*>(
        embed::heap::mallocPreferPsram(frames * sizeof(int16_t)));
    if (!mono) {
        ESP_LOGE(TAG, "wav: OOM %u frames", static_cast<unsigned>(frames));
        return false;
    }

    for (size_t i = 0; i < frames; ++i) {
        const uint8_t* fr = pcm + i * bytesPerFrame;
        int32_t        s  = 0;
        if (bits == 16) {
            s = static_cast<int16_t>(rd16(fr));
            if (channels == 2) {
                const int32_t r = static_cast<int16_t>(rd16(fr + 2));
                s = (s + r) / 2;
            }
        } else {
            // 8-bit WAV is unsigned 0..255, mid 128.
            s = (static_cast<int32_t>(fr[0]) - 128) << 8;
            if (channels == 2) {
                const int32_t r = (static_cast<int32_t>(fr[1]) - 128) << 8;
                s = (s + r) / 2;
            }
        }
        mono[i] = static_cast<int16_t>(s);
    }

    ESP_LOGI(TAG, "wav: %u Hz %u-bit ch=%u frames=%u",
             static_cast<unsigned>(sampleRate), bits, channels,
             static_cast<unsigned>(frames));
    const bool ok = playPcm16(mono, frames, static_cast<int>(sampleRate));
    embed::heap::free(mono);
    return ok;
}

bool PwmSpeaker::playProfileSpeak() {
    size_t n = 0;
    const uint8_t* data = profileSpeakWav(&n);
    ESP_LOGI(TAG, "profile speak (%u bytes)", static_cast<unsigned>(n));
    return playWav(data, n);
}
