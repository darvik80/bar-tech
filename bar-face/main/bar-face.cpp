#include "esp_crt_bundle.h"
#include "embed/embed.hpp"
#include "embed_core/wifi_service.hpp"
#include "embed_core/metrics_service.hpp"
#include "embed_mqtt/mqtt_credentials.hpp"
#include "embed_mqtt/mqtt_service.hpp"
#include "embed_core/nvs_store.hpp"
#include "embed_core/device_settings.hpp"
#include "embed_core/firmware_slot.hpp"
#include "embed_core/button_service.hpp"
#include "cogitor_iot/cogitor_iot.hpp"
#include "cogitor_iot/mqtt_transport.hpp"
#include "cogitor_iot/rpc_registry.hpp"
#include <memory>
#include "audio_bus/audio_bus_service.hpp"
#include "voice_detection/voice_detection_service.hpp"
#include "display/display_service.hpp"
#include "session_manager_service.hpp"
#include "monitor_service.hpp"
#include "wav_play.hpp"
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
#include "volume_buttons.hpp"
#endif
#if defined(CONFIG_BAR_FACE_BOARD_GC9A01)
#include "pwm_speaker.hpp"
#endif

#include "esp_tls.h"
#include "esp_log.h"
#include "esp_system.h"
#include "esp_app_desc.h"
#include "esp_chip_info.h"
#include "esp_mac.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "sdkconfig.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <optional>

namespace {

constexpr char TAG[] = "main";

constexpr char kAppModel[]   = "ESP32-S3";
constexpr char kAppName[]    = "BarFace";
constexpr char kAppVendor[]  = "bar-tech";
constexpr char kAppProtocol[] = "iot/v1";

#if defined(CONFIG_BAR_FACE_PROFILE_CAT)
constexpr const char* kFacePrefix = "cat";
#else
constexpr const char* kFacePrefix = "barmen";
#endif

#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
constexpr int kVolStep = 8;

void onVolUp(cogitor::iot::IotService& iot, std::string_view id,
             const cogitor::iot::RpcParams&, void*)
{
    auto* bus = embed::ServiceRegistry::instance()
                    .getService<embed::audio::AudioBusService>();
    if (!bus || !bus->adjustDacVolume(kVolStep)) {
        iot.respondRpc(id, 503, "audio not ready");
        return;
    }
    showVolumeUi(bus->dacVolume());
    char buf[48];
    std::snprintf(buf, sizeof(buf), "{\"volume\":%u}",
                  static_cast<unsigned>(bus->dacVolume()));
    iot.respondRpc(id, 0, "ok", buf);
}

void onVolDown(cogitor::iot::IotService& iot, std::string_view id,
               const cogitor::iot::RpcParams&, void*)
{
    auto* bus = embed::ServiceRegistry::instance()
                    .getService<embed::audio::AudioBusService>();
    if (!bus || !bus->adjustDacVolume(-kVolStep)) {
        iot.respondRpc(id, 503, "audio not ready");
        return;
    }
    showVolumeUi(bus->dacVolume());
    char buf[48];
    std::snprintf(buf, sizeof(buf), "{\"volume\":%u}",
                  static_cast<unsigned>(bus->dacVolume()));
    iot.respondRpc(id, 0, "ok", buf);
}
#endif

void playBootSpeakOnce(embed::ServiceRegistry& registry) {
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    if (auto* bus = registry.getService<embed::audio::AudioBusService>()) {
        if (!playProfileSpeakOnBus(bus)) {
            ESP_LOGW(TAG, "boot speak failed");
        } else {
            ESP_LOGI(TAG, "boot speak ok (profile=%s)", kFacePrefix);
        }
    }
#elif defined(CONFIG_BAR_FACE_BOARD_GC9A01)
    static PwmSpeaker pwmSpk;
    static bool pwmReady = false;
    if (!pwmReady) {
        pwmReady = pwmSpk.init(13);
        if (!pwmReady) {
            ESP_LOGW(TAG, "PWM speaker init failed - boot speak skipped");
            return;
        }
    }
    if (!pwmSpk.playProfileSpeak()) {
        ESP_LOGW(TAG, "boot speak failed");
    } else {
        ESP_LOGI(TAG, "boot speak ok (profile=%s)", kFacePrefix);
    }
#else
    (void)registry;
#endif
}

} // namespace

// ── app_main ───────────────────────────────────────────────────────────

extern "C" void app_main() {
    ESP_LOGI(TAG, "BarFace -> Cogitor IoT Platform (bar-tech)");

    embed::startFactoryResetGpioWatch();

    if (embed::NvsStore::initFlash() != ESP_OK) {
        ESP_LOGE(TAG, "NVS init failed");
        embed::failUnconfirmedFirmware("nvs init failed");
        return;
    }

    const bool rstBurst = embed::checkRstBurstFactoryReset();
    const bool gpioHold = embed::factoryResetGpioHeld();
    if (rstBurst || gpioHold) {
        ESP_LOGW(TAG, "factory reset - wiping fctry + config portal (rst=%d gpio=%d)",
                 rstBurst ? 1 : 0, gpioHold ? 1 : 0);
        embed::factoryResetSettings();
    }

    embed::checkCrashLoopRollback();

    esp_err_t ret = esp_tls_init_global_ca_store();
    if (ret != ESP_OK) {
        ESP_LOGE(TAG, "Failed to init global CA store: %s", esp_err_to_name(ret));
        embed::failUnconfirmedFirmware("tls ca store failed");
        return;
    }

    ESP_LOGI(TAG, "Loading CRT bundle...");
    ret = esp_crt_bundle_attach(NULL);
    if (ret != ESP_OK) {
        ESP_LOGE(TAG, "Failed to set CA bundle: %s", esp_err_to_name(ret));
        embed::failUnconfirmedFirmware("crt bundle failed");
        return;
    }

    embed::EventLoop::instance().init();

    const bool portal = embed::needsConfigPortal();

    const auto topicStyle =
#ifdef CONFIG_EMBED_COGITOR_IOT_TOPIC_SHORT
        cogitor::iot::TopicStyle::Short;
#else
        cogitor::iot::TopicStyle::Full;
#endif

    static std::optional<cogitor::iot::CogitorCredentials> credentials;
    if (!portal) {
        credentials = cogitor::iot::loadOrSeedCredentials(
            CONFIG_EMBED_COGITOR_IOT_PRODUCT_ID,
            CONFIG_EMBED_COGITOR_IOT_DEVICE_ID,
            CONFIG_EMBED_COGITOR_IOT_HOST,
            CONFIG_EMBED_COGITOR_IOT_ACCESS_TOKEN,
            topicStyle,
#ifdef CONFIG_EMBED_COGITOR_IOT_USE_TLS
            true,
#else
            false,
#endif
            static_cast<uint16_t>(CONFIG_EMBED_COGITOR_IOT_PORT));
    }

    auto& registry = embed::ServiceRegistry::instance();
    auto* wifi = registry.createService<embed::WifiService>();
    if (portal) {
        wifi->enableSoftAp();
    }
    registry.createService<embed::MetricsService>();
    if (portal) registry.createService<cogitor::iot::ConfigPortalService>();

    const bool mqttOk = !portal && credentials && credentials->isValid();
    if (mqttOk) {
        ESP_LOGI(TAG, "Cogitor MQTT client_id=%s uri=%s style=%s",
                 credentials->clientId(), credentials->brokerUri(),
                 credentials->topicStyle() == cogitor::iot::TopicStyle::Short
                     ? "short"
                     : "full");
        registry.createService<embed::MqttService>(*credentials);
        auto* iot = registry.createService<cogitor::iot::IotService>(
            *credentials, std::make_unique<cogitor::iot::MqttTransport>(*credentials));
        cogitor::iot::registerDeviceRpc(*iot);
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        iot->rpc().add("vol+", onVolUp, nullptr, "Speaker volume up");
        iot->rpc().add("vol-", onVolDown, nullptr, "Speaker volume down");
#endif
        registry.createService<cogitor::iot::MetricsTelemetryBridge>();
        //registry.createService<cogitor::iot::OtaService>();
        registry.createService<cogitor::iot::DeviceInfo>();
    } else if (!portal) {
        ESP_LOGW(TAG,
                 "Cogitor creds missing - config HTTP on STA; "
                 "or hold BOOT to open SoftAP portal");
    }

    // Display - GC9A01 or ST7789 via board Kconfig / sdkconfig.defaults.*
    registry.createService<embed::display::DisplayService>();
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    // ES8311 duplex - speaker + mic
    registry.createService<embed::audio::AudioBusService>();
    auto* buttons = registry.createService<embed::ButtonService>();
    buttons->add(kBarFaceVolUpId, kBarFaceVolUpGpio);
    buttons->add(kBarFaceVolDownId, kBarFaceVolDownGpio);
#endif
    // Monitor - logs WiFi, MQTT, metrics
    registry.createService<MonitorService>();

#if defined(CONFIG_BAR_FACE_ENABLE_VOICE) && CONFIG_BAR_FACE_ENABLE_VOICE
    registry.createService<embed::audio::VoiceDetectionService>();
    registry.createService<embed::audio::SessionManagerService>();
    ESP_LOGI(TAG, "voice on - SessionManager drives face + UDP Opus");
#else
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    ESP_LOGW(TAG, "voice off - slideshow (ai board), boot speak only");
#else
    ESP_LOGW(TAG, "voice off - slideshow (GC9A01), boot speak only");
#endif
#endif

    ESP_LOGI(TAG, "services=%zu free_heap=%lu portal=%d",
             registry.count(),
             static_cast<unsigned long>(esp_get_free_heap_size()),
             portal ? 1 : 0);

    registry.startAll();

#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    startVolumeButtons();
#endif

    // Idle face before boot greeting (SessionManager also sets idle when voice on).
    char idleName[32];
    std::snprintf(idleName, sizeof(idleName), "%s-idle", kFacePrefix);
    if (auto* disp = registry.getService<embed::display::DisplayService>()) {
        if (!disp->showAsset(idleName)) {
            disp->fillColour(0x0000);
            disp->drawText(40, 110, "bar-face", 0xFFFF);
        }
    }

    // Phase1: *-speak WAV only once at device start.
    playBootSpeakOnce(registry);

    if (portal) {
        ESP_LOGW(TAG, "CONFIG PORTAL AP=%s -> http://192.168.4.1/", wifi->apSsid());
    } else if (mqttOk) {
        ESP_LOGI(TAG, "running - WiFi+MQTT -> Cogitor (%.*s.%.*s)",
                 static_cast<int>(credentials->productId().size()),
                 credentials->productId().data(),
                 static_cast<int>(credentials->deviceId().size()),
                 credentials->deviceId().data());
    }

#if defined(CONFIG_BAR_FACE_ENABLE_VOICE) && CONFIG_BAR_FACE_ENABLE_VOICE
    // SessionManager owns face assets from wake / ui_state.
    while (true) {
        vTaskDelay(pdMS_TO_TICKS(10'000));
    }
#else
    // Voice off: silent slideshow (no speak on speaking face).
    static constexpr const char* kFaceStates[] = {
        "idle", "listen", "thinking", "speaking",
    };
    static constexpr size_t kFaceStateCount =
        sizeof(kFaceStates) / sizeof(kFaceStates[0]);
    char faceName[32];
    size_t faceIdx = 0;
    auto makeFaceName = [&](size_t i) -> const char* {
        std::snprintf(faceName, sizeof(faceName), "%s-%s",
                      kFacePrefix, kFaceStates[i]);
        return faceName;
    };

    ESP_LOGI(TAG, "profile=%s slideshow", kFacePrefix);
    while (true) {
        TickType_t holdUntil = xTaskGetTickCount() + pdMS_TO_TICKS(5'000);
        while (xTaskGetTickCount() < holdUntil) {
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
            volumeUiPoll();
            if (volumeUiBlocking()) {
                holdUntil = xTaskGetTickCount() + pdMS_TO_TICKS(5'000);
                vTaskDelay(pdMS_TO_TICKS(40));
                continue;
            }
            if (volumeUiTakeRestore()) {
                if (auto* disp =
                        registry.getService<embed::display::DisplayService>()) {
                    disp->showAsset(makeFaceName(faceIdx));
                }
            }
#endif
            vTaskDelay(pdMS_TO_TICKS(40));
        }
        faceIdx = (faceIdx + 1) % kFaceStateCount;
        const char* face = makeFaceName(faceIdx);
        if (auto* disp = registry.getService<embed::display::DisplayService>()) {
            if (!disp->showAsset(face)) {
                ESP_LOGW(TAG, "showAsset failed: %s", face);
            } else {
                ESP_LOGI(TAG, "face -> %s", face);
            }
        }
    }
#endif
}
