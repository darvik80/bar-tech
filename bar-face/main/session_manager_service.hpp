#pragma once

#include "embed/embed.hpp"
#include "embed/state_machine.hpp"
#include "embed_mqtt/mqtt_service.hpp"
#include "cogitor_iot/cogitor_iot_service.hpp"
#include "voice_detection/voice_detection_service.hpp"
#include "display/display_service.hpp"
#include "audio_bus/audio_bus_service.hpp"
#include "udp_audio/udp_audio_transport.hpp"
#include "opus_codec.hpp"

#include "sdkconfig.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"

#include <cstdint>
#include <cstddef>
#include <string_view>

// Fallbacks if voice menu disabled / old sdkconfig without new symbols.
#ifndef CONFIG_BAR_FACE_VAD_START_COOLDOWN_MS
#define CONFIG_BAR_FACE_VAD_START_COOLDOWN_MS 3000
#endif
#ifndef CONFIG_BAR_FACE_FORCE_CAPTURE_MS
#define CONFIG_BAR_FACE_FORCE_CAPTURE_MS 3000
#endif
#ifndef CONFIG_BAR_FACE_PREROLL_MS
#define CONFIG_BAR_FACE_PREROLL_MS 1500
#endif
#ifndef CONFIG_BAR_FACE_MIN_SPEECH_MS_FOR_EOS
#define CONFIG_BAR_FACE_MIN_SPEECH_MS_FOR_EOS 800
#endif
#ifndef CONFIG_BAR_FACE_SILENCE_BEFORE_EOS_MS
#define CONFIG_BAR_FACE_SILENCE_BEFORE_EOS_MS 2000
#endif
#ifndef CONFIG_BAR_FACE_EOS_FLUSH_MS
#define CONFIG_BAR_FACE_EOS_FLUSH_MS 100
#endif
#ifndef CONFIG_BAR_FACE_TRAILING_FRAMES
#define CONFIG_BAR_FACE_TRAILING_FRAMES 5
#endif
#ifndef CONFIG_BAR_FACE_SHORT_NOISE_ABANDON_MS
#define CONFIG_BAR_FACE_SHORT_NOISE_ABANDON_MS 2000
#endif
#ifndef CONFIG_BAR_FACE_EOS_GOES_IDLE
#define CONFIG_BAR_FACE_EOS_GOES_IDLE 0
#endif
#ifndef CONFIG_BAR_FACE_WAIT_SESSION_SEC
#define CONFIG_BAR_FACE_WAIT_SESSION_SEC 5
#endif
#ifndef CONFIG_BAR_FACE_FOLLOWUP_SILENCE_SEC
#define CONFIG_BAR_FACE_FOLLOWUP_SILENCE_SEC 30
#endif
#ifndef CONFIG_BAR_FACE_PLAYBACK_TIMEOUT_SEC
#define CONFIG_BAR_FACE_PLAYBACK_TIMEOUT_SEC 30
#endif
#ifndef CONFIG_BAR_FACE_PLAYBACK_GAP_SEC
#define CONFIG_BAR_FACE_PLAYBACK_GAP_SEC 5
#endif
#ifndef CONFIG_BAR_FACE_FOLLOWUP_TIMEOUT_SEC
#define CONFIG_BAR_FACE_FOLLOWUP_TIMEOUT_SEC 30
#endif

namespace embed::audio {
namespace detail {
constexpr uint32_t kSessionTickMs = 20;
constexpr uint32_t msToTicks(uint32_t ms) {
    return (ms + kSessionTickMs - 1) / kSessionTickMs;
}
constexpr uint32_t secToTicks(uint32_t sec) {
    return (sec * 1000) / kSessionTickMs;
}
} // namespace detail

// ── Session events ─────────────────────────────────────────────────────

struct EvtWakeWord {};
struct EvtSessionStart {};
struct EvtSessionStop {};
struct EvtUiThinking {};       // server sent ui_state=thinking/speaking
struct EvtUiIdle {};           // server sent ui_state=idle
struct EvtSessionClosed {};
struct EvtEndOfResponse {};
struct EvtAudioResponseStarted {};
struct EvtResumeListening {};   // playback drained -> back to Recording for follow-up
struct EvtDownlinkStart {};     // core-initiated session for voice message (no mic)

// Tick-driven timeout events
struct EvtSilenceTimeout {};
struct EvtPlaybackTimeout {};
struct EvtPlaybackGap {};

// ── Session states ─────────────────────────────────────────────────────

struct SIdle;
struct SWaitSession;
struct SRecording;
struct SPlayback;
struct SFollowup;

struct SIdle        : embed::State<embed::On<EvtWakeWord, SWaitSession>,
                                   embed::On<EvtSessionStart, SRecording>,  // core may start without wake
                                   embed::On<EvtDownlinkStart, SPlayback>> {};
struct SWaitSession : embed::State<embed::On<EvtSessionStart, SRecording>,
                                   embed::On<EvtDownlinkStart, SPlayback>,
                                   embed::On<EvtSessionStop, SIdle>> {};
struct SRecording   : embed::State<embed::On<EvtUiThinking, SPlayback>,
                                   embed::On<EvtSilenceTimeout, SPlayback>,
                                   embed::On<EvtSessionStop, SIdle>,
                                   embed::On<EvtSessionClosed, SIdle>> {};
struct SPlayback    : embed::State<embed::On<EvtPlaybackTimeout, SIdle>,
                                   embed::On<EvtPlaybackGap, SIdle>,
                                   embed::On<EvtResumeListening, SRecording>,
                                   embed::On<EvtUiThinking, SPlayback>,  // repeated thinking - stay in Playback
                                   embed::On<EvtSessionStop, SIdle>,
                                   embed::On<EvtSessionClosed, SIdle>> {};
struct SFollowup    : embed::State<embed::On<EvtUiThinking, SPlayback>,  // user spoke during follow-up -> server responds
                                   embed::On<EvtResumeListening, SRecording>,
                                   embed::On<EvtSessionStop, SIdle>> {};

/// Session state machine for Cogitor voice conversation.
///
/// Uses embed::StateMachine for state tracking.
/// States: Idle -> WaitSession -> Recording -> Playback -> Followup -> Idle
///
/// Wires together:
///   • VoiceDetectionService - wake word + VAD + raw mic audio
///   • IotService            - MQTT events, RPC, attribute updates
///   • UdpAudioTransport     - bidirectional audio streaming
///   • AudioBusService       - speaker playback of response audio
///   • DisplayService        - visual state feedback
///
/// Mirrors the Python simulator's session.SessionManager.
class SessionManagerService
    : public embed::Service
    , public embed::StateMachine<SessionManagerService,
          SIdle, SWaitSession, SRecording, SPlayback, SFollowup>
{
public:
    SessionManagerService() = default;
    const char* serviceName() const override { return "SessionManager"; }

    void start() override;
    void stop() override;

    /// Called by StateMachine after every transition.
    void onStateChanged(const embed::TransitionTo<SWaitSession>&);
    void onStateChanged(const embed::TransitionTo<SRecording>&);
    void onStateChanged(const embed::TransitionTo<SPlayback>&);
    void onStateChanged(const embed::TransitionTo<SFollowup>&);
    void onStateChanged(const embed::TransitionTo<SIdle>&);
    void onStateChanged(const embed::Nothing&);

private:
    // ── Signal/Slot handlers ───────────────────────────────────────────

    Slot<WakeWordDetected>                   wakeWordSlot_{onWakeWord, this};
    Slot<VoiceActivityEvent>                 voiceActivitySlot_{onVoiceActivity, this};
    Slot<cogitor::iot::AttributeUpdate>      attrUpdateSlot_{onAttributeUpdate, this};

    static void onWakeWord(const WakeWordDetected& msg, void* ctx);
    static void onVoiceActivity(const VoiceActivityEvent& msg, void* ctx);
    static void onAttributeUpdate(const cogitor::iot::AttributeUpdate& msg, void* ctx);

    // ── Audio frame callback (from VoiceDetectionService feed task) ────

    static void onMicAudioFrame(const int16_t* samples, size_t count, void* ctx);

    // ── UDP response callback ──────────────────────────────────────────

    static void onResponseFrame(const uint8_t* payload, size_t len,
                                uint8_t flags, void* ctx);

    // ── RPC handler ────────────────────────────────────────────────────

    static void onSessionControlRpc(cogitor::iot::IotService& iot,
                                    std::string_view requestId,
                                    const cogitor::iot::RpcParams& params,
                                    void* ctx);

    /// Phase-1 pour stub - no GPIO; acknowledges tap/ml for dialog tools.
    static void onPourRpc(cogitor::iot::IotService& iot,
                          std::string_view requestId,
                          const cogitor::iot::RpcParams& params,
                          void* ctx);

    // ── Event handlers (side-effects + state dispatch) ─────────────────

    void handleWakeWord(const WakeWordDetected& msg);
    void maybeStartFromVad();
    void requestSessionFromIdle(const char* reason);
    void handleSessionStart(const cogitor::iot::RpcParams& params);
    void handleSessionStop(const cogitor::iot::RpcParams& params);
    void handleAttrUpdate(const char* json);

    /// Transition + cleanup (UDP, playback, pre-roll).
    /// @param force If true, skip the "let playback finish" check (used by playback task itself).
    void goIdle(bool force = false);

    // ── Display ────────────────────────────────────────────────────────

    void requestDisplayAsset(const char* asset);

    // ── Mic audio -> UDP forwarding ─────────────────────────────────────

    void processMicFrame(const int16_t* samples, size_t count);
    void sendMicFrame(const uint8_t* payload, size_t len, uint8_t flags);
    void pushPreroll(const int16_t* samples, size_t count);
    void clearPreroll();
    /// Queue buffered PCM as the first uplink. Caller holds prerollMux_.
    void flushPreroll();
    bool queueMicFrame(const uint8_t* pcm, uint8_t flags);

    // ── Tick / timeout handling ────────────────────────────────────────

    static void tickTimerEntry(void* arg);
    void tick();

    // ── Mic frame re-chunking constants ───────────────────────────────

    static constexpr size_t kUdpFrameSamples = 960;  // 60ms @ 16kHz (matches xiaozhi + server)
    static constexpr size_t kUdpFrameBytes   = kUdpFrameSamples * 2;

    // ── OPUS codec tasks (separate encode + decode) ───────────────────

    // 32 × 60 ms ≈ 1.9 s, enough to queue the pre-roll burst plus live frames.
    static constexpr size_t kEncodePoolSize    = 32;
    static constexpr size_t kEncodeTaskStack   = 28000;  // encode (SILK path) is stack-heavy
    // Decode-only task - far lighter than encode (xiaozhi runs BOTH directions
    // in one 24KB task). 16KB leaves headroom while fitting the largest
    // internal-RAM block alongside esp-sr (~19KB largest block at boot).
    static constexpr size_t kPlaybackTaskStack = 16384;

    void startEncodeTask();
    void stopEncodeTask();
    static void encodeTaskEntry(void* arg);
    void encodeLoop();

    void startPlaybackTask();
    void stopPlaybackTask();
    static void playbackTaskEntry(void* arg);
    void playbackLoop();

    // ── Services (resolved in start()) ─────────────────────────────────

    cogitor::iot::IotService*  iot_       = nullptr;
    VoiceDetectionService*     voice_     = nullptr;
    display::DisplayService*   display_   = nullptr;
    AudioBusService*           audioBus_  = nullptr;

    // ── Owned transport ────────────────────────────────────────────────

    UdpAudioTransport udp_;
    OpusCodec         opus_;

    // ── State ──────────────────────────────────────────────────────────

    portMUX_TYPE lock_ = portMUX_INITIALIZER_UNLOCKED;

    // Session params (from RPC start)
    uint32_t udpSessionId_ = 0;
    char     sessionId_[64]{};

    // VAD tracking
    bool     isSpeaking_       = false;
    uint32_t lastSpeechTick_   = 0;
    uint32_t silenceTicks_     = 0;
    bool     endOfSpeechSent_  = false;  ///< true once END_OF_SPEECH flag sent for current silence period
    bool     wasSpeaking_      = false;  ///< previous isSpeaking_ state for edge detection
    uint32_t trailingFrames_   = 0;      ///< frames to send after speech ends (natural cutoff)
    /// After queueing EOS, wait N ticks before Recording->Playback so encode
    /// task can UDP-send the flag (immediate transition used to drain it).
    uint32_t eosFlushWait_     = 0;
    // Tick period = 20 ms. Values from Kconfig (ms/sec) via detail::*.
    static constexpr uint32_t kEosFlushTicks =
        detail::msToTicks(CONFIG_BAR_FACE_EOS_FLUSH_MS);
    bool     sessionRequestPending_ = false; ///< Idle->WaitSession request in flight
    uint32_t idleEnterTick_    = 0;      ///< tickCount_ when entered Idle (VAD cool-down)
    static constexpr uint32_t kVadStartCooldownTicks =
        detail::msToTicks(CONFIG_BAR_FACE_VAD_START_COOLDOWN_MS);
    /// After VAD->WaitSession, speech may already be over - still uplink briefly.
    /// Decremented in tick() (20ms), not in mic callback.
    uint32_t forceCaptureTicks_ = 0;
    static constexpr uint32_t kForceCaptureTicks =
        detail::msToTicks(CONFIG_BAR_FACE_FORCE_CAPTURE_MS);
    /// True once VAD reported speech during this Recording (not just force window).
    bool     hadRealSpeech_ = false;
    /// Ticks spent with isSpeaking_ true this take - gate short noise EOS.
    uint32_t speechTicks_ = 0;
    static constexpr uint32_t kMinSpeechTicksForEos =
        detail::msToTicks(CONFIG_BAR_FACE_MIN_SPEECH_MS_FOR_EOS);
    static constexpr uint32_t kSilenceBeforeEosTicks =
        detail::msToTicks(CONFIG_BAR_FACE_SILENCE_BEFORE_EOS_MS);
    static constexpr uint32_t kTrailingFrames =
        CONFIG_BAR_FACE_TRAILING_FRAMES;
    static constexpr uint32_t kShortNoiseAbandonTicks =
        detail::msToTicks(CONFIG_BAR_FACE_SHORT_NOISE_ABANDON_MS);
    static constexpr uint32_t kWaitSessionTicks =
        detail::secToTicks(CONFIG_BAR_FACE_WAIT_SESSION_SEC);
    static constexpr uint32_t kFollowUpSilenceTicks =
        detail::secToTicks(CONFIG_BAR_FACE_FOLLOWUP_SILENCE_SEC);
    static constexpr uint32_t kPlaybackTimeoutTicks =
        detail::secToTicks(CONFIG_BAR_FACE_PLAYBACK_TIMEOUT_SEC);
    static constexpr uint32_t kPlaybackGapTicks =
        detail::secToTicks(CONFIG_BAR_FACE_PLAYBACK_GAP_SEC);
    static constexpr uint32_t kFollowupTimeoutTicks =
        detail::secToTicks(CONFIG_BAR_FACE_FOLLOWUP_TIMEOUT_SEC);
    // NOTE: speaker->mic feedback prevention is now handled by
    // VoiceDetectionService::EnableVoiceProcessing(false) during Playback state.

    // Recording tracking
    uint32_t recordingTicks_   = 0;
    volatile uint32_t recordingSessionToken_ = 0;  ///< incremented on each SRecording entry; tick() checks to detect stale state
    bool     followUpRecording_ = false;  ///< true when Recording re-entered after Playback (30s listen window)

    // Playback tracking
    uint32_t playbackTicks_    = 0;
    bool     responseAudioStarted_ = false;
    uint32_t responseFrames_   = 0;
    uint32_t lastAudioTick_    = 0;

    // Followup tracking
    uint32_t followupTicks_    = 0;

    // Wait session tracking
    uint32_t waitTicks_        = 0;

    // Tick counter (incremented every 20ms by tick timer)
    volatile uint32_t tickCount_ = 0;

    // ── OPUS codec task state ─────────────────────────────────────────

    uint8_t* encodePool_       = nullptr;  ///< kEncodePoolSize × kUdpFrameBytes
    embed::Queue encodeFreeQ_;             ///< available pool buffers
    embed::Queue encodePendQ_;             ///< frames to encode
    embed::Task  encodeTask_;              ///< OPUS encode task
    embed::Task  playbackTask_;            ///< OPUS decode + playback task

    // ── Speaker playback queue (replaces ring buffer) ──────────────────

    static constexpr size_t kPlayPoolSize  = 64;    ///< max buffered playback frames
    static constexpr size_t kPlayBufSize   = 1280;  ///< [u16 len]+Opus (bar-core can exceed 510 B)

    uint8_t*     playPool_ = nullptr;  ///< kPlayPoolSize × kPlayBufSize
    embed::Queue playFreeQ_;           ///< available pool buffers (holds uint8_t*)
    embed::Queue playPendQ_;           ///< frames to decode (holds uint8_t*)
    volatile bool playbackRunning_ = false;
    volatile bool endOfResponseReceived_ = false;
    volatile bool pendingStop_ = false;  ///< set by goIdle() during Playback - playback task transitions when queue drained

    // ── Tick timer ─────────────────────────────────────────────────────

    esp_timer_handle_t tickTimer_ = nullptr;

    // ── Display task (SPI transfers require task context) ─────────────
    embed::Task  displayTask_;
    volatile bool displayTaskRunning_ = false;
    volatile const char* pendingAsset_ = nullptr;

    static void displayTaskEntry(void* arg);
    void displayTaskLoop();

    // ── Mic frame re-chunking buffer (heap-allocated) ─────────────────

    uint8_t* micAccum_    = nullptr;
    size_t   micAccumLen_ = 0;

    // ── Pre-roll ring (PSRAM). Written by the mic callback, flushed on Recording.
    static constexpr size_t kPrerollSamples =
        (static_cast<size_t>(CONFIG_BAR_FACE_PREROLL_MS) * 16000u) / 1000u;
    int16_t* prerollBuf_     = nullptr;
    size_t   prerollWrite_   = 0;
    size_t   prerollCount_   = 0;
    SemaphoreHandle_t prerollMux_ = nullptr;
    volatile bool prerollFlushed_ = false; ///< false until first Recording uplink is queued
    bool     sosPending_     = false;      ///< START_OF_SPEECH still owed on the next real frame
    uint32_t prerollSpeechTicks_ = 0;      ///< VAD speech ticks while WaitSession, copied into speechTicks_

    // ── Encode/Decode diagnostics ─────────────────────────────────────

    uint32_t micFramesQueued_ = 0;   ///< frames queued to encode task
    uint32_t micFramesSent_   = 0;   ///< frames actually encoded & sent via UDP

    // Playback diagnostics (updated by playbackLoop, logged on state transitions)
    volatile uint32_t decodeCount_    = 0;
    volatile uint32_t decodeErrors_   = 0;
    volatile uint32_t playCount_      = 0;
    volatile uint32_t playErrors_     = 0;
    volatile uint32_t ringBufDrops_   = 0;  ///< frames dropped because ring buffer was full
    volatile uint32_t ringBufWrites_  = 0;  ///< frames successfully written to ring buffer
};

} // namespace embed::audio
