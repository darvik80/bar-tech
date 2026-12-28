#pragma once

/// Thread-safe hand-off of typed events onto the cogitor::Loop thread.
///
/// Replaces embed::Signal/embed::Slot, which rode on esp_event and delivered on
/// the framework event loop. cogitor-iot-sdk keeps one Loop thread as the only
/// owner of application state, so producers (esp-sr fetch, playback, esp_timer)
/// queue a message here and the handler runs inside Loop::step().

#include <cstddef>
#include <type_traits>

#include "cogitor/core/function_ref.hpp"
#include "cogitor/core/loop.hpp"
#include "freertos/FreeRTOS.h"
#include "freertos/portmacro.h"

namespace bar {

template <class T, std::size_t Depth = 8, std::size_t Listeners = 4>
class LoopChannel final {
    static_assert(std::is_trivially_copyable_v<T>, "channel items are queued by copy");
    static_assert(Depth > 0 && Depth < 0x80, "channel ring size");
    static_assert(Listeners > 0 && Listeners < 0x80, "channel listener count");

public:
    static constexpr uint8_t kDepth = static_cast<uint8_t>(Depth);
    using Handler = void (*)(const T& msg, void* ctx);

    explicit LoopChannel(cogitor::Loop& loop) noexcept : loop_(loop) {}

    LoopChannel(const LoopChannel&) = delete;
    LoopChannel& operator=(const LoopChannel&) = delete;

    /// Register a listener. Must run before Loop::run() or from the Loop thread:
    /// the slot table is only read on the Loop thread.
    bool listen(Handler fn, void* ctx = nullptr) noexcept
    {
        if (fn == nullptr || listener_count_ >= Listeners) {
            return false;
        }
        listeners_[listener_count_++] = Listener{fn, ctx};
        return true;
    }

    bool ignore(Handler fn) noexcept
    {
        for (uint8_t i = 0; i < listener_count_; ++i) {
            if (listeners_[i].fn == fn) {
                for (uint8_t k = i + 1; k < listener_count_; ++k) {
                    listeners_[k - 1] = listeners_[k];
                }
                --listener_count_;
                return true;
            }
        }
        return false;
    }

    /// Producer side: safe from any task and from an ISR. false means the message
    /// was dropped (ring full, or no Loop post slot left to wake the drain).
    bool emit(const T& msg) noexcept
    {
        bool queued = false;
        bool arm = false;
        portENTER_CRITICAL_SAFE(&lock_);
        if (count_ < kDepth) {
            ring_[tail_] = msg;
            tail_ = static_cast<uint8_t>((tail_ + 1u) % kDepth);
            ++count_;
            queued = true;
            if (!draining_) {
                draining_ = true;
                arm = true;
            }
        }
        portEXIT_CRITICAL_SAFE(&lock_);
        if (arm && !loop_.post(cogitor::bind<&LoopChannel::drain>(this))) {
            portENTER_CRITICAL_SAFE(&lock_);
            draining_ = false;
            portEXIT_CRITICAL_SAFE(&lock_);
            queued = false;
        }
        return queued;
    }

    [[nodiscard]] uint8_t pending() const noexcept
    {
        portENTER_CRITICAL_SAFE(&lock_);
        const uint8_t n = count_;
        portEXIT_CRITICAL_SAFE(&lock_);
        return n;
    }

    /// Runs on the Loop thread. Clears `draining_` only once the ring is observed
    /// empty under the same lock, so an emit that races with the last dispatch
    /// cannot be left without a wake-up.
    void drain() noexcept
    {
        for (;;) {
            T msg{};
            bool have = false;
            portENTER_CRITICAL_SAFE(&lock_);
            if (count_ > 0) {
                msg = ring_[head_];
                head_ = static_cast<uint8_t>((head_ + 1u) % kDepth);
                --count_;
                have = true;
            } else {
                draining_ = false;
            }
            portEXIT_CRITICAL_SAFE(&lock_);
            if (!have) {
                return;
            }
            for (uint8_t i = 0; i < listener_count_; ++i) {
                listeners_[i].fn(msg, listeners_[i].ctx);
            }
        }
    }

private:
    struct Listener {
        Handler fn = nullptr;
        void* ctx = nullptr;
    };

    cogitor::Loop& loop_;
    mutable portMUX_TYPE lock_ = portMUX_INITIALIZER_UNLOCKED;
    T ring_[Depth]{};
    Listener listeners_[Listeners]{};
    uint8_t head_ = 0;
    uint8_t tail_ = 0;
    uint8_t count_ = 0;
    uint8_t listener_count_ = 0;
    bool draining_ = false;
};

} // namespace bar
