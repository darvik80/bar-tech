#pragma once

#include <cstdint>

/// Start polling VOL+/VOL− (GPIO40 / GPIO39, active-low). AI board only.
void startVolumeButtons();

/// Draw volume strip on LCD (also used by RPC vol+/vol−).
void showVolumeUi(uint8_t dacVolume);

/// True while volume overlay should pause the face slideshow.
bool volumeUiBlocking();

/// Once true after overlay ends - caller should redraw current face.
bool volumeUiTakeRestore();
