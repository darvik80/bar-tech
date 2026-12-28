#include "session_manager_service.hpp"

#include "esp_log.h"
#include "esp_heap_caps.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/queue.h"
#include "cJSON.h"
#include "sdkconfig.h"

#include <array>
#include <cstring>
#include <cstdio>
#include <new>
#include <span>
#include <variant>

#include "cogitor/core/function_ref.hpp"
#include "cogitor/core/json.hpp"

static constexpr char TAG[] = "session";

// ── MQTT attribute JSON keys ──────────────────────────────────────────
static constexpr char kKeySessionStatus[] = "session_status";
static constexpr char kKeyUiState[]       = "ui_state";
static constexpr char kKeyUiText[]        = "ui_text";
static constexpr char kKeySessionId[]     = "session_id";

// ── UI state / session status protocol constants ──────────────────────
static constexpr char kUiStateThinking[]  = "thinking";
static constexpr char kUiStateSpeaking[]  = "speaking";
static constexpr char kUiStateIdle[]      = "idle";
static constexpr char kSessStatusClosed[] = "closed";

#if defined(CONFIG_BAR_FACE_PROFILE_CAT)
static constexpr char kFaceIdle[]     = "cat-idle";
static constexpr char kFaceListen[]   = "cat-listen";
static constexpr char kFaceThinking[] = "cat-thinking";
static constexpr char kFaceSpeaking[] = "cat-speaking";
#else
static constexpr char kFaceIdle[]     = "barmen-idle";
static constexpr char kFaceListen[]   = "barmen-listen";
static constexpr char kFaceThinking[] = "barmen-thinking";
static constexpr char kFaceSpeaking[] = "barmen-speaking";
#endif

namespace bar::audio {

namespace {

/// Top-level string field of a params object, NUL-terminated in `out`. A missing,
/// non-string or over-long value leaves `out` empty, like the old getString.
void readField(const cogitor::JsonReader& reader, std::string_view key, char* out, size_t cap)
{
    std::string_view raw;
    std::string_view value;
    if (reader.find(key, raw) &&
        cogitor::JsonReader::as_string(raw, std::span<char>(out, cap), value) &&
        value.size() < cap) {
        out[value.size()] = '\0';
    } else {
        out[0] = '\0';
    }
}

int64_t readInt(const cogitor::JsonReader& reader, std::string_view key)
{
    std::string_view raw;
    int64_t value = 0;
    if (reader.find(key, raw)) {
        (void)cogitor::JsonReader::as_i64(raw, value);
    }
    return value;
}

} // namespace

// ── onStateChanged - the panel draw is inline, FaceDisplay is mutex-guarded ──

void SessionManagerService::onStateChanged(const cogitor::TransitionTo<SWaitSession>&) {
    ESP_LOGI(TAG, "state: -> WaitSession (waiting for RPC cogitor.session.control, timeout 5s)");
    waitTicks_ = 0;
    prerollFlushed_ = false;
    prerollSpeechTicks_ = 0;
    requestDisplayAsset(kFaceListen);
}

void SessionManagerService::onStateChanged(const cogitor::TransitionTo<SRecording>&) {
    // followUpRecording_ is set explicitly by the code paths that trigger
    // the Playback->Recording transition (EvtResumeListening handler below).
    // Do NOT detect it here from sessionId_/udpSessionId_ - those are set
    // by handleSessionStart() BEFORE the state transition, so the first
    // session would also look like follow-up.

    // Reset ALL recording state BEFORE any branching.
    // tick() runs on esp_timer task (core 0) and reads these variables
    // concurrently - they must be reset before the state is visible as SRecording.
    // recordingSessionToken_ is incremented FIRST so that any in-flight tick()
    // that reads the new state but old token will be detected as stale.
    recordingSessionToken_++;
    recordingTicks_    = 0;
    silenceTicks_      = 0;
    isSpeaking_        = false;
    endOfSpeechSent_   = false;
    wasSpeaking_       = false;
    trailingFrames_    = 0;
    forceCaptureTicks_ = 0;
    hadRealSpeech_     = false;
    speechTicks_       = 0;
    eosFlushWait_      = 0;
    micAccumLen_       = 0;

    // Re-enable voice processing (was disabled during Playback for speaker isolation)
    voice_.EnableVoiceProcessing(true);
    voice_.EnableWakeWordDetection(false);  // no wake word during active session

    // Drain stale playback queue - late TTS frames from previous response
    // may still arrive via UDP. If not drained, they block goIdle() in the
    // safety timeout (playback task is stopped, nobody consumes the queue).
    if (playPendQ_ && playFreeQ_) {
        uint8_t* item;
        uint32_t drained = 0;
        while (xQueueReceive(playPendQ_.get(), &item, 0) == pdTRUE) {
            xQueueSend(playFreeQ_.get(), &item, 0);
            drained++;
        }
        if (drained > 0) {
            ESP_LOGI(TAG, "drained %u stale frames from playback queue", drained);
        }
    }

    if (followUpRecording_) {
        // Follow-up: playback task already stopped (drained queue in playbackLoop).
        // Reset flag to ensure clean state.
        playbackRunning_ = false;
        {
            bar::LockGuard lock(prerollMux_);
            clearPreroll();
            prerollFlushed_ = true;
            sosPending_ = false;
        }
        ESP_LOGI(TAG, "state: -> Recording (follow-up listening, 30s window)");
    } else {
        ESP_LOGI(TAG, "state: -> Recording");
        micFramesQueued_ = 0;
        micFramesSent_   = 0;
        // VAD may already be silent (or still stuck high) after WaitSession -
        // arm forced capture. Sync wasSpeaking_ so we do NOT treat entry as a
        // rising edge (that used to clear forceCaptureTicks_ immediately).
        forceCaptureTicks_ = kForceCaptureTicks;
        wasSpeaking_ = isSpeaking_;
        // Speech that happened during WaitSession still counts, otherwise a
        // word that ended before the RPC is abandoned as "no speech".
        if (prerollSpeechTicks_ > 0) {
            hadRealSpeech_ = true;
            speechTicks_ = prerollSpeechTicks_;
        }
        // First uplink is the pre-roll (onset + WaitSession gap), not a silent frame.
        {
            bar::LockGuard lock(prerollMux_);
            sosPending_ = true;
            flushPreroll();
            prerollFlushed_ = true;
        }
        ESP_LOGI(TAG, "START_OF_SPEECH armed on pre-roll (force=%u ticks, speaking=%d)",
                 kForceCaptureTicks, (int)isSpeaking_);
    }
    // Listening face while mic is open (wake already set listen in WaitSession;
    // re-assert here so follow-up / attrs cannot leave wrong face).
    requestDisplayAsset(kFaceListen);
}

void SessionManagerService::onStateChanged(const cogitor::TransitionTo<SPlayback>&) {
    // EvtUiThinking while already playing must not re-drain playPendQ_ / reset gap.
    if (playbackRunning_) {
        // Listen path arms playback during Recording. Still reset the
        // Playback timeout counters when the state machine actually enters.
        playbackTicks_ = 0;
        lastAudioTick_ = tickCount_;
        responseAudioStarted_ = false;
        ESP_LOGI(TAG, "Playback re-entry (ui) - no-op, skip drain");
        return;
    }

    // Reset ALL playback state FIRST - tick() reads these concurrently on esp_timer task.
    playbackTicks_       = 0;
    responseFrames_      = 0;
    responseAudioStarted_ = false;
    lastAudioTick_       = tickCount_;
    endOfResponseReceived_ = false;
    pendingStop_         = false;
    playbackRunning_     = true;  // ensure playback task starts consuming frames
    decodeCount_         = 0;
    decodeErrors_        = 0;
    playCount_           = 0;
    playErrors_          = 0;
    playQueueDrops_        = 0;
    playQueueWrites_       = 0;

    ESP_LOGI(TAG, "state: -> Playback (encode stats: queued=%u sent=%u playQ=%p)",
             micFramesQueued_, micFramesSent_, playPendQ_.get());

    {
        bar::LockGuard lock(prerollMux_);
        clearPreroll();
        prerollFlushed_ = false;
    }

    // Disable voice processing during TTS playback (xiaozhi-style).
    // Prevents speaker -> mic feedback from triggering false VAD/speech detection.
    // Feed task keeps reading I2S (hardware stays happy) but no audio callback or VAD events.
    // Wake word detection is also gated by voiceProcessingEnabled_ in fetch task,
    // so no need to enable it separately here.
    voice_.EnableVoiceProcessing(false);

    // Drain leftover encode queue - stop sending mic frames immediately.
    // The encode task may have queued frames from before the state transition;
    // returning them to the free pool prevents stale audio from reaching the server.
    if (encodePendQ_) {
        EncodeFrameMsg drain;
        uint32_t drained = 0;
        while (xQueueReceive(encodePendQ_.get(), &drain, 0) == pdTRUE) {
            if (drain.buf) xQueueSend(encodeFreeQ_.get(), &drain.buf, 0);
            drained++;
        }
        if (drained > 0) {
            ESP_LOGI(TAG, "drained %u leftover frames from encode queue", drained);
        }
    }
    micAccumLen_ = 0;  // discard partial accumulation

    // Drain leftover data from PREVIOUS session's playback queue
    // (goIdle() no longer drains - playback task finishes frames naturally)
    if (playPendQ_ && playFreeQ_) {
        uint8_t* item;
        uint32_t drained = 0;
        while (xQueueReceive(playPendQ_.get(), &item, 0) == pdTRUE) {
            xQueueSend(playFreeQ_.get(), &item, 0);
            drained++;
        }
        if (drained > 0) {
            ESP_LOGI(TAG, "drained %u leftover frames from playback queue", drained);
        }
    }

    requestDisplayAsset(kFaceThinking);
}

void SessionManagerService::onStateChanged(const cogitor::TransitionTo<SFollowup>&) {
    ESP_LOGI(TAG, "state: -> Followup (decode stats: decoded=%u errors=%u played=%u play_errors=%u playq_drops=%u)",
             decodeCount_, decodeErrors_, playCount_, playErrors_, playQueueDrops_);
    followupTicks_ = 0;
    // NOTE: Do NOT set playbackRunning_ = false here!
    // The playback task may still have frames in the queue. Let it finish
    // naturally - it will fire EvtResumeListening to return to Recording.
    // Stay on listen - waiting for next utterance, not session end.
    requestDisplayAsset(kFaceListen);
}

void SessionManagerService::onStateChanged(const cogitor::TransitionTo<SIdle>&) {
    ESP_LOGI(TAG, "state: -> Idle (decode=%u errors=%u played=%u play_err=%u playq_writes=%u playq_drops=%u rx_frames=%u)",
             decodeCount_, decodeErrors_, playCount_, playErrors_, playQueueWrites_, playQueueDrops_, responseFrames_);
    playbackRunning_ = false;  // ensure playback task goes idle
    followUpRecording_ = false;
    sessionRequestPending_ = false;
    prerollFlushed_ = false;
    idleEnterTick_ = tickCount_;
    // Re-enable voice processing; wake-word engine optional (VAD starts sessions).
    voice_.EnableVoiceProcessing(true);
    voice_.EnableWakeWordDetection(false);
    requestDisplayAsset(kFaceIdle);
}

void SessionManagerService::onStateChanged(const cogitor::Nothing&) {
    // No transition - nothing to do
}

// ── init / start / stop ────────────────────────────────────────────────

// Pools and queues first: a board that is short on memory still boots, it just
// has no voice. init() returning true with voiceUp_ false is the degraded path.
bool SessionManagerService::init() noexcept {
    // Playback queue + buffer pool (replaces ring buffer - FreeRTOS queues
    // are reliable across cores, unlike ring buffers in PSRAM).
    playPool_ = bar::Bytes::calloc(kPlayPoolSize * kPlayBufSize);
    playFreeQ_ = bar::Queue<uint8_t*>::create(kPlayPoolSize);
    playPendQ_ = bar::Queue<uint8_t*>::create(kPlayPoolSize);
    micAccum_ = bar::Bytes::calloc(kUdpFrameBytes);
    prerollStore_ = bar::Bytes::calloc(kPrerollSamples * sizeof(int16_t));
    prerollBuf_ = reinterpret_cast<int16_t*>(prerollStore_.data);
    encodePool_ = bar::Bytes::calloc(kEncodePoolSize * kUdpFrameBytes);
    encodeFreeQ_ = bar::Queue<uint8_t*>::create(kEncodePoolSize);
    encodePendQ_ = bar::Queue<EncodeFrameMsg>::create(kEncodePoolSize);

    if (!playPool_ || !playFreeQ_ || !playPendQ_ || !micAccum_ || !prerollBuf_ ||
        !static_cast<bool>(prerollMux_) || !encodePool_ || !encodeFreeQ_ ||
        !encodePendQ_) {
        ESP_LOGE(TAG, "session buffers unavailable (play pool=%p enc pool=%p) - voice disabled",
                 playPool_.data, encodePool_.data);
        return true;
    }

    // Pre-populate the free queues with all pool slots.
    for (size_t i = 0; i < kPlayPoolSize; ++i) {
        uint8_t* slot = playPool_.data + i * kPlayBufSize;
        xQueueSend(playFreeQ_.get(), &slot, 0);
    }
    for (size_t i = 0; i < kEncodePoolSize; ++i) {
        uint8_t* slot = encodePool_.data + i * kUdpFrameBytes;
        xQueueSend(encodeFreeQ_.get(), &slot, 0);
    }
    ESP_LOGI(TAG, "playback queue: %zu buffers × %zu bytes OK", kPlayPoolSize, kPlayBufSize);
    ESP_LOGI(TAG, "pre-roll ring: %u ms, %zu samples, PSRAM",
             (unsigned)CONFIG_BAR_FACE_PREROLL_MS, kPrerollSamples);
    voiceUp_ = true;
    return true;
}

bool SessionManagerService::start() noexcept {
    if (!voiceUp_) {
        face_.showAsset(kFaceIdle);
        return true;
    }

    // Connect the Loop channels - VAD starts sessions; WakeNet left off (phrase not needed).
    voice_.onWakeWord.listen(&SessionManagerService::onWakeWord, this);
    voice_.onVoiceActivity.listen(&SessionManagerService::onVoiceActivity, this);
    session_.on_attribute_update =
        cogitor::bind<&SessionManagerService::onAttributeUpdate>(this);
    voice_.EnableWakeWordDetection(false);

    // Device methods the platform can call. Registered before IotService connects,
    // so the catalog never shows a session manager that is not listening yet.
    (void)session_.register_rpc("cogitor.session.control",
                                cogitor::bind<&SessionManagerService::onSessionControl>(this));
    ESP_LOGI(TAG, "listening for RPC cogitor.session.control (start/stop)");
    (void)session_.register_rpc("bar.pour",
                                cogitor::bind<&SessionManagerService::onPour>(this));
    ESP_LOGI(TAG, "listening for RPC bar.pour (stub)");

    // Register UDP response callback
    udp_.setResponseCallback(onResponseFrame, this);

    // Create UDP socket + receive task at boot (task runs permanently)
    if (!udp_.init()) {
        ESP_LOGE(TAG, "UDP transport init failed - voice disabled");
        voiceUp_ = false;
        return true;
    }
    ESP_LOGI(TAG, "heap after UDP init: %u bytes free",
             (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL));

    // Initialize OPUS codec (16 kHz mono, VOIP profile)
    if (!opus_.init()) {
        ESP_LOGE(TAG, "OPUS codec init failed - audio streaming disabled");
        voiceUp_ = false;
        return true;
    }
    ESP_LOGI(TAG, "heap after OPUS init: %u bytes free",
             (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL));

    // Register mic audio callback AFTER buffers are ready
    voice_.setAudioFrameCallback(onMicAudioFrame, this);

    // Tick (20ms period = 50 Hz) on the Loop, so the state machine and the
    // wake/VAD handlers all run on one thread.
    tickTimerId_ = loop_.add_timer(detail::kSessionTickMs, true,
                                   cogitor::bind<&SessionManagerService::tick>(this));
    if (tickTimerId_ == 0) {
        ESP_LOGE(TAG, "no Loop timer slot for the session tick - voice disabled");
        voice_.setAudioFrameCallback(nullptr, this);
        voiceUp_ = false;
        return true;
    }

    ESP_LOGI(TAG, "heap after playback queue: %u bytes free",
             (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL));

    // Create separate encode and playback tasks at boot.
    // OpusCodec has separate encoder_/decoder_ - safe to call from different tasks.
    // This prevents decode starvation when encode queue is busy.
    startEncodeTask();
    startPlaybackTask();

    ESP_LOGI(TAG, "heap after all tasks: %u bytes free",
             (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL));
    requestDisplayAsset(kFaceIdle);

    ESP_LOGI(TAG, "started - Idle");
    return true;
}

void SessionManagerService::stop() noexcept {
    if (tickTimerId_ != 0) {
        loop_.cancel_timer(tickTimerId_);
        tickTimerId_ = 0;
    }
    voice_.onWakeWord.ignore(&SessionManagerService::onWakeWord);
    voice_.onVoiceActivity.ignore(&SessionManagerService::onVoiceActivity);
    session_.on_attribute_update = {};
    // Detach the fetch task before anything it touches goes away, otherwise an
    // in-flight frame locks a deleted mutex and writes into a freed pre-roll ring.
    voice_.setAudioFrameCallback(nullptr, this);  // clears only this service's slot

    // Stop playback task FIRST (before draining - task might still be reading)
    playbackRunning_ = false;
    stopPlaybackTask();
    stopEncodeTask();

    // Now safe to delete playback queues (playback task is gone)
    if (playPendQ_) {
        uint8_t* item;
        while (xQueueReceive(playPendQ_.get(), &item, 0) == pdTRUE) {
            xQueueSend(playFreeQ_.get(), &item, 0);
        }
        playPendQ_.reset();
    }
    playFreeQ_.reset();
    playPool_.free();

    // Drain encode queue
    if (encodePendQ_) {
        EncodeFrameMsg msg{};
        while (xQueueReceive(encodePendQ_.get(), &msg, 0) == pdTRUE) {
            if (msg.buf) xQueueSend(encodeFreeQ_.get(), &msg.buf, 0);
        }
    }

    udp_.stop();
    opus_.destroy();

    // Cleanup PSRAM buffers
    encodePool_.free();
    encodeFreeQ_.reset();
    encodePendQ_.reset();

    micAccum_.free();
    prerollStore_.free();
    prerollBuf_ = nullptr;
    prerollMux_.reset();

    ESP_LOGI(TAG, "stopped");
}

// ── Signal handlers ────────────────────────────────────────────────────

void SessionManagerService::onWakeWord(const WakeWordDetected& msg, void* ctx) noexcept {
    auto* self = static_cast<SessionManagerService*>(ctx);
    if (!self || !self->voiceUp_) return;
    self->handleWakeWord(msg);
}

void SessionManagerService::onVoiceActivity(const VoiceActivityEvent& msg, void* ctx) noexcept {
    auto* self = static_cast<SessionManagerService*>(ctx);
    if (!self || !self->voiceUp_) return;
    const bool speaking = (msg.vadState == 1);
    self->isSpeaking_ = speaking;
    // Phase1: no wake word - VAD speech while Idle opens the session.
    if (speaking) {
        self->maybeStartFromVad();
    }
}

void SessionManagerService::onAttributeUpdate(std::string_view json) noexcept
{
    if (!voiceUp_) return;
    handleAttrUpdate(json);
}

// ── RPC handlers ───────────────────────────────────────────────────────

// Session sends the platform reply from this return code plus whatever the handler
// writes into resp, so there is no request id to answer by hand.
int SessionManagerService::onSessionControl(std::string_view params_json,
                                            cogitor::JsonWriter&) noexcept
{
    const cogitor::JsonReader reader{params_json};
    char action[24];
    readField(reader, "action", action, sizeof(action));
    ESP_LOGI(TAG, "RPC cogitor.session.control: action=%s", action);

    // A degraded start leaves the pools, UDP socket and codec unavailable while the
    // Loop subscriptions stay live, so refuse instead of half-opening a session.
    if (!voiceUp_) {
        ESP_LOGW(TAG, "session control refused - voice is down");
        return 503;
    }

    if (strcmp(action, "start") == 0) {
        handleSessionStart(params_json);
        return 0;
    }
    if (strcmp(action, "stop") == 0) {
        handleSessionStop(params_json);
        return 0;
    }
    ESP_LOGW(TAG, "unknown action: %s", action);
    return 400;
}

int SessionManagerService::onPour(std::string_view params_json,
                                  cogitor::JsonWriter& resp) noexcept
{
    const cogitor::JsonReader reader{params_json};
    const int64_t tapId = readInt(reader, "tap_id");
    int64_t ml = readInt(reader, "ml");
    if (ml <= 0) {
        ml = readInt(reader, "duration_ms");
    }

    if (tapId <= 0) {
        ESP_LOGW(TAG, "RPC bar.pour: invalid tap_id=%lld", static_cast<long long>(tapId));
        return 400;
    }

    ESP_LOGI(TAG, "RPC bar.pour STUB: tap_id=%lld ml=%lld (no GPIO)",
             static_cast<long long>(tapId), static_cast<long long>(ml));

    (void)resp.begin_object();
    (void)resp.key("ok");
    (void)resp.boolean(true);
    (void)resp.key("status");
    (void)resp.string("stub");
    (void)resp.key("tap_id");
    (void)resp.i64(tapId);
    (void)resp.key("ml");
    (void)resp.i64(ml);
    const bool written = resp.end_object();

    char event[192];
    snprintf(event, sizeof(event),
             "{\"type\":\"pour_stub\",\"tap_id\":%lld,\"ml\":%lld,\"ts\":%lld}",
             static_cast<long long>(tapId), static_cast<long long>(ml),
             static_cast<long long>(esp_timer_get_time() / 1000));
    (void)session_.event(event);
    return written ? 0 : 500;
}

// ── Event handlers ─────────────────────────────────────────────────────

void SessionManagerService::handleWakeWord(const WakeWordDetected& msg) noexcept {
    // WakeNet/MultiNet kept as optional backup; primary trigger is VAD.
    ESP_LOGI(TAG, "=== WAKE WORD detected (cmd_id=%u) ===", msg.wakeWordId);
    requestSessionFromIdle("wake_word");
}

void SessionManagerService::maybeStartFromVad() noexcept {
    requestSessionFromIdle("vad");
}

void SessionManagerService::requestSessionFromIdle(const char* reason) noexcept {
    if (!std::holds_alternative<SIdle*>(getCurrentState())) {
        return;
    }
    // Cool-down after previous session so trailing VAD does not reopen.
    if (tickCount_ - idleEnterTick_ < kVadStartCooldownTicks) {
        return;
    }
    if (sessionRequestPending_) {
        return;
    }
    sessionRequestPending_ = true;

    ESP_LOGI(TAG, "=== SPEECH trigger (%s) - request session ===",
             reason ? reason : "?");

    // Same MQTT event bar-core already handles as session start.
    {
        char json[256];
        snprintf(json, sizeof(json),
                 "{\"type\":\"wake_word\",\"ts\":%lld,\"reason\":\"%s\"}",
                 static_cast<long long>(esp_timer_get_time() / 1000),
                 reason ? reason : "speech");
        const auto sent = session_.event(json);
        if (sent != cogitor::Status::Ok) {
            ESP_LOGE(TAG, "wake_word event NOT published (MQTT down?) - session will not start");
            sessionRequestPending_ = false;
            return;
        }
        ESP_LOGI(TAG, "wake_word event published (reason=%s)", reason ? reason : "?");
    }

    this->handle(EvtWakeWord{});
}

void SessionManagerService::handleSessionStart(std::string_view params_json) noexcept
{
    const cogitor::JsonReader reader{params_json};
    char serverIp[64];
    char sessId[64];
    char purpose[24];
    readField(reader, "server_ip", serverIp, sizeof(serverIp));
    readField(reader, kKeySessionId, sessId, sizeof(sessId));
    readField(reader, "purpose", purpose, sizeof(purpose));  // "" | "listen" | "play"
    const int udpPort   = static_cast<int>(readInt(reader, "udp_port"));
    udpSessionId_       = static_cast<uint32_t>(readInt(reader, "udp_session_id"));

    strncpy(sessionId_, sessId, sizeof(sessionId_) - 1);
    sessionId_[sizeof(sessionId_) - 1] = '\0';

    const bool downlinkOnly =
        (strcmp(purpose, "play") == 0 || strcmp(purpose, "downlink") == 0 ||
         strcmp(purpose, "voice_message") == 0);

    ESP_LOGI(TAG, "SESSION START: %s:%d session=%s udp_sess=%u purpose=%s",
             serverIp, udpPort, sessionId_, udpSessionId_,
             purpose[0] ? purpose : "listen");

    // Open UDP transport
    uint16_t localPort = udp_.open(serverIp,
                                   static_cast<uint16_t>(udpPort),
                                   udpSessionId_);
    if (localPort == 0) {
        ESP_LOGE(TAG, "UDP open failed");
        goIdle();
        return;
    }
    // Receive task already running (created at boot in udp_.init())

    followUpRecording_ = false;
    sessionRequestPending_ = false;

    // Codec task already running at boot - just drain leftover encode frames
    {
        EncodeFrameMsg drain;
        while (xQueueReceive(encodePendQ_.get(), &drain, 0) == pdTRUE) {
            if (drain.buf) xQueueSend(encodeFreeQ_.get(), &drain.buf, 0);
        }
    }

    if (downlinkOnly) {
        // Core voice message: hello packet → Playback (onStateChanged arms play).
        udp_.sendFrame({}, 0);
        this->handle(EvtDownlinkStart{});
    } else {
        // Listen path: allow downlink while Recording; SM → Recording.
        playbackRunning_ = true;
        this->handle(EvtSessionStart{});
    }
}

void SessionManagerService::handleSessionStop(std::string_view params_json) noexcept
{
    char stopSessId[64];
    readField(cogitor::JsonReader{params_json}, kKeySessionId, stopSessId, sizeof(stopSessId));
    ESP_LOGI(TAG, "SESSION STOP for session_id=%s", stopSessId);

    if (sessionId_[0] != '\0' && strcmp(stopSessId, sessionId_) != 0) {
        ESP_LOGW(TAG, "wrong session: expected=%s got=%s",
                 sessionId_, stopSessId);
        return;
    }

    goIdle();
}

void SessionManagerService::handleAttrUpdate(std::string_view json) noexcept {
    if (json.empty()) return;

    cJSON* root = cJSON_ParseWithLength(json.data(), json.size());
    if (!root) {
        ESP_LOGW(TAG, "attr JSON parse failed");
        return;
    }

    // Check session_status = "closed"
    cJSON* sessStatus = cJSON_GetObjectItem(root, kKeySessionStatus);
    if (sessStatus && cJSON_IsString(sessStatus)) {
        if (strcmp(sessStatus->valuestring, kSessStatusClosed) == 0) {
            ESP_LOGI(TAG, "session %s closed by server", sessionId_);
            cJSON_Delete(root);
            goIdle();
            return;
        }
    }

    // Check ui_state
    cJSON* uiState = cJSON_GetObjectItem(root, kKeyUiState);
    if (uiState && cJSON_IsString(uiState)) {
        const char* state = uiState->valuestring;
        ESP_LOGI(TAG, "ui_state: %s", state);

        // "thinking"/"speaking" -> Playback (wait for real UDP audio).
        // Do NOT arm responseAudioStarted_ on ui_state alone — that starts the
        // gap death clock before Opus arrives. Gap arms on first real frame.
        if (strcmp(state, kUiStateThinking) == 0 || strcmp(state, kUiStateSpeaking) == 0) {
            if (std::holds_alternative<SPlayback*>(getCurrentState())) {
                if (strcmp(state, kUiStateSpeaking) == 0) {
                    requestDisplayAsset(kFaceSpeaking);
                } else {
                    requestDisplayAsset(kFaceThinking);
                }
            } else {
                this->handle(EvtUiThinking{});
            }
        } else if (strcmp(state, kUiStateIdle) == 0) {
            // ui_state=idle from server means it's done generating.
            // Do NOT transition to Followup here - the server sends idle
            // before all UDP audio frames have arrived. Transition happens
            // when the playback queue actually drains (EvtResumeListening
            // from playback task) or END_OF_RESPONSE flag is received.
        }
    }

    // Check ui_text
    cJSON* uiText = cJSON_GetObjectItem(root, kKeyUiText);
    if (uiText && cJSON_IsString(uiText)) {
        ESP_LOGI(TAG, "ui_text: %s", uiText->valuestring);
    }

    // Check session_id update
    cJSON* sessId = cJSON_GetObjectItem(root, kKeySessionId);
    if (sessId && cJSON_IsString(sessId)) {
        if (strcmp(sessionId_, sessId->valuestring) != 0) {
            ESP_LOGI(TAG, "session_id updated: %s -> %s",
                     sessionId_, sessId->valuestring);
            strncpy(sessionId_, sessId->valuestring, sizeof(sessionId_) - 1);
            sessionId_[sizeof(sessionId_) - 1] = '\0';
        }
    }

    cJSON_Delete(root);
}

void SessionManagerService::goIdle(bool force) noexcept {
    // Drain encode queue - return all pending buffers to free pool
    if (encodePendQ_) {
        EncodeFrameMsg msg;
        while (xQueueReceive(encodePendQ_.get(), &msg, 0) == pdTRUE) {
            if (msg.buf) xQueueSend(encodeFreeQ_.get(), &msg.buf, 0);
        }
    }

    // Always signal the playback task to stop after draining remaining frames.
    // This must be set BEFORE any state checks so it's visible to the playback
    // task regardless of which state the machine is currently in.
    pendingStop_ = true;

    // If the playback task is still running, let it finish draining then Idle
    // (pendingStop_ → goIdle, not follow-up Recording).
    if (!force && playbackRunning_) {
        ESP_LOGI(TAG, "goIdle: playback task still running (%u frames queued) - deferring",
                 playPendQ_ ? (unsigned)uxQueueMessagesWaiting(playPendQ_.get()) : 0);
        return;  // playback task will call goIdle(true) when drained
    }

    // Playback task is not running - drain any stale frames from the queue.
    // This prevents goIdle from being blocked by leftover frames when the
    // playback task has already stopped (e.g. late TTS frames during follow-up).
    if (playPendQ_ && playFreeQ_) {
        uint8_t* item;
        uint32_t drained = 0;
        while (xQueueReceive(playPendQ_.get(), &item, 0) == pdTRUE) {
            xQueueSend(playFreeQ_.get(), &item, 0);
            drained++;
        }
        if (drained > 0) {
            ESP_LOGI(TAG, "goIdle: drained %u stale frames from playback queue", drained);
        }
    }

    // Full cleanup + transition (queue is empty or force=true)
    // Reset UDP session ONLY when actually transitioning to Idle.
    // This prevents sending packets with session_id=0 while encode task
    // might still be running.
    udp_.resetSession();
    pendingStop_ = false;
    playbackRunning_ = false;
    followUpRecording_ = false;

    // Notify server that we closed the session (so server can clean up).
    // Published BEFORE clearing sessionId_ so the ID is still available.
    // The platform's event ingest reads only ts/id/type/severity/code/message/data
    // and republishes exactly those on the rules bus, so a root-level session_id
    // is dropped before the bridge ever sees it — it has to travel in "data".
    if (sessionId_[0] != 0) {
        char json[256];
        snprintf(json, sizeof(json),
                 "{\"type\":\"session_closed\",\"data\":{\"session_id\":\"%s\"},\"ts\":%lld}",
                 sessionId_,
                 static_cast<long long>(esp_timer_get_time() / 1000));
        session_.event(json);
        ESP_LOGI(TAG, "published session_closed event for %s", sessionId_);
    }

    micAccumLen_ = 0;
    sessionId_[0] = '\0';
    udpSessionId_ = 0;
    this->handle(EvtSessionStop{});
}

// ── Display ────────────────────────────────────────────────────────────

// FaceDisplay is mutex-guarded and the panel transfer is short, so the face
// changes go straight out on the Loop thread instead of through a task.
void SessionManagerService::requestDisplayAsset(const char* asset) noexcept {
    if (asset == nullptr) {
        return;
    }
    if (!face_.showAsset(asset)) {
        ESP_LOGW(TAG, "face asset missing: %s", asset);
    }
}

// ── Mic audio -> UDP ────────────────────────────────────────────────────

void SessionManagerService::onMicAudioFrame(std::span<const int16_t> samples, void* ctx) {
    auto* self = static_cast<SessionManagerService*>(ctx);
    if (!self) return;

    // NOTE: This callback runs in the vd fetch task context (limited stack).
    // NO OPUS encoding here - it would overflow the fetch task stack.
    // Idle / WaitSession keep the last BAR_FACE_PREROLL_MS in PSRAM so the
    // word onset and the MQTT/RPC gap survive until Recording starts.

    if (!self->prerollMux_) return;
    bool live = false;
    {
        bar::LockGuard lock(self->prerollMux_);
        const bool recording = std::holds_alternative<SRecording*>(self->getCurrentState());
        // Until the Recording entry flush finishes, live frames stay in the ring
        // so the onset is sent before anything captured after the RPC.
        const bool hold = !recording || !self->prerollFlushed_.load();
        if (hold) {
            self->pushPreroll(samples);
        }
        live = recording && self->prerollFlushed_.load();
    }

    if (live) {
        self->processMicFrame(samples);
    }
}

void SessionManagerService::processMicFrame(std::span<const int16_t> samples) {
    const int16_t* samplePtr = samples.data();
    const size_t count = samples.size();
    // NOTE: runs in vd_feed task context - NO OPUS encoding here.
    // VAD-gated send. EOS is armed only after sustained silence (tick), not on
    // every short VAD dip - otherwise continuous talk dies mid-utterance.

    // Rising VAD edge: cancel pending EOS only. SOS is armed once on
    // Recording entry - do not re-send on every VAD flap mid-take.
    if (isSpeaking_ && !wasSpeaking_) {
        forceCaptureTicks_ = 0;
        trailingFrames_ = 0;
    }
    if (isSpeaking_) {
        hadRealSpeech_ = true;
        trailingFrames_ = 0;
    }
    wasSpeaking_ = isSpeaking_;

    if (endOfSpeechSent_) {
        return;  // uplink done; wait for Idle
    }

    const bool inForceWindow = forceCaptureTicks_ > 0;
    if (!isSpeaking_ && trailingFrames_ == 0 && !inForceWindow) {
        return;
    }

    const auto* bytes = reinterpret_cast<const uint8_t*>(samplePtr);
    size_t bytesLeft = count * sizeof(int16_t);
    size_t offset = 0;

    while (bytesLeft > 0) {
        size_t space = kUdpFrameBytes - micAccumLen_;
        size_t copy  = (bytesLeft < space) ? bytesLeft : space;
        memcpy(micAccum_.data + micAccumLen_, bytes + offset, copy);
        micAccumLen_ += copy;
        offset       += copy;
        bytesLeft    -= copy;

        if (micAccumLen_ >= kUdpFrameBytes) {
            uint8_t flags = 0;
            if (sosPending_) {
                flags |= kFlagStartOfSpeech;
                sosPending_ = false;
            }
            if (!isSpeaking_ && trailingFrames_ > 0) {
                trailingFrames_--;
                if (trailingFrames_ == 0 && !endOfSpeechSent_) {
                    flags |= kFlagEndOfSpeech;
                    endOfSpeechSent_ = true;
                    eosFlushWait_ = 0;
                    ESP_LOGI(TAG, "END_OF_SPEECH sent (speech_ticks=%u)", speechTicks_);
                }
            }

            if (!queueMicFrame(micAccum_.data, flags)) {
                micAccumLen_ = 0;
                return;
            }
            micAccumLen_ = 0;
            if (micFramesQueued_ <= 3) {
                ESP_LOGI(TAG, "mic frame #%u queued to encode (count=%zu, speaking=%d)",
                         micFramesQueued_, count, (int)isSpeaking_);
            }
        }
    }
}

void SessionManagerService::pushPreroll(std::span<const int16_t> samplesIn) {
    const int16_t* samples = samplesIn.data();
    size_t count = samplesIn.size();
    if (!prerollBuf_ || !samples || count == 0) return;
    if (count > kPrerollSamples) {
        samples += count - kPrerollSamples;
        count = kPrerollSamples;
    }
    const size_t free = kPrerollSamples - prerollCount_;
    if (count > free) {
        const size_t drop = count - free;
        prerollCount_ -= drop;
    }
    // Read index is implied: oldest sample sits prerollCount_ behind write.
    size_t write = prerollWrite_;
    size_t first = kPrerollSamples - write;
    if (first > count) first = count;
    memcpy(prerollBuf_ + write, samples, first * sizeof(int16_t));
    if (count > first) {
        memcpy(prerollBuf_, samples + first, (count - first) * sizeof(int16_t));
    }
    prerollWrite_ = (write + count) % kPrerollSamples;
    prerollCount_ += count;
}

void SessionManagerService::clearPreroll() {
    prerollWrite_ = 0;
    prerollCount_ = 0;
}

bool SessionManagerService::queueMicFrame(const uint8_t* pcm, uint8_t flags) {
    if (!pcm || !encodeFreeQ_ || !encodePendQ_) return false;
    uint8_t* buf = nullptr;
    if (xQueueReceive(encodeFreeQ_.get(), &buf, 0) != pdTRUE) {
        ESP_LOGW(TAG, "encode pool empty, drop mic frame");
        return false;
    }
    memcpy(buf, pcm, kUdpFrameBytes);
    EncodeFrameMsg msg{buf, flags};
    if (xQueueSendToBack(encodePendQ_.get(), &msg, 0) != pdTRUE) {
        xQueueSend(encodeFreeQ_.get(), &buf, 0);
        ESP_LOGW(TAG, "encode queue full, drop mic frame");
        return false;
    }
    micFramesQueued_++;
    return true;
}

void SessionManagerService::flushPreroll() {
    if (!prerollBuf_ || prerollCount_ == 0) {
        ESP_LOGI(TAG, "pre-roll flush: empty");
        return;
    }

    const size_t held = prerollCount_;
    size_t read = (prerollWrite_ + kPrerollSamples - prerollCount_) % kPrerollSamples;
    uint32_t frames = 0;

    while (prerollCount_ >= kUdpFrameSamples) {
        uint8_t* buf = nullptr;
        if (!encodeFreeQ_ || xQueueReceive(encodeFreeQ_.get(), &buf, 0) != pdTRUE) {
            ESP_LOGW(TAG, "pre-roll flush: encode pool empty after %u frames", frames);
            break;
        }
        size_t first = kPrerollSamples - read;
        if (first > kUdpFrameSamples) first = kUdpFrameSamples;
        memcpy(buf, prerollBuf_ + read, first * sizeof(int16_t));
        if (kUdpFrameSamples > first) {
            memcpy(buf + first * sizeof(int16_t), prerollBuf_,
                   (kUdpFrameSamples - first) * sizeof(int16_t));
        }
        read = (read + kUdpFrameSamples) % kPrerollSamples;
        prerollCount_ -= kUdpFrameSamples;

        uint8_t flags = 0;
        if (sosPending_) {
            flags |= kFlagStartOfSpeech;
            sosPending_ = false;
        }
        EncodeFrameMsg msg{buf, flags};
        if (xQueueSendToBack(encodePendQ_.get(), &msg, 0) != pdTRUE) {
            xQueueSend(encodeFreeQ_.get(), &buf, 0);
            ESP_LOGW(TAG, "pre-roll flush: encode queue full after %u frames", frames);
            break;
        }
        micFramesQueued_++;
        frames++;
    }

    // Remainder stays in micAccum so the next live samples complete the frame.
    micAccumLen_ = 0;
    if (prerollCount_ > 0 && micAccum_) {
        size_t left = prerollCount_;
        size_t first = kPrerollSamples - read;
        if (first > left) first = left;
        memcpy(micAccum_.data, prerollBuf_ + read, first * sizeof(int16_t));
        if (left > first) {
            memcpy(micAccum_.data + first * sizeof(int16_t), prerollBuf_,
                   (left - first) * sizeof(int16_t));
        }
        micAccumLen_ = left * sizeof(int16_t);
    }
    prerollCount_ = 0;
    prerollWrite_ = 0;

    ESP_LOGI(TAG, "pre-roll flush: %u frames, %u ms held, remainder=%u bytes",
             frames, (unsigned)((held * 1000u) / 16000u), (unsigned)micAccumLen_);
}

void SessionManagerService::sendMicFrame(std::span<const uint8_t> payload, uint8_t flags) {
    if (!udp_.isOpen()) return;
    udp_.sendFrame(payload, flags);
}

// ── UDP response -> speaker ─────────────────────────────────────────────

void SessionManagerService::onResponseFrame(std::span<const uint8_t> payload,
                                             uint8_t flags, void* ctx) {
    auto* self = static_cast<SessionManagerService*>(ctx);
    if (!self) return;

    self->responseFrames_++;
    const uint8_t* payloadPtr = payload.data();
    const size_t len = payload.size();

    if (!payload.empty()) {
        if (!self->responseAudioStarted_) {
            ESP_LOGI(TAG, "=== RESPONSE AUDIO: first real frame %zu bytes, flags=0x%02x (after %u empty) ===",
                     len, flags, self->responseFrames_ - 1);
            self->responseAudioStarted_ = true;
            self->lastAudioTick_ = self->tickCount_;

            // Switch display to speaking via display task
            self->requestDisplayAsset(kFaceSpeaking);
        }
    } else {
        if (self->responseFrames_ <= 3) {
            ESP_LOGW(TAG, "response frame #%u: 0 bytes, skipping", self->responseFrames_);
        }
    }

    if (self->responseFrames_ % 50 == 0) {
        ESP_LOGI(TAG, "response: frame #%u, flags=0x%02x",
                 self->responseFrames_, flags);
    }

    // Write raw OPUS packet to playback queue for playback task to decode.
    // Format: [uint16_t opusLen][opusLen bytes] in a pooled buffer.
    // Empty keepalives (len==0) must not refresh the gap timer.
    if (payloadPtr && len > 0) {
        if (!self->playFreeQ_ || !self->playPendQ_) {
            if (self->responseFrames_ <= 3) {
                ESP_LOGE(TAG, "playback queues not initialized!");
            }
        } else {
            constexpr size_t kMaxOpus = kPlayBufSize - sizeof(uint16_t);
            if (len > kMaxOpus) {
                ESP_LOGW(TAG, "opus frame %zu > slot %zu - clamp/drop", len, kMaxOpus);
                self->playQueueDrops_++;
            } else {
                uint8_t* buf = nullptr;
                if (xQueueReceive(self->playFreeQ_.get(), &buf, 0) == pdTRUE && buf) {
                    uint16_t opusLen = static_cast<uint16_t>(len);
                    memcpy(buf, &opusLen, sizeof(opusLen));
                    memcpy(buf + sizeof(opusLen), payloadPtr, len);
                    if (xQueueSend(self->playPendQ_.get(), &buf, 0) != pdTRUE) {
                        xQueueSend(self->playFreeQ_.get(), &buf, 0);  // return to pool
                        self->playQueueDrops_++;
                        if (self->playQueueDrops_ <= 5 || self->playQueueDrops_ % 50 == 0) {
                            ESP_LOGW(TAG, "playback queue full, dropping frame (drop #%u)", self->playQueueDrops_);
                        }
                    } else {
                        self->playQueueWrites_++;
                        self->lastAudioTick_ = self->tickCount_;
                    }
                } else {
                    self->playQueueDrops_++;
                    if (self->playQueueDrops_ <= 5 || self->playQueueDrops_ % 50 == 0) {
                        ESP_LOGW(TAG, "no free playback buffers (drop #%u)", self->playQueueDrops_);
                    }
                }
            }
        }
    }

    // Check END_OF_RESPONSE
    if (flags & kFlagEndOfResponse) {
        ESP_LOGI(TAG, "=== END_OF_RESPONSE: %u frames, playq_writes=%u playq_drops=%u ===",
                 self->responseFrames_, self->playQueueWrites_, self->playQueueDrops_);
        self->endOfResponseReceived_ = true;  // playbackLoop will transition after draining
    }
}

// ── Tick / timeouts ────────────────────────────────────────────────────

void SessionManagerService::tick() noexcept {
    tickCount_++;

    // WaitSession timeout
    if (std::holds_alternative<SWaitSession*>(getCurrentState())) {
        waitTicks_++;
        constexpr uint32_t kWaitTimeout = 5 * 50;  // 5 seconds
        if (isSpeaking_) {
            prerollSpeechTicks_++;
        }
        if (waitTicks_ >= kWaitTimeout) {
            ESP_LOGW(TAG, "wait session timeout (5s) - no cogitor.session.control "
                          "(MQTT down or server did not react to wake_word)");
            goIdle();
        }
        return;
    }

    // Recording: silence tracking + timeouts
    if (std::holds_alternative<SRecording*>(getCurrentState())) {
        // Capture session token at entry - if onStateChanged() runs concurrently
        // on another core and increments the token, we detect stale state and bail out.
        uint32_t token = recordingSessionToken_;
        recordingTicks_++;

        // Verify token hasn't changed (state machine transition on another core)
        if (recordingSessionToken_ != token) {
            return;  // stale tick - new session started
        }

        // Periodic VAD status log (every 5 seconds)
        if (recordingTicks_ % 250 == 0) {
            ESP_LOGI(TAG, "Recording tick=%u speaking=%d silence=%u speech=%u endSent=%d followUp=%d",
                     recordingTicks_, (int)isSpeaking_, silenceTicks_, speechTicks_,
                     (int)endOfSpeechSent_, (int)followUpRecording_);
        }

        if (isSpeaking_) {
            lastSpeechTick_ = tickCount_;
            silenceTicks_ = 0;
            speechTicks_++;
            hadRealSpeech_ = true;
            // Do NOT clear endOfSpeechSent_ - EOS already on the wire; commit.
        } else {
            silenceTicks_++;
        }

        // Force-capture window (phase1 / late RPC): countdown here @20ms.
        if (forceCaptureTicks_ > 0) {
            forceCaptureTicks_--;
            if (forceCaptureTicks_ == 0 && !isSpeaking_ && !endOfSpeechSent_
                && trailingFrames_ == 0) {
                if (!hadRealSpeech_) {
                    ESP_LOGI(TAG, "force-capture ended, no speech - abandon (no WAV)");
                    goIdle(true);
                    return;
                }
                // Had speech but already silent - silence gate below will arm EOS.
            }
        }

        // Follow-up recording: silence -> Idle (user had their chance).
        if (followUpRecording_) {
            if (silenceTicks_ >= kFollowUpSilenceTicks) {
                ESP_LOGI(TAG, "follow-up listening timeout -> Idle");
                goIdle(true);
            }
            return;
        }

        // Short noise: never reached min speech - abandon after silence.
        if (!endOfSpeechSent_ && hadRealSpeech_
            && speechTicks_ < kMinSpeechTicksForEos
            && silenceTicks_ >= kShortNoiseAbandonTicks
            && forceCaptureTicks_ == 0) {
            ESP_LOGI(TAG, "short noise abandon (speech=%u silence=%u)",
                     speechTicks_, silenceTicks_);
            goIdle(true);
            return;
        }

        // Arm trailing EOS only after sustained silence + enough speech.
        if (!endOfSpeechSent_ && trailingFrames_ == 0
            && hadRealSpeech_ && speechTicks_ >= kMinSpeechTicksForEos
            && silenceTicks_ >= kSilenceBeforeEosTicks
            && forceCaptureTicks_ == 0) {
            trailingFrames_ = kTrailingFrames;
            ESP_LOGI(TAG, "silence %u ticks - arm EOS trailing (%u frames)",
                     silenceTicks_, kTrailingFrames);
        }

        // After EOS UDP flag: leave Recording (Idle for record phase).
        if (endOfSpeechSent_) {
            eosFlushWait_++;
            if (eosFlushWait_ >= kEosFlushTicks) {
                ESP_LOGI(TAG, "EOS flushed - stop uplink (speech=%u silence=%u)",
                         speechTicks_, silenceTicks_);
#if CONFIG_BAR_FACE_EOS_GOES_IDLE
                goIdle(true);
#else
                this->handle(EvtSilenceTimeout{});
#endif
            }
        }
        return;
    }

    // Playback timeouts (Kconfig kPlayback*Ticks)
    if (std::holds_alternative<SPlayback*>(getCurrentState())) {
        playbackTicks_++;

        if (!responseAudioStarted_) {
            if (playbackTicks_ >= kPlaybackTimeoutTicks) {
                ESP_LOGW(TAG, "playback timeout - no response audio (%u ticks)",
                         kPlaybackTimeoutTicks);
                goIdle(true);
            }
        } else if (tickCount_ - lastAudioTick_ >= kPlaybackGapTicks) {
            ESP_LOGI(TAG, "playback gap timeout -> Idle (%u ticks)", kPlaybackGapTicks);
            goIdle(true);
        }
        return;
    }

    // Followup timeout
    if (std::holds_alternative<SFollowup*>(getCurrentState())) {
        followupTicks_++;
        constexpr uint32_t kFollowupTimeout = 30 * 50;  // 30 seconds
        if (followupTicks_ >= kFollowupTimeout) {
            ESP_LOGI(TAG, "followup timeout -> Idle");
            goIdle();
        }
        return;
    }
}

// ── OPUS encode task ───────────────────────────────────────────────────

void SessionManagerService::startEncodeTask() {
    if (encodeTask_) return;
    encodeTask_ = bar::Task::create(
        encodeTaskEntry, "sess_encode", kEncodeTaskStack, this, 5, 0);
    if (!encodeTask_) {
        ESP_LOGE(TAG, "encode task create FAILED (stack=%zu)", kEncodeTaskStack);
        ESP_LOGE(TAG, "  free_internal=%u, largest_block=%u",
                 (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL),
                 (unsigned)heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL));
        return;
    }
    ESP_LOGI(TAG, "encode task created (stack=%zu handle=%p psram_stack=%d)",
             kEncodeTaskStack, encodeTask_.get(), (int)encodeTask_.usesPsramStack());
}

void SessionManagerService::stopEncodeTask() {
    encodeTask_.reset();
}

void SessionManagerService::encodeTaskEntry(void* arg) {
    auto* self = static_cast<SessionManagerService*>(arg);
    self->encodeLoop();
    // NOTE: do NOT call vTaskDelete here - stopEncodeTask() is the single owner of deletion
}

void SessionManagerService::encodeLoop() {
    std::array<uint8_t, OpusCodec::kMaxPacketSize> opusBuf{};

    while (true) {
        EncodeFrameMsg msg;
        if (xQueueReceive(encodePendQ_.get(), &msg, pdMS_TO_TICKS(200)) == pdTRUE) {
            if (msg.buf) {
                int encLen = opus_.encode(
                    std::span<const int16_t>{
                        reinterpret_cast<const int16_t*>(msg.buf), kUdpFrameSamples},
                    opusBuf);
                xQueueSend(encodeFreeQ_.get(), &msg.buf, 0);
                if (encLen > 0) {
                    sendMicFrame(std::span<const uint8_t>{opusBuf.data(), static_cast<size_t>(encLen)},
                                 msg.flags);
                    micFramesSent_++;
                    if (micFramesSent_ <= 3 || micFramesSent_ % 50 == 0) {
                        ESP_LOGI(TAG, "encode #%u: opus=%d bytes, flags=0x%02x, stack_hwm=%u",
                                 micFramesSent_, encLen, msg.flags,
                                 (unsigned)uxTaskGetStackHighWaterMark(nullptr));
                    }
                } else {
                    ESP_LOGW(TAG, "OPUS encode failed: ret=%d", encLen);
                }
            }
        }
    }
}

// ── OPUS playback (decode) task ────────────────────────────────────────

void SessionManagerService::startPlaybackTask() {
    if (playbackTask_) return;
    playbackRunning_ = false;  // idle until session starts
    playbackTask_ = bar::Task::create(
        playbackTaskEntry, "sess_playback", kPlaybackTaskStack, this, 6, 0);
    if (!playbackTask_) {
        ESP_LOGE(TAG, "playback task create FAILED (stack=%zu)", kPlaybackTaskStack);
        ESP_LOGE(TAG, "  free_internal=%u, largest_block=%u",
                 (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL),
                 (unsigned)heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL));
        return;
    }
    ESP_LOGI(TAG, "playback task created (stack=%zu handle=%p psram_stack=%d)",
             kPlaybackTaskStack, playbackTask_.get(), (int)playbackTask_.usesPsramStack());
}

void SessionManagerService::stopPlaybackTask() {
    playbackTask_.reset();
}

void SessionManagerService::playbackTaskEntry(void* arg) {
    auto* self = static_cast<SessionManagerService*>(arg);
    self->playbackLoop();
    // NOTE: do NOT call vTaskDelete here - stopPlaybackTask() is the single owner of deletion
}

void SessionManagerService::playbackLoop() {
    std::array<int16_t, kUdpFrameSamples> pcm{};
    bool wasRunning = false;
    uint32_t loopIterCount = 0;
    uint32_t emptyRecvCount = 0;

    while (true) {
        if (playbackRunning_ && playPendQ_) {
            if (!wasRunning) {
                ESP_LOGI(TAG, "playback: session active, waiting for queue data");
                wasRunning = true;
                loopIterCount = 0;
                emptyRecvCount = 0;
            }

            // Receive one frame from the playback queue (blocks up to 100ms).
            // FreeRTOS queue is reliable across cores - unlike ring buffer in PSRAM.
            uint8_t* buf = nullptr;
            if (xQueueReceive(playPendQ_.get(), &buf, pdMS_TO_TICKS(100)) == pdTRUE && buf) {
                loopIterCount++;
                uint16_t opusLen = 0;
                memcpy(&opusLen, buf, sizeof(opusLen));
                if (opusLen > 0) {
                    uint32_t t0 = xTaskGetTickCount();
                    int decSamples = opus_.decode(
                        std::span<const uint8_t>{buf + sizeof(opusLen), opusLen},
                        pcm);
                    uint32_t t1 = xTaskGetTickCount();
                    decodeCount_++;
                    if (decSamples > 0) {
                        if (decodeCount_ <= 5 || decodeCount_ % 10 == 0) {
                            ESP_LOGI(TAG, "decode #%u: opus=%u -> pcm=%d samples (decode=%ums, stack_hwm=%u)",
                                     decodeCount_, opusLen, decSamples,
                                     (unsigned)((t1 - t0) * portTICK_PERIOD_MS),
                                     (unsigned)uxTaskGetStackHighWaterMark(nullptr));
                        }
                        if (audioBus_.isReady()) {
                            bool ok = audioBus_.play(pcm.data(), static_cast<size_t>(decSamples));
                            uint32_t t2 = xTaskGetTickCount();
                            playCount_++;
                            if (playCount_ <= 5 || playCount_ % 10 == 0) {
                                ESP_LOGI(TAG, "play #%u: i2s=%ums loops=%u empty=%u",
                                         playCount_,
                                         (unsigned)((t2 - t1) * portTICK_PERIOD_MS),
                                         loopIterCount, emptyRecvCount);
                            }
                            if (!ok) {
                                playErrors_++;
                                if (playErrors_ <= 3) {
                                    ESP_LOGW(TAG, "I2S play failed #%u", playErrors_);
                                }
                            }
                        }
                    } else if (decSamples <= 0) {
                        decodeErrors_++;
                        ESP_LOGW(TAG, "OPUS decode failed #%u: ret=%d len=%u",
                                 decodeErrors_, decSamples, opusLen);
                    }
                }
                // Return buffer to free pool
                xQueueSend(playFreeQ_.get(), &buf, 0);
            } else {
                emptyRecvCount++;
                // Queue empty - check if we should stop
                if (endOfResponseReceived_ || pendingStop_) {
                    ESP_LOGI(TAG, "playback queue drained - all frames played (loops=%u empty=%u stop=%s)",
                             loopIterCount, emptyRecvCount,
                             pendingStop_ ? "forced" : "natural");
                    endOfResponseReceived_ = false;
                    pendingStop_ = false;
                    playbackRunning_ = false;
                    // This stage: Idle after downlink (Followup only when full dialog).
                    // Session closure publishes an MQTT event, which must run on the
                    // Loop: the MQTT client has a single-threaded protocol state.
                    (void)loop_.post(cogitor::bind<&SessionManagerService::goIdleAfterPlayback>(this));
                }
            }
        } else {
            // No session active - idle until playback is activated
            wasRunning = false;
            vTaskDelay(pdMS_TO_TICKS(50));
        }
    }
}

} // namespace bar::audio
