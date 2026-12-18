#include "opus_codec.hpp"

#include "embed/heap.hpp"
#include "opus.h"
#include "esp_log.h"
#include "esp_heap_caps.h"

static constexpr char TAG[] = "opus";

namespace embed::audio {

bool OpusCodec::init(int sampleRate, int channels) {
    destroy();

    // Prefer PSRAM when CONFIG_EMBED_PREFER_PSRAM + SPIRAM present.
    int err = 0;
    int encSize = opus_encoder_get_size(channels);
    encoder_ = embed::heap::callocPreferPsram(1, static_cast<size_t>(encSize));
    if (!encoder_) {
        ESP_LOGE(TAG, "encoder alloc failed (%d bytes)", encSize);
        return false;
    }
    err = opus_encoder_init(static_cast<OpusEncoder*>(encoder_),
                            sampleRate, channels, OPUS_APPLICATION_AUDIO);
    if (err != OPUS_OK) {
        ESP_LOGE(TAG, "opus_encoder_init failed: %d", err);
        embed::heap::free(encoder_);
        encoder_ = nullptr;
        return false;
    }
    auto* enc = static_cast<OpusEncoder*>(encoder_);
    opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY(0));       // match xiaozhi - minimal CPU
    opus_encoder_ctl(enc, OPUS_SET_BITRATE(OPUS_AUTO));  // adaptive bitrate
    opus_encoder_ctl(enc, OPUS_SET_VBR(1));
    opus_encoder_ctl(enc, OPUS_SET_DTX(1));

    int decSize = opus_decoder_get_size(channels);
    decoder_ = embed::heap::callocPreferPsram(1, static_cast<size_t>(decSize));
    if (!decoder_) {
        ESP_LOGE(TAG, "decoder alloc failed (%d bytes)", decSize);
        embed::heap::free(encoder_);
        encoder_ = nullptr;
        return false;
    }
    err = opus_decoder_init(static_cast<OpusDecoder*>(decoder_),
                            sampleRate, channels);
    if (err != OPUS_OK) {
        ESP_LOGE(TAG, "opus_decoder_init failed: %d", err);
        embed::heap::free(decoder_);
        embed::heap::free(encoder_);
        encoder_ = nullptr;
        decoder_ = nullptr;
        return false;
    }

    ESP_LOGI(TAG, "initialized - %d Hz, %d ch, AUDIO, auto-bitrate VBR+DTX "
             "(enc=%d, dec=%d, prefer_psram=%d)",
             sampleRate, channels, encSize, decSize,
             (int)embed::heap::preferPsram());
    return true;
}

void OpusCodec::destroy() {
    if (encoder_) {
        embed::heap::free(encoder_);
        encoder_ = nullptr;
    }
    if (decoder_) {
        embed::heap::free(decoder_);
        decoder_ = nullptr;
    }
}

int OpusCodec::encode(std::span<const int16_t> pcm, std::span<uint8_t> out) {
    if (!encoder_ || pcm.empty() || out.empty()) {
        return -1;
    }
    return opus_encode(static_cast<OpusEncoder*>(encoder_),
                       pcm.data(), static_cast<int>(pcm.size()),
                       out.data(), static_cast<opus_int32>(out.size()));
}

int OpusCodec::decode(std::span<const uint8_t> data, std::span<int16_t> pcm) {
    if (!decoder_ || data.empty() || pcm.empty()) {
        return -1;
    }
    return opus_decode(static_cast<OpusDecoder*>(decoder_),
                       data.data(), static_cast<opus_int32>(data.size()),
                       pcm.data(), static_cast<int>(pcm.size()), 0);
}

} // namespace embed::audio
