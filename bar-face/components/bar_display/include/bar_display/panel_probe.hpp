#pragma once

namespace bar::display {

/// Paint solid red through esp_lcd's vendor ST7789 driver, holding the panel for a
/// couple of seconds and releasing every resource afterwards. Returns false when any
/// esp_lcd step fails. Diagnostic only: it proves whether the panel answers at all
/// independently of the cogitor::display port.
bool probePanelWithEspLcd(int sck, int mosi, int dc, int cs, int rst, int blk,
                          int mhz, int mode) noexcept;

} // namespace bar::display
