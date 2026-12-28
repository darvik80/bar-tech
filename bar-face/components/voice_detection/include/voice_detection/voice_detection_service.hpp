#pragma once

#include <cstdint>
#include <span>
#include <type_traits>
#include <vector>

#include "audio_bus/audio_bus_service.hpp"
#include "bar_support/channel.hpp"
#include "bar_support/rtos.hpp"
#include "cogitor/app/service.hpp"
#include "cogitor/core/loop.hpp"

namespace bar::audio {

// ── Messages ────────────────────────────────────────────────────────────

/// Emitted when the wake-word engine fires (WakeNet or MultiNet).
struct WakeWordDetected {
    uint32_t wakeWordId;    ///< WakeNet command-id (≥ 1) or 200+ for MultiNet
    int32_t  threshold;     ///< detection threshold that was used
};
static_assert(std::is_trivially_copyable_v<WakeWordDetected>);

/// Emitted on every VAD state change.
struct VoiceActivityEvent {
    /// 0 = silence, 1 = speech (matches esp-sr vad_state_t values).
    uint8_t  vadState;
    uint32_t frameIndex;    ///< monotonic fetch-loop counter
};
static_assert(std::is_trivially_copyable_v<VoiceActivityEvent>);

// ── Service ─────────────────────────────────────────────────────────────

/// Callback for AFE-processed PCM (NS) after each fetch.
/// Fires in the fetch task context (core 0).
/// @param samples  PCM 16-bit mono samples
/// @param ctx      user context pointer
using AudioFrameCallback = void(*)(std::span<const int16_t> samples, void* ctx);

/// Audio front-end + voice detection via esp-sr.
///
/// Owns the full voice pipeline:
///   • **feed**  - reads audio from AudioBusService (mic), pushes into AFE + MultiNet
///   • **fetch** - pulls AFE results, emits VAD / WakeNet events
///
/// Wake word detection uses two engines:
///   • WakeNet (via AFE) - pre-built models (Hi Jason, Alexa, …)
///   • MultiNet (command-word recognizer) - configurable commands
class VoiceDetectionService final : public cogitor::app::Service {
public:
    /// The app owns both dependencies; they must outlive this service.
    VoiceDetectionService(cogitor::Loop& loop, AudioBusService& audioBus) noexcept
        : onWakeWord(loop), onVoiceActivity(loop), loop_(loop), audioBus_(audioBus) {}

    const char* name() const noexcept override { return "VoiceDetectionService"; }

    /// Model discovery + AFE creation. false aborts bring-up.
    bool init() noexcept override;
    /// Loop event subscriptions + feed/fetch tasks.
    bool start() noexcept override;
    void stop() noexcept override;

    /// Wake-word detected (WakeNet or custom). Handlers run on the Loop thread.
    bar::LoopChannel<WakeWordDetected>   onWakeWord;
    /// VAD state changed. Handlers run on the Loop thread.
    bar::LoopChannel<VoiceActivityEvent> onVoiceActivity;

    /// Register a callback for every AFE fetch PCM frame (noise-suppressed).
    /// Multiple callbacks supported (up to 4). Pass nullptr to unregister.
    void setAudioFrameCallback(AudioFrameCallback cb, void* ctx);

    /// Enable/disable voice processing (mic -> AFE -> callback + VAD events).
    /// When disabled, feed task still reads I2S (to keep mic hardware happy)
    /// but does NOT call the audio frame callback or emit VAD events.
    /// This prevents speaker -> mic feedback during TTS playback.
    void EnableVoiceProcessing(bool enable);

    /// Enable/disable wake word detection independently.
    /// Wake word detection is only meaningful when voice processing is enabled.
    void EnableWakeWordDetection(bool enable);

private:
    // ── task entry points ──
    static void feedTaskEntry(void* arg);
    static void fetchTaskEntry(void* arg);

    // ── Loop system-event wiring ──
    void onNetUp(const cogitor::SystemEventData& ev) noexcept;
    void onNetDown(const cogitor::SystemEventData& ev) noexcept;
    cogitor::SubId netUpSub_   = 0;
    cogitor::SubId netDownSub_ = 0;

    // ── dependencies (not owned) ──
    cogitor::Loop&   loop_;
    AudioBusService& audioBus_;

    // ── state ──
    /// Opaque AFE types - forward-declared to keep esp-sr out of the header.
    const void* afeHandle_ = nullptr;   ///< esp_afe_sr_iface_t*
    void*       afeData_   = nullptr;   ///< esp_afe_sr_data_t*
    void*       models_    = nullptr;   ///< srmodel_list_t* (esp-sr model list)

    bar::Task feedTask_;
    bar::Task fetchTask_;

    volatile bool running_       = false;
    bool          hasWakeNet_    = false;
    uint32_t      frameIndex_    = 0;

    // Voice processing pause (xiaozhi-style: mic reads continue but no callback/VAD)
    volatile bool voiceProcessingEnabled_ = true;
    bool          wakeWordEnabled_        = true;

    // Audio frame callbacks (multiple listeners supported)
    static constexpr int kMaxAudioFrameCallbacks = 4;
    struct AudioCbEntry {
        AudioFrameCallback cb  = nullptr;
        void*              ctx = nullptr;
    };
    AudioCbEntry audioFrameCbs_[kMaxAudioFrameCallbacks];

    // ── MultiNet (ESP-SR command-word recognizer) ──
    const void*          mnHandle_     = nullptr;  ///< esp_mn_iface_t*
    void*                mnModelData_  = nullptr;  ///< model_iface_data_t*
    bool                 hasMultiNet_  = false;
    int                  mnChunkSize_  = 0;
    std::vector<int16_t> mnBuffer_;                ///< PCM accumulation buffer
};

} // namespace bar::audio
