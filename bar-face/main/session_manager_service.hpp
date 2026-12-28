#pragma once

/// Session state machine for the Cogitor voice conversation, on cogitor-iot-sdk.
///
/// States: Idle -> WaitSession -> Recording -> Playback -> Followup -> Idle.
///
/// Threading changed with the SDK. Wake-word and VAD messages arrive on the Loop
/// through `bar::LoopChannel`, RPC and attribute callbacks arrive on the Loop from
/// `IotService::poll()`, and the 20 ms tick is a Loop timer - so the state machine is
/// driven from one thread. Three callbacks still cross threads, exactly as they did
/// before: the AFE PCM frame (fetch task), the downlink audio frame (UDP receive
/// task), and the playback task, which finishes its own transition when the queue
/// drains. The first two touch only the pool queues and the mutex-guarded pre-roll
/// ring; the playback task goes through `goIdle(true)`, which keeps the same
/// queue-and-atomic protocol the embed-framework version used.
///
/// The old display task is gone: `bar::display::FaceDisplay` is mutex-guarded and
/// the panel transfer is fast enough to do inline on the Loop.

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <span>
#include <string_view>

#include "sdkconfig.h"

#include "cogitor/app/service.hpp"
#include "cogitor/core/function_ref.hpp"
#include "cogitor/core/json.hpp"
#include "cogitor/core/loop.hpp"
#include "cogitor/core/state_machine.hpp"
#include "cogitor/iot/session.hpp"

#include "audio_bus/audio_bus_service.hpp"
#include "bar_display/face_display.hpp"
#include "bar_support/channel.hpp"
#include "bar_support/mem.hpp"
#include "bar_support/rtos.hpp"
#include "opus_codec.hpp"
#include "udp_audio/udp_audio_transport.hpp"
#include "voice_detection/voice_detection_service.hpp"

// Fallbacks for a voice-less / older sdkconfig without these symbols.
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

namespace bar::audio {

namespace detail {
constexpr uint32_t kSessionTickMs = 20;
constexpr uint32_t msToTicks(uint32_t ms)
{
    return (ms + kSessionTickMs - 1) / kSessionTickMs;
}
constexpr uint32_t secToTicks(uint32_t sec)
{
    return (sec * 1000) / kSessionTickMs;
}
} // namespace detail

// ── Session events ─────────────────────────────────────────────────────

struct EvtWakeWord {};
struct EvtSessionStart {};
struct EvtSessionStop {};
struct EvtUiThinking {};      ///< server sent ui_state=thinking/speaking
struct EvtUiIdle {};          ///< server sent ui_state=idle
struct EvtSessionClosed {};
struct EvtEndOfResponse {};
struct EvtAudioResponseStarted {};
struct EvtResumeListening {}; ///< playback drained -> back to Recording for follow-up
struct EvtDownlinkStart {};   ///< core-initiated session for a voice message (no mic)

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

struct SIdle : cogitor::State<cogitor::On<EvtWakeWord, SWaitSession>,
                              cogitor::On<EvtSessionStart, SRecording>,
                              cogitor::On<EvtDownlinkStart, SPlayback>> {
};
struct SWaitSession : cogitor::State<cogitor::On<EvtSessionStart, SRecording>,
                                     cogitor::On<EvtDownlinkStart, SPlayback>,
                                     cogitor::On<EvtSessionStop, SIdle>> {
};
struct SRecording : cogitor::State<cogitor::On<EvtUiThinking, SPlayback>,
                                   cogitor::On<EvtSilenceTimeout, SPlayback>,
                                   cogitor::On<EvtSessionStop, SIdle>,
                                   cogitor::On<EvtSessionClosed, SIdle>> {
};
struct SPlayback : cogitor::State<cogitor::On<EvtPlaybackTimeout, SIdle>,
                                  cogitor::On<EvtPlaybackGap, SIdle>,
                                  cogitor::On<EvtResumeListening, SRecording>,
                                  cogitor::On<EvtUiThinking, SPlayback>,
                                  cogitor::On<EvtSessionStop, SIdle>,
                                  cogitor::On<EvtSessionClosed, SIdle>> {
};
struct SFollowup : cogitor::State<cogitor::On<EvtUiThinking, SPlayback>,
                                  cogitor::On<EvtResumeListening, SRecording>,
                                  cogitor::On<EvtSessionStop, SIdle>> {
};

/// Frame handed to the encode task: a pool buffer plus the UDP flags for it.
struct EncodeFrameMsg {
    uint8_t* buf = nullptr;
    uint8_t flags = 0;
};
static_assert(std::is_trivially_copyable_v<EncodeFrameMsg>);

class SessionManagerService final
    : public cogitor::app::Service
    , public cogitor::StateMachine<SessionManagerService, SIdle, SWaitSession, SRecording,
                                   SPlayback, SFollowup>
{
public:
    SessionManagerService(cogitor::Loop& loop, cogitor::iot::Session& session,
                          VoiceDetectionService& voice, AudioBusService& audioBus,
                          bar::display::FaceDisplay& face) noexcept
        : loop_(loop), session_(session), voice_(voice), audioBus_(audioBus), face_(face)
    {}

    const char* name() const noexcept override { return "SessionManager"; }

    /// Pool and queue allocation only, so a failed alloc cannot leave a half-run
    /// state machine behind.
    bool init() noexcept override;
    /// Channel subscriptions, RPC registration, tasks and the tick timer.
    bool start() noexcept override;
    void stop() noexcept override;

    /// Called by StateMachine after every transition.
    void onStateChanged(const cogitor::TransitionTo<SWaitSession>&);
    void onStateChanged(const cogitor::TransitionTo<SRecording>&);
    void onStateChanged(const cogitor::TransitionTo<SPlayback>&);
    void onStateChanged(const cogitor::TransitionTo<SFollowup>&);
    void onStateChanged(const cogitor::TransitionTo<SIdle>&);
    void onStateChanged(const cogitor::Nothing&);

private:
    // ── Loop-thread handlers ───────────────────────────────────────────

    static void onWakeWord(const WakeWordDetected& msg, void* ctx) noexcept;
    static void onVoiceActivity(const VoiceActivityEvent& msg, void* ctx) noexcept;
    void onAttributeUpdate(std::string_view json) noexcept;

    int onSessionControl(std::string_view params_json, cogitor::JsonWriter& resp) noexcept;
    /// Phase-1 pour stub - no GPIO; acknowledges tap/ml for dialog tools.
    int onPour(std::string_view params_json, cogitor::JsonWriter& resp) noexcept;

    // ── Cross-thread callbacks ─────────────────────────────────────────

    /// AFE PCM, fetch task context.
    static void onMicAudioFrame(std::span<const int16_t> samples, void* ctx);
    /// Downlink audio, UDP receive task context.
    static void onResponseFrame(std::span<const uint8_t> payload, uint8_t flags, void* ctx);

    // ── Event handlers (side-effects + state dispatch) ─────────────────

    void handleWakeWord(const WakeWordDetected& msg) noexcept;
    void maybeStartFromVad() noexcept;
    void requestSessionFromIdle(const char* reason) noexcept;
    /// `action` is the RPC parameter; params_json is parsed for session fields.
    void handleSessionStart(std::string_view params_json) noexcept;
    void handleSessionStop(std::string_view params_json) noexcept;
    void handleAttrUpdate(std::string_view json) noexcept;

    /// Transition + cleanup (UDP, playback, pre-roll).
    /// @param force skip the "let playback finish" check (used by the playback task)
    void goIdle(bool force = false) noexcept;
    void goIdleAfterPlayback() noexcept { goIdle(true); }

    /// Draw the face inline on the Loop (FaceDisplay is mutex-guarded; the old
    /// display worker task is gone).
    void requestDisplayAsset(const char* asset) noexcept;

    // ── Mic audio -> UDP forwarding ────────────────────────────────────

    void processMicFrame(std::span<const int16_t> samples);
    void sendMicFrame(std::span<const uint8_t> payload, uint8_t flags);
    void pushPreroll(std::span<const int16_t> samples);
    void clearPreroll();
    /// Queue buffered PCM as the first uplink. Caller holds prerollMux_.
    void flushPreroll();
    bool queueMicFrame(const uint8_t* pcm, uint8_t flags);

    // ── Tick / timeout handling ────────────────────────────────────────

    void tick() noexcept;

    // ── Mic frame re-chunking constants ────────────────────────────────

    static constexpr size_t kUdpFrameSamples = 960;  ///< 60 ms @ 16 kHz
    static constexpr size_t kUdpFrameBytes = kUdpFrameSamples * 2;

    // 32 x 60 ms is ~1.9 s, enough for the pre-roll burst plus live frames.
    static constexpr size_t kEncodePoolSize = 32;
    /// Opus encode (SILK path) is stack-heavy; 28 KB does not fit internal RAM.
    static constexpr size_t kEncodeTaskStack = 28000;
    /// Decode is far lighter than encode; 16 KB fits next to esp-sr's models.
    static constexpr size_t kPlaybackTaskStack = 16384;

    void startEncodeTask();
    void stopEncodeTask();
    static void encodeTaskEntry(void* arg);
    void encodeLoop();

    void startPlaybackTask();
    void stopPlaybackTask();
    static void playbackTaskEntry(void* arg);
    void playbackLoop();

    // ── Dependencies (not owned) ───────────────────────────────────────

    cogitor::Loop& loop_;
    cogitor::iot::Session& session_;
    VoiceDetectionService& voice_;
    AudioBusService& audioBus_;
    bar::display::FaceDisplay& face_;

    // ── Owned transport ────────────────────────────────────────────────

    UdpAudioTransport udp_;
    OpusCodec opus_;

    // ── Session params (from the RPC start) ────────────────────────────

    uint32_t udpSessionId_ = 0;
    char sessionId_[64]{};

    // ── VAD tracking ───────────────────────────────────────────────────

    bool isSpeaking_ = false;
    uint32_t lastSpeechTick_ = 0;
    uint32_t silenceTicks_ = 0;
    bool endOfSpeechSent_ = false;   ///< END_OF_SPEECH flag already sent this silence
    bool wasSpeaking_ = false;       ///< previous isSpeaking_ for edge detection
    uint32_t trailingFrames_ = 0;    ///< frames still to send after speech ends
    /// After queueing EOS, wait a few ticks so the encode task can push the flag
    /// before Recording -> Playback drains the queue behind it.
    uint32_t eosFlushWait_ = 0;
    bool sessionRequestPending_ = false; ///< Idle -> WaitSession request in flight
    uint32_t idleEnterTick_ = 0;         ///< tickCount_ at Idle entry (VAD cool-down)
    /// After VAD -> WaitSession the speech may already be over; still uplink a bit.
    uint32_t forceCaptureTicks_ = 0;
    bool hadRealSpeech_ = false;         ///< VAD reported real speech this take
    uint32_t speechTicks_ = 0;           ///< ticks with isSpeaking_ set, gates short EOS
    uint32_t prerollSpeechTicks_ = 0;    ///< speech ticks during WaitSession

    static constexpr uint32_t kEosFlushTicks = detail::msToTicks(CONFIG_BAR_FACE_EOS_FLUSH_MS);
    static constexpr uint32_t kVadStartCooldownTicks =
        detail::msToTicks(CONFIG_BAR_FACE_VAD_START_COOLDOWN_MS);
    static constexpr uint32_t kForceCaptureTicks = detail::msToTicks(CONFIG_BAR_FACE_FORCE_CAPTURE_MS);
    static constexpr uint32_t kMinSpeechTicksForEos =
        detail::msToTicks(CONFIG_BAR_FACE_MIN_SPEECH_MS_FOR_EOS);
    static constexpr uint32_t kSilenceBeforeEosTicks =
        detail::msToTicks(CONFIG_BAR_FACE_SILENCE_BEFORE_EOS_MS);
    static constexpr uint32_t kTrailingFrames = CONFIG_BAR_FACE_TRAILING_FRAMES;
    static constexpr uint32_t kShortNoiseAbandonTicks =
        detail::msToTicks(CONFIG_BAR_FACE_SHORT_NOISE_ABANDON_MS);
    static constexpr uint32_t kWaitSessionTicks = detail::secToTicks(CONFIG_BAR_FACE_WAIT_SESSION_SEC);
    static constexpr uint32_t kFollowUpSilenceTicks =
        detail::secToTicks(CONFIG_BAR_FACE_FOLLOWUP_SILENCE_SEC);
    static constexpr uint32_t kPlaybackTimeoutTicks =
        detail::secToTicks(CONFIG_BAR_FACE_PLAYBACK_TIMEOUT_SEC);
    static constexpr uint32_t kPlaybackGapTicks = detail::secToTicks(CONFIG_BAR_FACE_PLAYBACK_GAP_SEC);
    static constexpr uint32_t kFollowupTimeoutTicks =
        detail::secToTicks(CONFIG_BAR_FACE_FOLLOWUP_TIMEOUT_SEC);

    // ── Recording / playback / wait tracking ───────────────────────────

    uint32_t recordingTicks_ = 0;
    uint32_t recordingSessionToken_ = 0;  ///< bumped on SRecording entry, tick() checks it
    bool followUpRecording_ = false;      ///< Recording re-entered after Playback
    uint32_t playbackTicks_ = 0;
    bool responseAudioStarted_ = false;
    uint32_t responseFrames_ = 0;
    uint32_t lastAudioTick_ = 0;
    uint32_t followupTicks_ = 0;
    uint32_t waitTicks_ = 0;
    uint32_t tickCount_ = 0;

    // ── OPUS encode pool ───────────────────────────────────────────────

    bar::Bytes encodePool_;                            ///< kEncodePoolSize x kUdpFrameBytes
    bar::Queue<uint8_t*> encodeFreeQ_;                 ///< available pool buffers
    bar::Queue<EncodeFrameMsg> encodePendQ_;           ///< frames to encode
    bar::Task encodeTask_;
    bar::Task playbackTask_;

    // ── Speaker playback queue ─────────────────────────────────────────

    static constexpr size_t kPlayPoolSize = 64;   ///< max buffered playback frames
    static constexpr size_t kPlayBufSize = 1280;  ///< [u16 len] + Opus (may exceed 510 B)

    bar::Bytes playPool_;             ///< kPlayPoolSize x kPlayBufSize
    bar::Queue<uint8_t*> playFreeQ_;  ///< available pool buffers
    bar::Queue<uint8_t*> playPendQ_;  ///< frames to decode
    std::atomic<bool> playbackRunning_{false};
    std::atomic<bool> endOfResponseReceived_{false};
    /// Set by goIdle() during Playback; the playback task finishes the transition.
    std::atomic<bool> pendingStop_{false};

    // ── Mic frame re-chunking + pre-roll ───────────────────────────────

    bar::Bytes micAccum_;
    size_t micAccumLen_ = 0;

    static constexpr size_t kPrerollSamples =
        (static_cast<size_t>(CONFIG_BAR_FACE_PREROLL_MS) * 16000u) / 1000u;
    bar::Bytes prerollStore_;
    int16_t* prerollBuf_ = nullptr;  ///< view into prerollStore_
    size_t prerollWrite_ = 0;
    size_t prerollCount_ = 0;
    bar::Mutex prerollMux_;
    std::atomic<bool> prerollFlushed_{false};
    bool sosPending_ = false;        ///< START_OF_SPEECH still owed on the next frame
    /// Voice pipeline resources are live. false means the pools, the UDP socket or
    /// the codec could not be created, and start() left the state machine in Idle —
    /// the rest of the device still runs.
    bool voiceUp_ = false;

    // ── Diagnostics ────────────────────────────────────────────────────

    uint32_t micFramesQueued_ = 0;
    uint32_t micFramesSent_ = 0;
    volatile uint32_t decodeCount_ = 0;
    volatile uint32_t decodeErrors_ = 0;
    volatile uint32_t playCount_ = 0;
    volatile uint32_t playErrors_ = 0;
    volatile uint32_t playQueueDrops_ = 0;
    volatile uint32_t playQueueWrites_ = 0;

    cogitor::TimerId tickTimerId_ = 0;
};

} // namespace bar::audio
