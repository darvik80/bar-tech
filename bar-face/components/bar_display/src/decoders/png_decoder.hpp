#pragma once

#include "bar_support/mem.hpp"

#include <cstdint>
#include <cstddef>
#include <span>

namespace bar::display {

/// Decode PNG to RGBA8888. Empty `out` on failure.
/// Returns 0 on success, non-zero error code on failure.
int png_decode_rgba(std::span<const uint8_t> png, bar::Bytes& out,
                    uint32_t* w, uint32_t* h);

} // namespace bar::display
