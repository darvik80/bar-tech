#include "wav_play.hpp"

#include "audio_bus/audio_bus_service.hpp"
#include "embed/bytes.hpp"
#include "embed/heap.hpp"

#include "esp_heap_caps.h"
#include "esp_log.h"
#include "sdkconfig.h"

#include <cstring>

namespace {

constexpr char TAG[] = "wav";

extern const uint8_t barmen_speak_wav_start[] asm("_binary_barmen_speak_wav_start");
extern const uint8_t barmen_speak_wav_end[]   asm("_binary_barmen_speak_wav_end");
extern const uint8_t cat_speak_wav_start[]    asm("_binary_cat_speak_wav_start");
extern const uint8_t cat_speak_wav_end[]      asm("_binary_cat_speak_wav_end");

uint16_t rd16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0] | (p[1] << 8));
}

uint32_t rd32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0] | (p[1] << 8) | (p[2] << 16) | (p[3] << 24));
}

} // namespace

const uint8_t* profileSpeakWav(size_t* outSize) {
#if defined(CONFIG_BAR_FACE_PROFILE_CAT)
    const size_t n = static_cast<size_t>(cat_speak_wav_end - cat_speak_wav_start);
    if (outSize) *outSize = n;
    return cat_speak_wav_start;
#else
    const size_t n = static_cast<size_t>(barmen_speak_wav_end - barmen_speak_wav_start);
    if (outSize) *outSize = n;
    return barmen_speak_wav_start;
#endif
}

bool playWavOnBus(embed::audio::AudioBusService* bus, std::span<const uint8_t> wav) {
    const uint8_t* data = wav.data();
    const size_t size = wav.size();
    if (!bus || !bus->isReady() || wav.empty() || size < 44) {
        ESP_LOGW(TAG, "bus/wav not ready");
        return false;
    }
    if (std::memcmp(data, "RIFF", 4) != 0 || std::memcmp(data + 8, "WAVE", 4) != 0) {
        ESP_LOGW(TAG, "not RIFF/WAVE");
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
            ESP_LOGW(TAG, "truncated chunk");
            return false;
        }
        if (id == 0x20746d66u) {
            fmt    = data + body;
            fmtLen = len;
        } else if (id == 0x61746164u) {
            pcm    = data + body;
            pcmLen = len;
        }
        off = body + len + (len & 1u);
    }

    if (!fmt || fmtLen < 16 || !pcm || pcmLen == 0) {
        ESP_LOGW(TAG, "missing fmt/data");
        return false;
    }

    const uint16_t audioFormat = rd16(fmt + 0);
    const uint16_t channels    = rd16(fmt + 2);
    const uint32_t sampleRate  = rd32(fmt + 4);
    const uint16_t bits        = rd16(fmt + 14);

    if (audioFormat != 1 || channels < 1 || channels > 2 || (bits != 8 && bits != 16)) {
        ESP_LOGW(TAG, "unsupported fmt=%u ch=%u bits=%u", audioFormat, channels, bits);
        return false;
    }
    if (sampleRate == 0 || sampleRate > 48000) {
        ESP_LOGW(TAG, "bad rate %lu", static_cast<unsigned long>(sampleRate));
        return false;
    }

    const size_t bytesPerFrame = (bits / 8) * channels;
    if (bytesPerFrame == 0 || pcmLen < bytesPerFrame) return false;
    const size_t srcFrames = pcmLen / bytesPerFrame;

    embed::bytes monoStore = embed::bytes::alloc(srcFrames * sizeof(int16_t));
    if (!monoStore) {
        ESP_LOGE(TAG, "OOM src frames=%u", static_cast<unsigned>(srcFrames));
        return false;
    }
    auto* mono = reinterpret_cast<int16_t*>(monoStore.data);

    for (size_t i = 0; i < srcFrames; ++i) {
        const uint8_t* fr = pcm + i * bytesPerFrame;
        int32_t        s  = 0;
        if (bits == 16) {
            s = static_cast<int16_t>(rd16(fr));
            if (channels == 2) {
                const int32_t r = static_cast<int16_t>(rd16(fr + 2));
                s = (s + r) / 2;
            }
        } else {
            s = (static_cast<int32_t>(fr[0]) - 128) << 8;
            if (channels == 2) {
                const int32_t r = (static_cast<int32_t>(fr[1]) - 128) << 8;
                s = (s + r) / 2;
            }
        }
        mono[i] = static_cast<int16_t>(s);
    }

    const int dstRate = bus->sampleRate();
    int16_t*  out     = mono;
    size_t    outN    = srcFrames;
    embed::bytes resampleStore;

    if (static_cast<int>(sampleRate) != dstRate) {
        outN = static_cast<size_t>(
            (static_cast<uint64_t>(srcFrames) * static_cast<uint32_t>(dstRate)) /
            sampleRate);
        if (outN == 0) {
            return false;
        }
        resampleStore = embed::bytes::alloc(outN * sizeof(int16_t));
        if (!resampleStore) {
            ESP_LOGE(TAG, "OOM resample %u", static_cast<unsigned>(outN));
            return false;
        }
        auto* resampled = reinterpret_cast<int16_t*>(resampleStore.data);
        for (size_t i = 0; i < outN; ++i) {
            const double srcPos =
                static_cast<double>(i) * static_cast<double>(sampleRate) /
                static_cast<double>(dstRate);
            const size_t i0 = static_cast<size_t>(srcPos);
            const size_t i1 = (i0 + 1 < srcFrames) ? (i0 + 1) : i0;
            const double frac = srcPos - static_cast<double>(i0);
            const double v =
                mono[i0] * (1.0 - frac) + mono[i1] * frac;
            resampled[i] = static_cast<int16_t>(v);
        }
        out = resampled;
        monoStore.free();
        mono = nullptr;
    }

    ESP_LOGI(TAG, "wav %lu Hz -> bus %d Hz, frames=%u",
             static_cast<unsigned long>(sampleRate), dstRate,
             static_cast<unsigned>(outN));

    constexpr size_t kChunk = 512;
    bool ok = true;
    for (size_t i = 0; i < outN && ok; i += kChunk) {
        const size_t n = (i + kChunk <= outN) ? kChunk : (outN - i);
        ok = bus->play(out + i, n);
    }

    return ok;
}

bool playProfileSpeakOnBus(embed::audio::AudioBusService* bus) {
    size_t n = 0;
    const uint8_t* data = profileSpeakWav(&n);
#if defined(CONFIG_BAR_FACE_PROFILE_CAT)
    ESP_LOGI(TAG, "cat-speak.wav (%u bytes)", static_cast<unsigned>(n));
#else
    ESP_LOGI(TAG, "barmen-speak.wav (%u bytes)", static_cast<unsigned>(n));
#endif
    return playWavOnBus(bus, std::span<const uint8_t>{data, n});
}
