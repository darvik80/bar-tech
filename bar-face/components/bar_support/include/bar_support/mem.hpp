#pragma once

/// Owning byte buffer placed through the SDK's HAL allocator.
///
/// Replaces embed::bytes. Placement follows CONFIG_COGITOR_PREFER_PSRAM plus the
/// runtime PSRAM probe, so large audio pools land in external RAM on boards that
/// have it and fail early on boards that do not.

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <span>

#include "cogitor/hal/mem.hpp"

namespace bar {

class Bytes final {
public:
    uint8_t* data = nullptr;
    std::size_t len = 0;

    Bytes() = default;
    Bytes(const Bytes&) = delete;
    Bytes& operator=(const Bytes&) = delete;

    Bytes(Bytes&& other) noexcept : data(other.data), len(other.len)
    {
        other.data = nullptr;
        other.len = 0;
    }
    Bytes& operator=(Bytes&& other) noexcept
    {
        if (this != &other) {
            free();
            data = other.data;
            len = other.len;
            other.data = nullptr;
            other.len = 0;
        }
        return *this;
    }
    ~Bytes() { free(); }

    [[nodiscard]] static Bytes alloc(std::size_t bytes,
                                     cogitor::hal::MemPlace place =
                                         cogitor::hal::MemPlace::PreferPsram) noexcept
    {
        Bytes out;
        if (bytes != 0) {
            out.data = static_cast<uint8_t*>(cogitor::hal::malloc_place(bytes, place));
            out.len = out.data != nullptr ? bytes : 0;
        }
        return out;
    }

    [[nodiscard]] static Bytes calloc(std::size_t bytes,
                                      cogitor::hal::MemPlace place =
                                          cogitor::hal::MemPlace::PreferPsram) noexcept
    {
        Bytes out = alloc(bytes, place);
        if (out.data != nullptr) {
            std::memset(out.data, 0, bytes);
        }
        return out;
    }

    void free() noexcept
    {
        if (data != nullptr) {
            cogitor::hal::free_place(data);
            data = nullptr;
        }
        len = 0;
    }

    [[nodiscard]] std::span<uint8_t> span() noexcept
    {
        return data != nullptr ? std::span<uint8_t>{data, len} : std::span<uint8_t>{};
    }
    [[nodiscard]] std::span<const uint8_t> span() const noexcept
    {
        return data != nullptr ? std::span<const uint8_t>{data, len}
                               : std::span<const uint8_t>{};
    }
    [[nodiscard]] explicit operator bool() const noexcept { return data != nullptr; }
};

inline void* mallocPreferPsram(std::size_t bytes) noexcept
{
    return cogitor::hal::malloc_place(bytes, cogitor::hal::MemPlace::PreferPsram);
}

inline void* callocPreferPsram(std::size_t count, std::size_t size) noexcept
{
    return cogitor::hal::calloc_place(count, size, cogitor::hal::MemPlace::PreferPsram);
}

inline void free(void* ptr) noexcept { cogitor::hal::free_place(ptr); }

inline bool preferPsram() noexcept { return cogitor::hal::prefer_psram(); }
inline bool hasPsram() noexcept { return cogitor::hal::has_psram(); }

} // namespace bar
