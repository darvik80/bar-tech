#pragma once

#include <cstdint>

/// Subscribe to ButtonService for VOL+/VOL−. AI board only.
void startVolumeButtons();

/// GPIO for the AI board volume keys. Call before startAll().
constexpr int kBarFaceVolUpGpio = 40;
constexpr int kBarFaceVolDownGpio = 39;
constexpr uint8_t kBarFaceVolUpId = 1;
constexpr uint8_t kBarFaceVolDownId = 2;

/// Draw volume strip on LCD (also used by RPC vol+/vol−).
void showVolumeUi(uint8_t dacVolume);

/// True while volume overlay should pause the face slideshow.
bool volumeUiBlocking();

/// Once true after overlay ends - caller should redraw current face.
bool volumeUiTakeRestore();

/// Expire the overlay timer. Call from the face loop.
void volumeUiPoll();
