#pragma once

#include <cstddef>
#include <cstdint>
#include <span>

namespace embed::audio {

/// Thin RAII wrapper around libopus encoder + decoder.
///
/// Configured for 16 kHz mono VOIP - matches the UDP audio protocol
/// (20 ms frames = 320 samples).
class OpusCodec {
public:
    OpusCodec() = default;
    ~OpusCodec() { destroy(); }

    OpusCodec(const OpusCodec&) = delete;
    OpusCodec& operator=(const OpusCodec&) = delete;

    /// Create encoder + decoder.
    /// @return true on success
    bool init(int sampleRate = 16000, int channels = 1);

    /// Release encoder and decoder handles.
    void destroy();

    bool isInitialized() const { return encoder_ != nullptr; }

    /// Encode one frame of PCM samples into OPUS.
    /// @param pcm  input PCM16 samples (one frame)
    /// @param out  output buffer for the encoded OPUS packet
    /// @return encoded packet size in bytes, or negative on error
    int encode(std::span<const int16_t> pcm, std::span<uint8_t> out);

    /// Decode one OPUS packet into PCM samples.
    /// @param data  encoded OPUS packet
    /// @param pcm   output buffer; size is the max samples per channel
    /// @return number of decoded samples, or negative on error
    int decode(std::span<const uint8_t> data, std::span<int16_t> pcm);

    /// Maximum encoded packet size (generous upper bound for 20 ms @ 16 kHz).
    static constexpr int kMaxPacketSize = 256;

private:
    void* encoder_ = nullptr;  ///< OpusEncoder*
    void* decoder_ = nullptr;  ///< OpusDecoder*
};

} // namespace embed::audio
