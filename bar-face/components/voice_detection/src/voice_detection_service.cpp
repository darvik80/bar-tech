#include "voice_detection/voice_detection_service.hpp"
#include "audio_bus/audio_bus_service.hpp"

#include "esp_afe_sr_iface.h"
#include "esp_afe_config.h"
#include "esp_afe_sr_models.h"
#include "esp_wn_models.h"
#include "esp_mn_iface.h"
#include "esp_mn_models.h"
#include "esp_mn_speech_commands.h"
#include "model_path.h"

#include "bar_support/mem.hpp"
#include "esp_log.h"
#include "esp_heap_caps.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "sdkconfig.h"

#include <cmath>
#include <cstdlib>
#include <cstring>

static constexpr char TAG[] = "vd";

static constexpr int kSampleRate = 16000;
static constexpr float kVadMinEnergyDbfs =
    static_cast<float>(CONFIG_BAR_FACE_VD_MIN_ENERGY_DBFS);
static constexpr int kVadEnergyWindowFrames =
    CONFIG_BAR_FACE_VD_ENERGY_WINDOW_FRAMES;

// ── Task context passed between service and FreeRTOS tasks ─────────────

namespace bar::audio {

namespace {

struct TaskCtx {
    VoiceDetectionService* self;
    const esp_afe_sr_iface_t*     afeHandle;
    esp_afe_sr_data_t*            afeData;
    AudioBusService*              audioBus;
    int                           feedChunkSize;
    int                           feedNch;
};

} // namespace

// ── Feed task: AudioBus (mic) -> AFE + audio callbacks ──────────────────

void VoiceDetectionService::feedTaskEntry(void* arg) {
    auto* ctx = static_cast<TaskCtx*>(arg);
    const int bufBytes = ctx->feedChunkSize * ctx->feedNch * static_cast<int>(sizeof(int16_t));
    // Prefer PSRAM when CONFIG_COGITOR_PREFER_PSRAM + SPIRAM present.
    auto* buff = static_cast<int16_t*>(
        bar::mallocPreferPsram(static_cast<size_t>(bufBytes)));
    if (!buff) {
        ESP_LOGE(TAG, "feed buffer alloc failed (%d bytes)", bufBytes);
        for (;;) {
            vTaskDelay(portMAX_DELAY);
        }
    }

    ESP_LOGI(TAG, "feed task started (chunk=%d ch=%d, prefer_psram=%d)",
             ctx->feedChunkSize, ctx->feedNch,
             (int)bar::preferPsram());

    while (ctx->self->running_) {
        size_t samplesRead = ctx->audioBus->record(
            buff, static_cast<size_t>(ctx->feedChunkSize * ctx->feedNch));
        if (samplesRead == 0) {
            continue;
        }
        // Raw mic -> AFE only. Uplink/MultiNet consume AFE fetch output (NS).
        ctx->afeHandle->feed(ctx->afeData, buff);
    }

    bar::free(buff);
    ESP_LOGI(TAG, "feed task stopped - wait delete");
    // stop() owns deleteTask; do not self-delete.
    for (;;) {
        vTaskDelay(portMAX_DELAY);
    }
}

// ── Fetch task: AFE -> Signal emit ──────────────────────────────────────

void VoiceDetectionService::fetchTaskEntry(void* arg) {
    auto* ctx = static_cast<TaskCtx*>(arg);

    ESP_LOGI(TAG, "fetch task started (AFE PCM uplink, vad gate %.1f dBFS / %d frames)",
             (double)kVadMinEnergyDbfs, kVadEnergyWindowFrames);

    const float vadMinPower = powf(10.0f, 0.1f * kVadMinEnergyDbfs);
    const float vadAlpha = 1.0f / static_cast<float>(kVadEnergyWindowFrames);
    float vadPower = 0.0f;
    unsigned vadFrames = 0;
    bool lastSpeaking = false;
    while (ctx->self->running_) {
        afe_fetch_result_t* res = ctx->afeHandle->fetch(ctx->afeData);
        if (!res || res->ret_value == ESP_FAIL) {
            vTaskDelay(pdMS_TO_TICKS(10));
            continue;
        }

        // Skip all event emission when voice processing is disabled
        // (TTS playback in progress - speaker -> mic feedback prevention)
        if (!ctx->self->voiceProcessingEnabled_) {
            vadPower = 0.0f;
            vadFrames = 0;
            lastSpeaking = false;
            continue;
        }

        ctx->self->frameIndex_++;

        float frameDbfs = res->data_volume;
        if (!std::isfinite(frameDbfs) || frameDbfs < -100.0f) {
            frameDbfs = -100.0f;
        }
        const float framePower = powf(10.0f, 0.1f * frameDbfs);
        vadPower = vadFrames == 0 ? framePower
                                  : vadPower + vadAlpha * (framePower - vadPower);
        if (vadFrames < static_cast<unsigned>(kVadEnergyWindowFrames)) {
            vadFrames++;
        }
        const float vadAvgDbfs =
            10.0f * log10f(vadPower > 1e-10f ? vadPower : 1e-10f);

        if (ctx->self->frameIndex_ == 1 || ctx->self->frameIndex_ % 250 == 0) {
            ESP_LOGI(TAG,
                     "vd_fetch stack_hwm=%u frame=%u vad=%d energy=%.1f avg=%.1f",
                     (unsigned)uxTaskGetStackHighWaterMark(nullptr),
                     (unsigned)ctx->self->frameIndex_,
                     (int)res->vad_state,
                     (double)frameDbfs,
                     (double)vadAvgDbfs);
        }

        // AFE-processed PCM (NS) -> uplink callbacks. data_size is bytes.
        if (res->data && res->data_size > 0) {
            const size_t nSamples =
                static_cast<size_t>(res->data_size) / sizeof(int16_t);

            if (ctx->self->wakeWordEnabled_ && ctx->self->hasMultiNet_) {
                ctx->self->mnBuffer_.insert(
                    ctx->self->mnBuffer_.end(),
                    res->data, res->data + static_cast<std::ptrdiff_t>(nSamples));
                auto* mnIface = static_cast<const esp_mn_iface_t*>(ctx->self->mnHandle_);
                while (static_cast<int>(ctx->self->mnBuffer_.size()) >= ctx->self->mnChunkSize_) {
                    esp_mn_state_t mnState = mnIface->detect(
                        static_cast<model_iface_data_t*>(ctx->self->mnModelData_),
                        ctx->self->mnBuffer_.data());
                    if (mnState == ESP_MN_STATE_DETECTED) {
                        esp_mn_results_t* mnRes = mnIface->get_results(
                            static_cast<model_iface_data_t*>(ctx->self->mnModelData_));
                        for (int i = 0; i < mnRes->num; i++) {
                            ESP_LOGI(TAG, "MultiNet detected: cmd=%d str='%s' prob=%.2f",
                                     mnRes->command_id[i], mnRes->string, mnRes->prob[i]);
                            WakeWordDetected msg{};
                            msg.wakeWordId = 200 + mnRes->command_id[i];
                            msg.threshold  = static_cast<int32_t>(mnRes->prob[i] * 100);
                            ctx->self->onWakeWord.emit(msg);
                        }
                        mnIface->clean(static_cast<model_iface_data_t*>(ctx->self->mnModelData_));
                    } else if (mnState == ESP_MN_STATE_TIMEOUT) {
                        mnIface->clean(static_cast<model_iface_data_t*>(ctx->self->mnModelData_));
                    }
                    ctx->self->mnBuffer_.erase(
                        ctx->self->mnBuffer_.begin(),
                        ctx->self->mnBuffer_.begin() + ctx->self->mnChunkSize_);
                }
            }

            for (int i = 0; i < VoiceDetectionService::kMaxAudioFrameCallbacks; i++) {
                auto& entry = ctx->self->audioFrameCbs_[i];
                if (entry.cb) {
                    entry.cb(std::span<const int16_t>{res->data, nSamples}, entry.ctx);
                }
            }
        }

        // ── Wake-word trigger (WakeNet) ──
        if (ctx->self->wakeWordEnabled_ && ctx->self->hasWakeNet_ && res->wakeup_state == WAKENET_DETECTED) {
            WakeWordDetected msg{};
            msg.wakeWordId = res->wakenet_model_index;
            msg.threshold  = 0;
            ctx->self->onWakeWord.emit(msg);
            ESP_LOGI(TAG, "WAKE WORD DETECTED cmd_id=%u", msg.wakeWordId);
        }

        // ── VAD state change ──
        // WebRTC classifies the board's low-frequency noise floor as speech.
        // esp-sr's energy gate only applies to a VAD model, so use the averaged
        // pre-AGC power to reject short noise peaks before SessionManager acts.
        const bool speaking = res->vad_state == 1 &&
                              vadFrames >= static_cast<unsigned>(kVadEnergyWindowFrames) &&
                              vadPower >= vadMinPower;
        if (speaking != lastSpeaking) {
            ESP_LOGI(TAG, "VAD %s frame=%u energy=%.1f avg=%.1f raw=%d",
                     speaking ? "SPEECH" : "SILENCE",
                     (unsigned)ctx->self->frameIndex_,
                     (double)frameDbfs,
                     (double)vadAvgDbfs,
                     (int)res->vad_state);
            lastSpeaking = speaking;
        }

        VoiceActivityEvent vadMsg{};
        vadMsg.vadState    = speaking ? 1 : 0;
        vadMsg.frameIndex  = ctx->self->frameIndex_;
        ctx->self->onVoiceActivity.emit(vadMsg);
    }

    ESP_LOGI(TAG, "fetch task stopped - wait delete");
    for (;;) {
        vTaskDelay(portMAX_DELAY);
    }
}

// ── setAudioFrameCallback ──────────────────────────────────────────────

void VoiceDetectionService::setAudioFrameCallback(AudioFrameCallback cb,
                                                   void* ctx) {
    if (!cb) {
        // Clear all callbacks matching this context (nullptr clears all)
        for (auto& entry : audioFrameCbs_) {
            if (ctx == nullptr || entry.ctx == ctx) {
                entry.cb  = nullptr;
                entry.ctx = nullptr;
            }
        }
        ESP_LOGI(TAG, "audio frame callback %s", ctx ? "unregistered" : "cleared");
        return;
    }
    // Update existing entry with same context, or add new one
    int freeSlot = -1;
    for (int i = 0; i < kMaxAudioFrameCallbacks; i++) {
        if (audioFrameCbs_[i].ctx == ctx && audioFrameCbs_[i].cb) {
            audioFrameCbs_[i].cb = cb;
            ESP_LOGI(TAG, "audio frame callback updated (slot %d)", i);
            return;
        }
        if (freeSlot < 0 && !audioFrameCbs_[i].cb) freeSlot = i;
    }
    if (freeSlot >= 0) {
        audioFrameCbs_[freeSlot].cb  = cb;
        audioFrameCbs_[freeSlot].ctx = ctx;
        ESP_LOGI(TAG, "audio frame callback registered (slot %d)", freeSlot);
    } else {
        ESP_LOGE(TAG, "audio frame callback slots full (%d)", kMaxAudioFrameCallbacks);
    }
}

// ── EnableVoiceProcessing ──────────────────────────────────────────────

void VoiceDetectionService::EnableVoiceProcessing(bool enable) {
    voiceProcessingEnabled_ = enable;
    if (enable && afeHandle_ && afeData_) {
        // Reset VAD state to clear any residual speech detection from speaker tail audio.
        // Without this, re-enabling voice processing after TTS playback can trigger
        // false START_OF_SPEECH from the speaker's physical settling time.
        auto* handle = static_cast<const esp_afe_sr_iface_t*>(afeHandle_);
        if (handle->reset_vad) {
            handle->reset_vad(static_cast<esp_afe_sr_data_t*>(afeData_));
            ESP_LOGI(TAG, "VAD reset on re-enable (clear residual speech detection)");
        }
    }
    ESP_LOGI(TAG, "voice processing %s", enable ? "ENABLED" : "DISABLED");
}

// ── EnableWakeWordDetection ────────────────────────────────────────────

void VoiceDetectionService::EnableWakeWordDetection(bool enable) {
    wakeWordEnabled_ = enable;
    ESP_LOGI(TAG, "wake word detection %s", enable ? "ENABLED" : "DISABLED");
}

// ── init() ─────────────────────────────────────────────────────────────

bool VoiceDetectionService::init() noexcept {
    // Voice is an accessory: a missing codec, an unflashed model partition or an
    // OOM AFE must not keep the platform session from coming up, so every failure
    // here degrades to "voice off" (start() then no-ops) instead of false.
    // ── Check AudioBusService availability ──
    if (!audioBus_.isReady()) {
        ESP_LOGE(TAG, "AudioBusService not ready - voice detection disabled");
        return true;
    }

    // ── Discover compiled-in speech models ──
    srmodel_list_t* models = esp_srmodel_init("model");
    if (!models) {
        ESP_LOGE(TAG, "esp_srmodel_init returned NULL - "
                       "select a WakeNet model in menuconfig: "
                       "Component config -> ESP-SR -> WakeNet");
        return true;
    }
    models_ = models;

    // ── AFE configuration (single-mic, speech-recognition pipeline) ──
    afe_config_t* afeConfig = afe_config_init("M", models, AFE_TYPE_SR, AFE_MODE_HIGH_PERF);
    if (!afeConfig) {
        ESP_LOGE(TAG, "afe_config_init failed - voice detection disabled");
        return true;
    }

    hasWakeNet_ = afeConfig->wakenet_init && afeConfig->wakenet_model_name != nullptr;
    if (!hasWakeNet_) {
        ESP_LOGW(TAG, "no WakeNet model compiled - VAD only");
    } else {
        ESP_LOGI(TAG, "WakeNet model: %s", afeConfig->wakenet_model_name);
    }

    // Uplink uses fetch PCM. NS alone leaves speech too quiet for Whisper —
    // AGC lifts envelope toward -3 dBFS without raising the analog PGA into crackle.
    afeConfig->agc_init = true;
    afeConfig->agc_mode = AFE_AGC_MODE_WEBRTC;
    afeConfig->agc_compression_gain_db = 12;
    afeConfig->agc_target_level_dbfs = 3;
    ESP_LOGI(TAG, "AFE agc=%d ns=%d vad=%d linear_gain=%.2f",
             (int)afeConfig->agc_init, (int)afeConfig->ns_init,
             (int)afeConfig->vad_init, afeConfig->afe_linear_gain);

    // ── Create AFE instance ──
    auto* handle = esp_afe_handle_from_config(afeConfig);
    if (handle == nullptr) {
        ESP_LOGE(TAG, "no esp-sr handle for this config - voice detection disabled");
        afe_config_free(afeConfig);
        return true;
    }
    auto* data   = handle->create_from_config(afeConfig);
    if (data == nullptr) {
        ESP_LOGE(TAG, "AFE create failed (out of memory) - voice detection disabled");
        afe_config_free(afeConfig);
        return true;
    }
    afeHandle_   = handle;
    afeData_     = data;

    afe_config_free(afeConfig);
    return true;
}

// ── start() ────────────────────────────────────────────────────────────

bool VoiceDetectionService::start() noexcept {
    auto* handle = static_cast<const esp_afe_sr_iface_t*>(afeHandle_);
    auto* data   = static_cast<esp_afe_sr_data_t*>(afeData_);

    // init() degrades to "no AFE" when the model partition is missing or the create
    // ran out of memory. Voice is an accessory, so this skips instead of failing.
    if (handle == nullptr || data == nullptr) {
        ESP_LOGW(TAG, "no AFE instance - voice detection stays off");
        return true;
    }

    // ── Connect to the loop-wide network events (logging only, so a full listener
    // table is not worth bringing the whole app down for) ──
    netUpSub_ = loop_.subscribe(cogitor::SystemEvent::NetUp,
                                cogitor::bind<&VoiceDetectionService::onNetUp>(this));
    if (netUpSub_ == 0u) {
        ESP_LOGE(TAG, "NetUp subscribe failed - link logging off");
    }
    netDownSub_ = loop_.subscribe(cogitor::SystemEvent::NetDown,
                                  cogitor::bind<&VoiceDetectionService::onNetDown>(this));
    if (netDownSub_ == 0u) {
        ESP_LOGE(TAG, "NetDown subscribe failed - link logging off");
    }

    const int feedChunkSize = handle->get_feed_chunksize(data);
    const int feedNch       = handle->get_feed_channel_num(data);

    // ── Launch tasks ──
    running_ = true;

    static TaskCtx ctx;
    ctx.self          = this;
    ctx.afeHandle     = handle;
    ctx.afeData       = data;
    ctx.audioBus      = &audioBus_;
    ctx.feedChunkSize = feedChunkSize;
    ctx.feedNch       = feedNch;

    feedTask_ = bar::Task::create(
        feedTaskEntry, "vd_feed",
        CONFIG_BAR_FACE_VD_FEED_TASK_STACK,
        &ctx, 5, 1);
    if (!feedTask_) {
        ESP_LOGE(TAG, "feed task create failed - voice detection stays off");
        stop();
        return true;
    }

    fetchTask_ = bar::Task::create(
        fetchTaskEntry, "vd_fetch",
        CONFIG_BAR_FACE_VD_FETCH_TASK_STACK,
        &ctx, 5, 0);
    if (!fetchTask_) {
        ESP_LOGE(TAG, "fetch task create failed - voice detection stays off");
        stop();
        return true;
    }

#if defined(CONFIG_BAR_FACE_VD_ENABLE_MN) && CONFIG_BAR_FACE_VD_ENABLE_MN
    // FST build in esp_mn_commands_update() overflows main-task stack
    // (StoreProhibited in RTC). Run once on a fat dedicated stack.
    struct MnInitArg {
        VoiceDetectionService* self;
        srmodel_list_t*        models;
        bar::Semaphore          done;
    } mnArg{this, static_cast<srmodel_list_t*>(models_), {}};
    if (!mnArg.done.createBinary()) {
        ESP_LOGE(TAG, "MultiNet init semaphore failed");
    } else {
        auto mnInitTask = [](void* p) {
            auto* a = static_cast<MnInitArg*>(p);
            auto* self = a->self;
            char* mnName = esp_srmodel_filter(a->models, ESP_MN_PREFIX, ESP_MN_ENGLISH);
            if (mnName) {
                auto* mnIface = esp_mn_handle_from_name(mnName);
                if (mnIface) {
                    self->mnHandle_    = mnIface;
                    self->mnModelData_ = mnIface->create(mnName, 3000);
                    if (self->mnModelData_) {
                        float threshold =
                            CONFIG_BAR_FACE_VD_MN_THRESHOLD / 100.0f;
                        mnIface->set_det_threshold(
                            static_cast<model_iface_data_t*>(self->mnModelData_),
                            threshold);
                        self->mnChunkSize_ = mnIface->get_samp_chunksize(
                            static_cast<model_iface_data_t*>(self->mnModelData_));
                        esp_mn_commands_clear();
                        esp_mn_commands_add(
                            1, CONFIG_BAR_FACE_VD_MN_COMMAND);
                        esp_mn_commands_update();
                        mnIface->print_active_speech_commands(
                            static_cast<model_iface_data_t*>(self->mnModelData_));
                        self->hasMultiNet_ = true;
                        self->mnBuffer_.reserve(
                            static_cast<size_t>(self->mnChunkSize_) * 2);
                        ESP_LOGI(TAG, "MultiNet model: %s chunk=%d cmd=%s",
                                 mnName, self->mnChunkSize_,
                                 CONFIG_BAR_FACE_VD_MN_COMMAND);
                    }
                }
            }
            if (!self->hasMultiNet_) {
                ESP_LOGW(TAG,
                         "MultiNet not available - command-word detection disabled");
            }
            a->done.give();
            for (;;) {
                vTaskDelay(portMAX_DELAY);
            }
        };
        bar::Task mnTask = bar::Task::create(
            mnInitTask, "vd_mn_init", 32768, &mnArg, 5);
        if (!mnTask) {
            ESP_LOGE(TAG, "MultiNet init task create failed");
        } else if (!mnArg.done.take(pdMS_TO_TICKS(15000))) {
            ESP_LOGE(TAG, "MultiNet init timed out");
            mnTask.reset();
        } else {
            mnTask.reset();
        }
    }
#else
    ESP_LOGI(TAG, "MultiNet off - SessionManager uses VAD to start");
#endif

    ESP_LOGI(TAG, "started - WakeNet=%s MultiNet=%s feed_chunk=%d ch=%d",
             hasWakeNet_ ? "ON" : "OFF",
             hasMultiNet_ ? "ON" : "OFF",
             feedChunkSize, feedNch);
    return true;
}

// ── stop() ─────────────────────────────────────────────────────────────

void VoiceDetectionService::stop() noexcept {
    running_ = false;

    if (netUpSub_ != 0u) {
        loop_.unsubscribe(netUpSub_);
        netUpSub_ = 0;
    }
    if (netDownSub_ != 0u) {
        loop_.unsubscribe(netDownSub_);
        netDownSub_ = 0;
    }

    // Give tasks time to exit their loops.
    vTaskDelay(pdMS_TO_TICKS(200));

    feedTask_.reset();
    fetchTask_.reset();

    if (afeData_ && afeHandle_) {
        static_cast<const esp_afe_sr_iface_t*>(afeHandle_)->destroy(
            static_cast<esp_afe_sr_data_t*>(afeData_));
        afeHandle_ = nullptr;
        afeData_   = nullptr;
    }

    if (hasMultiNet_ && mnHandle_ && mnModelData_) {
        static_cast<const esp_mn_iface_t*>(mnHandle_)->destroy(
            static_cast<model_iface_data_t*>(mnModelData_));
        mnHandle_    = nullptr;
        mnModelData_ = nullptr;
    }
    hasMultiNet_ = false;
    mnBuffer_.clear();

    hasWakeNet_ = false;
    frameIndex_ = 0;
    ESP_LOGI(TAG, "stopped");
}

// ── Network event handlers ─────────────────────────────────────────────

void VoiceDetectionService::onNetUp(const cogitor::SystemEventData& /*ev*/) noexcept
{
    if (!running_) {
        ESP_LOGI(TAG, "WiFi up - voice detection active");
    }
}

void VoiceDetectionService::onNetDown(const cogitor::SystemEventData& /*ev*/) noexcept
{
    if (running_) {
        ESP_LOGI(TAG, "WiFi down - voice detection continues (local only)");
    }
}

} // namespace bar::audio
