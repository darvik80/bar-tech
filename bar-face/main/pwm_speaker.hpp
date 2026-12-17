#pragma once

#include <cstddef>
#include <cstdint>

/// Tiny LEDC PWM “DAC” for a passive speaker on one GPIO.
/// Not for ES8311 / I2S — phase1 sound FX only.
class PwmSpeaker {
public:
    /// Configure LEDC on gpio (default GPIO13). Returns false on LEDC error.
    bool init(int gpio = 13);

    /// Play mono PCM16 at sampleRate Hz (blocking).
    bool playPcm16(const int16_t* samples, size_t count, int sampleRate);

    /// Play a PCM WAV from memory (RIFF). Supports 8/16-bit, mono or stereo
    /// (stereo mixed to mono). Compressed WAV rejected. Blocking.
    bool playWav(const uint8_t* data, size_t size);

    /// Play active profile speak WAV (barmen-speak / cat-speak).
    bool playProfileSpeak();

    bool isReady() const { return ready_; }

private:
    bool ready_ = false;
};
