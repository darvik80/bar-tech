#pragma once

#include <cstddef>
#include <cstdint>
#include <span>

namespace embed::audio {
class AudioBusService;
}

/// Play a PCM WAV through ES8311 AudioBus (mono mix + resample to bus rate).
bool playWavOnBus(embed::audio::AudioBusService* bus, std::span<const uint8_t> wav);

/// Embedded speak clip for the active BAR_FACE_PROFILE (barmen-speak / cat-speak).
const uint8_t* profileSpeakWav(size_t* outSize);

/// Play profile speak WAV on AudioBus.
bool playProfileSpeakOnBus(embed::audio::AudioBusService* bus);
