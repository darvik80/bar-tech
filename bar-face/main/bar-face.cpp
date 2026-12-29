#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <span>
#include <string_view>

#include "cogitor/app/iot_service.hpp"
#include "cogitor/app/metrics_service.hpp"
#include "cogitor/app/service.hpp"
#include "cogitor/core/function_ref.hpp"
#include "cogitor/core/json.hpp"
#include "cogitor/core/loop.hpp"
#include "cogitor/hal/esp32.hpp"
#include "cogitor/hal/mem.hpp"
#include "cogitor/hal/port.hpp"
#include "cogitor/hal/system.hpp"
#include "cogitor/iot/config.hpp"
#include "cogitor/iot/mqtt_transport.hpp"
#include "cogitor/iot/session.hpp"
#include "cogitor/proto/mqtt/client.hpp"

#include "bar_display/face_display.hpp"
#include "bar_display/panel_probe.hpp"
#include "bar_support/rtos.hpp"
#include "boot_guard.hpp"
#include "link_watcher.hpp"
#include "monitor_service.hpp"
#include "wav_play.hpp"

#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
#include "audio_bus/audio_bus_service.hpp"
#include "volume_buttons.hpp"
#endif
#if CONFIG_BAR_FACE_ENABLE_VOICE
#include "session_manager_service.hpp"
#include "voice_detection/voice_detection_service.hpp"
#endif
#if defined(CONFIG_BAR_FACE_BOARD_GC9A01)
#include "pwm_speaker.hpp"
#endif

#include "esp_app_desc.h"
#include "esp_log.h"
#include "esp_system.h"
#include "nvs_flash.h"
#include "sdkconfig.h"

namespace hal = cogitor::hal;

extern "C" {
// EMBED_TXTFILES "certs/cogitor_ca.pem" -> PEM in rodata with a trailing NUL.
extern const uint8_t cogitor_ca_pem_start[] asm("_binary_cogitor_ca_pem_start");
extern const uint8_t cogitor_ca_pem_end[] asm("_binary_cogitor_ca_pem_end");
}

namespace {

constexpr char TAG[] = "main";

/// The embedded bundle keeps the assembler's trailing NUL; strip it so the length
/// matches the certificate text.
std::string_view caPem() noexcept
{
    const size_t len = static_cast<size_t>(cogitor_ca_pem_end - cogitor_ca_pem_start);
    const size_t used = (len > 0 && cogitor_ca_pem_start[len - 1] == '\0') ? len - 1 : len;
    return std::string_view(reinterpret_cast<const char*>(cogitor_ca_pem_start), used);
}

#if defined(CONFIG_BAR_FACE_PROFILE_CAT)
constexpr const char* kFacePrefix = "cat";
#else
constexpr const char* kFacePrefix = "barmen";
#endif

constexpr cogitor::iot::DeviceConfig kDeviceConfig{
    .host = CONFIG_BAR_FACE_IOT_HOST,
    .port = CONFIG_BAR_FACE_IOT_PORT,
    .product_id = CONFIG_BAR_FACE_IOT_PRODUCT_ID,
    .device_id = CONFIG_BAR_FACE_IOT_DEVICE_ID,
    .access_token = CONFIG_BAR_FACE_IOT_ACCESS_TOKEN,
    .style = cogitor::iot::TopicStyle::Short,
    .keep_alive_s = CONFIG_BAR_FACE_IOT_KEEPALIVE_S,
};

/// Wall clock before NTP is the boot clock; IotService corrects it with the
/// platform's NTP reply, so only the offset has to start somewhere sane.
int64_t boot_epoch_ms() noexcept
{
    return static_cast<int64_t>(hal::uptime_s()) * 1000;
}

/// Starts app-owned services in registration order and stops the successful
/// prefix again if bring-up fails. Replaces the SDK ServiceManager removed in
/// v0.1.0, without pulling a generic manager into the component boundary.
class ServiceChain final {
public:
    bool add(cogitor::app::Service& svc) noexcept
    {
        if (count_ == kMax) {
            ESP_LOGE(TAG, "service chain full: %s", svc.name());
            return false;
        }
        if (!svc.init()) {
            ESP_LOGE(TAG, "init failed: %s", svc.name());
            return false;
        }
        if (!svc.start()) {
            ESP_LOGE(TAG, "start failed: %s", svc.name());
            svc.stop();
            return false;
        }
        items_[count_++] = &svc;
        return true;
    }

    void rollback() noexcept
    {
        while (count_ > 0) {
            items_[--count_]->stop();
        }
    }

    size_t size() const noexcept { return count_; }

private:
    static constexpr size_t kMax = 12;
    cogitor::app::Service* items_[kMax]{};
    size_t count_ = 0;
};

bool showFaceOn(bar::display::FaceDisplay& face, const char* state)
{
    char name[40];
    std::snprintf(name, sizeof(name), "%s-%s", kFacePrefix, state);
    if (!face.showAsset(name)) {
        ESP_LOGW(TAG, "face not on screen: %s", name);
        return false;
    }
    return true;
}

#if !CONFIG_BAR_FACE_ENABLE_VOICE
constexpr const char* kFaceStates[] = {"idle", "listen", "thinking", "speaking"};
constexpr size_t kFaceStateCount = std::size(kFaceStates);
#endif

class BarFaceApp final {
public:
    BarFaceApp(bar::BootGuard& boot, bar::display::FaceDisplay& face
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
               ,
               bar::audio::AudioBusService& audioBus, bar::VolumeKeys& keys
#endif
               ) noexcept
        : boot_(boot), face_(face)
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        , audioBus_(audioBus), keys_(keys)
#endif
    {}

    void registerRpcs(cogitor::iot::Session& session) noexcept
    {
        // Device methods the platform can call. "rpc-list" is served by Session itself.
        (void)session.register_rpc("echo", cogitor::bind<&BarFaceApp::onEcho>(this));
        (void)session.register_rpc("reboot", cogitor::bind<&BarFaceApp::onReboot>(this));
        (void)session.register_rpc("restart", cogitor::bind<&BarFaceApp::onReboot>(this));
        (void)session.register_rpc("ota_rollback",
                                   cogitor::bind<&BarFaceApp::onOtaRollback>(this));
        (void)session.register_rpc("display_test",
                                   cogitor::bind<&BarFaceApp::onDisplayTest>(this));
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        (void)session.register_rpc("vol+", cogitor::bind<&BarFaceApp::onVolUp>(this));
        (void)session.register_rpc("vol-", cogitor::bind<&BarFaceApp::onVolDown>(this));
#endif
    }

    /// Reaching the loop with a drawn face means the image boots and runs.
    void confirmBoot() noexcept
    {
        if (face_.ready()) {
            boot_.confirm();
        } else {
            ESP_LOGW(TAG, "display not ready, firmware stays unconfirmed");
        }
    }

    void playBootSpeak()
    {
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        if (!playProfileSpeakOnBus(&audioBus_)) {
            ESP_LOGW(TAG, "boot speak failed");
        }
#elif defined(CONFIG_BAR_FACE_BOARD_GC9A01)
        PwmSpeaker spk;
        if (!spk.init(13)) {
            ESP_LOGW(TAG, "PWM speaker init failed - boot speak skipped");
            return;
        }
        if (!spk.playProfileSpeak()) {
            ESP_LOGW(TAG, "boot speak failed");
        }
#endif
        ESP_LOGI(TAG, "boot speak done (profile=%s)", kFacePrefix);
    }

#if !CONFIG_BAR_FACE_ENABLE_VOICE
    /// Voice off: rotate the faces silently, and never fight the volume HUD.
    void slideshowTick() noexcept
    {
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        if (keys_.overlayBlocking()) {
            return;
        }
        if (keys_.takeOverlayRestore()) {
            (void)showFaceOn(face_, kFaceStates[faceIdx_]);
            return;
        }
#endif
        faceIdx_ = (faceIdx_ + 1) % kFaceStateCount;
        (void)showFaceOn(face_, kFaceStates[faceIdx_]);
    }
#endif

private:
    // ── device RPC ──────────────────────────────────────────────────────

    int onEcho(std::string_view params_json, cogitor::JsonWriter& resp) noexcept
    {
        char scratch[64] = {};
        std::string_view text;
        const cogitor::JsonReader reader{params_json};
        std::string_view raw;
        if (reader.find("text", raw) &&
            cogitor::JsonReader::as_string(raw, std::span<char>(scratch), text)) {
            (void)resp.begin_object();
            (void)resp.key("text");
            (void)resp.string(text);
            (void)resp.end_object();
        }
        return 0;
    }

    int onReboot(std::string_view, cogitor::JsonWriter& resp) noexcept
    {
        (void)resp.begin_object();
        (void)resp.key("reboot_in_ms");
        (void)resp.i64(300);
        (void)resp.end_object();
        hal::reboot(300);
        return 0;
    }

    /// Roll the OTA slot back and reboot into the previous image.
    int onOtaRollback(std::string_view, cogitor::JsonWriter& resp) noexcept
    {
        const bool armed = boot_.pending();
        (void)resp.begin_object();
        (void)resp.key("rollback_armed");
        (void)resp.boolean(armed);
        (void)resp.end_object();
        if (armed) {
            (void)esp_ota_mark_app_invalid_rollback_and_reboot();
        }
        return armed ? 0 : 503;
    }

#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    /// Shared by the VOL+/VOL- keys and the two RPCs: step the DAC, then paint.
    int stepVolume(int delta, cogitor::JsonWriter& resp) noexcept
    {
        if (!audioBus_.adjustDacVolume(delta)) {
            return 503;
        }
        keys_.showOverlay(audioBus_.dacVolume());
        (void)resp.begin_object();
        (void)resp.key("volume");
        (void)resp.i64(audioBus_.dacVolume());
        return resp.end_object() ? 0 : 500;
    }

    int onVolUp(std::string_view, cogitor::JsonWriter& resp) noexcept
    {
        return stepVolume(bar::kVolStep, resp);
    }

    int onVolDown(std::string_view, cogitor::JsonWriter& resp) noexcept
    {
        return stepVolume(-bar::kVolStep, resp);
    }
#endif

    /// Panel self-test, one step per call. The first two steps go straight through the
    /// SDK port, the next one through the app framebuffer: a colour that shows only in
    /// the first pair puts the fault in the face pipeline, one that shows in none of
    /// them puts it in the port. Steps after that test the backlight line and put the
    /// face back.
    int onDisplayTest(std::string_view, cogitor::JsonWriter& resp) noexcept
    {
        if (!face_.ready()) {
            return 503;
        }
        constexpr size_t kStepCount = 6;

        const char* painted = "face";
        bool drawn = false;
        switch (displayTestStep_) {
            case 0:
                painted = "port-red";
                drawn = face_.fillDirect(0xF800);
                break;
            case 1:
                painted = "port-green";
                drawn = face_.fillDirect(0x07E0);
                break;
            case 2:
                painted = "fb-blue";
                drawn = face_.fillColour(0x001F);
                break;
            case 3:
                painted = "backlight-off";
                drawn = face_.setBacklight(false);
                break;
            case 4:
                painted = "backlight-on";
                drawn = face_.setBacklight(true);
                break;
            default:
                drawn = face_.repaint();
                break;
        }
        displayTestStep_ = (displayTestStep_ + 1) % kStepCount;

        (void)resp.begin_object();
        (void)resp.key("painted");
        (void)resp.string(painted);
        (void)resp.key("blit_ok");
        (void)resp.boolean(drawn);
        (void)resp.end_object();
        return drawn ? 0 : 500;
    }

    bar::BootGuard& boot_;
    bar::display::FaceDisplay& face_;
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    bar::audio::AudioBusService& audioBus_;
    bar::VolumeKeys& keys_;
#endif
#if !CONFIG_BAR_FACE_ENABLE_VOICE
    size_t faceIdx_ = 0;
#endif
    size_t displayTestStep_ = 0;
};

} // namespace

// ── app_main ────────────────────────────────────────────────────────────

extern "C" void app_main(void)
{
    using namespace cogitor;

    ESP_LOGI(TAG, "BarFace -> Cogitor IoT Platform (bar-tech)");

    esp_err_t err = nvs_flash_init();
    if (err == ESP_ERR_NVS_NO_FREE_PAGES || err == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        (void)nvs_flash_erase();
        err = nvs_flash_init();
    }
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "NVS init failed: %d", static_cast<int>(err));
        return;
    }

    static hal::esp32::NvsStorage sessionStore;
    if (sessionStore.init() != Status::Ok) {
        ESP_LOGE(TAG, "session NVS init failed");
        return;
    }
    static hal::esp32::NvsStorage bootStore("barface");
    static bar::BootGuard bootGuard(bootStore);

    static hal::esp32::WifiSta wifi(CONFIG_BAR_FACE_WIFI_SSID,
                                    CONFIG_BAR_FACE_WIFI_PASSWORD);
    if (wifi.start() != Status::Ok) {
        ESP_LOGE(TAG, "WiFi start failed");
        return;
    }
    if (hal::wait_link(wifi, 10000) != Status::Ok) {
        ESP_LOGW(TAG, "WiFi is not up yet, the session will keep retrying");
    }

    static hal::esp32::TlsStream tls;
    hal::TlsConfig tls_cfg{};
    tls_cfg.auth = hal::TlsConfig::Auth::Ca;
    // Both Cogitor brokers are issued by a private CA, so the roots are pinned from
    // the embedded bundle instead of the esp-tls public one.
    tls_cfg.trust = hal::TlsConfig::Trust::Pinned;
    tls_cfg.ca_pem = caPem();
    tls_cfg.sni = CONFIG_BAR_FACE_IOT_HOST;
    if (tls.configure(tls_cfg) != Status::Ok) {
        ESP_LOGE(TAG, "TLS configure failed");
        return;
    }
    hal::Stream& brokerStream = tls;

    static Loop loop(hal::loop_hooks());
    static bar::LinkWatcher link(loop, wifi);
    static hal::esp32::HeapMetrics heap;

    static COGITOR_PSRAM_BSS mqtt::Client mqtt_client(brokerStream);
    static iot::MqttTransport transport(mqtt_client, kDeviceConfig);
    static COGITOR_PSRAM_BSS iot::Session session(transport, kDeviceConfig, sessionStore);

    app::IotServiceOptions iot_opts{};
    iot_opts.epoch_clock = &boot_epoch_ms;
    iot_opts.ntp_enabled = true;
    iot_opts.fw_version = esp_app_get_description()->version;
    static app::IotService iot_svc(session, loop, iot_opts);
    app::MetricsServiceOptions metrics_opts{};
    metrics_opts.interval_ms = CONFIG_BAR_FACE_METRICS_INTERVAL_MS;
    static app::MetricsService metrics_svc(session, loop, metrics_opts);

#if CONFIG_BAR_FACE_PANEL_PROBE
    // Vendor driver on the same pins before the SDK port claims SPI3: red here and
    // nothing later means the port is at fault, nothing at all means the link is.
    ESP_LOGI(TAG, "panel probe via esp_lcd starting");
    const bool probed = bar::display::probePanelWithEspLcd(
        CONFIG_COGITOR_DISPLAY_PIN_SCK, CONFIG_COGITOR_DISPLAY_PIN_MOSI,
        CONFIG_COGITOR_DISPLAY_PIN_DC, CONFIG_COGITOR_DISPLAY_PIN_CS,
        CONFIG_COGITOR_DISPLAY_PIN_RST, CONFIG_COGITOR_DISPLAY_PIN_BLK,
        CONFIG_COGITOR_DISPLAY_SPI_MHZ, CONFIG_COGITOR_DISPLAY_SPI_MODE);
    ESP_LOGI(TAG, "panel probe done=%d", static_cast<int>(probed));
#endif

    static bar::display::FaceDisplay face;
    if (!face.begin()) {
        ESP_LOGE(TAG, "panel init failed");
    } else {
        (void)showFaceOn(face, "idle");
    }

#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    static bar::audio::AudioBusService audioBus;
    static bar::VolumeKeys keys(loop, audioBus, face);
#endif
#if CONFIG_BAR_FACE_ENABLE_VOICE && defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    static bar::audio::VoiceDetectionService voice(loop, audioBus);
    static bar::audio::SessionManagerService sessionMgr(loop, session, voice, audioBus, face);
#endif
    static bar::MonitorService monitor(
        loop, iot_svc,
#if CONFIG_BAR_FACE_ENABLE_VOICE && defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
        &voice
#else
        nullptr
#endif
    );

    BarFaceApp app(bootGuard, face
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
                   ,
                   audioBus, keys
#endif
    );
    app.registerRpcs(session);

    if (std::strlen(CONFIG_BAR_FACE_IOT_ACCESS_TOKEN) == 0) {
        ESP_LOGW(TAG, "no access token - the platform session stays down");
    } else {
        ESP_LOGI(TAG, "Cogitor MQTT %s:%d product=%s device=%s", CONFIG_BAR_FACE_IOT_HOST,
                 CONFIG_BAR_FACE_IOT_PORT, CONFIG_BAR_FACE_IOT_PRODUCT_ID,
                 CONFIG_BAR_FACE_IOT_DEVICE_ID);
    }

    (void)metrics_svc.add_source(heap);
    (void)metrics_svc.add_source(wifi);

    // Order is the dependency order: start each service, then continue with the
    // next one. SessionManager registers its RPC methods before IotService
    // connects, so a method is never missing.
    ServiceChain services;
    bool services_ok = true;
    auto addService = [&services, &services_ok](cogitor::app::Service& svc) {
        if (services_ok) {
            services_ok = services.add(svc);
        }
    };

    addService(bootGuard);
    addService(link);
#if defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    addService(audioBus);
    addService(keys);
#endif
#if CONFIG_BAR_FACE_ENABLE_VOICE && defined(CONFIG_BAR_FACE_BOARD_AI_ASSISTANT)
    addService(voice);
    addService(sessionMgr);
#endif
    addService(iot_svc);
    addService(metrics_svc);
    addService(monitor);

    const size_t serviceCount = services.size();
    if (!services_ok) {
        services.rollback();
        ESP_LOGE(TAG, "service bring-up failed, continuing offline");
    }

    loop.add_timer(CONFIG_BAR_FACE_HEALTHY_TIMEOUT_MS / 4, false,
                   cogitor::bind<&BarFaceApp::confirmBoot>(&app));

    app.playBootSpeak();

    ESP_LOGI(TAG, "services=%u free_heap=%u", static_cast<unsigned>(serviceCount),
             static_cast<unsigned>(esp_get_free_heap_size()));

#if CONFIG_BAR_FACE_ENABLE_VOICE
    ESP_LOGI(TAG, "voice on - SessionManager drives face + UDP Opus");
#else
    ESP_LOGI(TAG, "voice off - slideshow, profile=%s", kFacePrefix);
    loop.add_timer(5000, true, cogitor::bind<&BarFaceApp::slideshowTick>(&app));
#endif

    loop.run();
}
