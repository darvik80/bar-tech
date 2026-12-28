/// One-shot panel probe over esp_lcd, bypassing cogitor::display entirely.
///
/// Bar-face normally drives the panel through the SDK's SPI/GPIO port. When the
/// panel accepts every write yet shows nothing, the only way to tell a driver bug
/// from a dead link is a second, independent driver: esp_lcd is the vendor path the
/// pre-migration firmware used. Red is painted for kHoldMs with the whole face
/// pipeline parked, then every resource is released so the normal boot continues.

#include "bar_display/panel_probe.hpp"

#include "driver/gpio.h"
#include "driver/spi_master.h"
#include "esp_lcd_panel_io.h"
#include "esp_lcd_panel_ops.h"
#include "esp_lcd_panel_vendor.h"
#include "esp_log.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "soc/spi_pins.h"

namespace bar::display {
namespace {

constexpr char TAG[] = "probe";
/// Long enough to be seen on purpose: the probe runs a few seconds into boot, so a
/// short window is over before anyone looks at the panel.
constexpr int kHoldMs = 6000;

} // namespace

bool probePanelWithEspLcd(int sck, int mosi, int dc, int cs, int rst, int blk,
                          int mhz, int mode) noexcept
{
    // esp_lcd hands the buffer straight to DMA, which needs 4-byte alignment.
    alignas(4) static uint16_t line[240];
    constexpr uint16_t red = 0xF800;
    for (int i = 0; i < 240; ++i) {
        line[i] = red;
    }

    spi_bus_config_t bus{};
    bus.sclk_io_num = sck;
    bus.mosi_io_num = mosi;
    bus.miso_io_num = -1;
    bus.quadwp_io_num = -1;
    bus.quadhd_io_num = -1;
    bus.max_transfer_sz = 240 * 240 * 2;
    esp_err_t err = spi_bus_initialize(SPI3_HOST, &bus, SPI_DMA_CH_AUTO);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "spi_bus_initialize: %s", esp_err_to_name(err));
        return false;
    }

    esp_lcd_panel_io_handle_t io = nullptr;
    esp_lcd_panel_io_spi_config_t ioCfg{};
    ioCfg.dc_gpio_num = dc;
    ioCfg.cs_gpio_num = cs;
    ioCfg.pclk_hz = mhz * 1000 * 1000;
    ioCfg.trans_queue_depth = 10;
    ioCfg.lcd_cmd_bits = 8;
    ioCfg.lcd_param_bits = 8;
    ioCfg.spi_mode = static_cast<uint8_t>(mode);
    err = esp_lcd_new_panel_io_spi((esp_lcd_spi_bus_handle_t)SPI3_HOST, &ioCfg, &io);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "esp_lcd_new_panel_io_spi: %s", esp_err_to_name(err));
        (void)spi_bus_free(SPI3_HOST);
        return false;
    }

    esp_lcd_panel_handle_t panel = nullptr;
    esp_lcd_panel_dev_config_t pCfg{};
    pCfg.reset_gpio_num = rst;
    pCfg.rgb_ele_order = LCD_RGB_ELEMENT_ORDER_RGB;
    pCfg.bits_per_pixel = 16;
    err = esp_lcd_new_panel_st7789(io, &pCfg, &panel);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "esp_lcd_new_panel_st7789: %s", esp_err_to_name(err));
        (void)esp_lcd_panel_io_del(io);
        (void)spi_bus_free(SPI3_HOST);
        return false;
    }

    bool ok = esp_lcd_panel_reset(panel) == ESP_OK && esp_lcd_panel_init(panel) == ESP_OK;
    ok = ok && esp_lcd_panel_invert_color(panel, true) == ESP_OK;
    for (int y = 0; ok && y < 240; ++y) {
        ok = esp_lcd_panel_draw_bitmap(panel, 0, y, 240, y + 1, line) == ESP_OK;
    }
    ok = ok && esp_lcd_panel_disp_on_off(panel, true) == ESP_OK;
    gpio_config_t blkCfg{};
    blkCfg.pin_bit_mask = 1ull << blk;
    blkCfg.mode = GPIO_MODE_OUTPUT;
    if (gpio_config(&blkCfg) == ESP_OK) {
        (void)gpio_set_level(static_cast<gpio_num_t>(blk), 1);
    }

    ESP_LOGI(TAG, "esp_lcd probe paint=%d sck=%d mosi=%d dc=%d cs=%d rst=%d blk=%d "
                  "%dMHz mode=%d holding %d ms",
             static_cast<int>(ok), sck, mosi, dc, cs, rst, blk, mhz, mode, kHoldMs);
    vTaskDelay(pdMS_TO_TICKS(kHoldMs));

    (void)esp_lcd_panel_disp_on_off(panel, false);
    (void)esp_lcd_panel_del(panel);
    (void)esp_lcd_panel_io_del(io);
    (void)spi_bus_free(SPI3_HOST);
    return ok;
}

} // namespace bar::display
