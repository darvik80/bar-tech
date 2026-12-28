#pragma once

/// Small FreeRTOS/esp_timer wrappers with guaranteed create/delete pairing.
///
/// cogitor-iot-sdk deliberately ships no RTOS wrappers: everything runs on one
/// Loop thread. Bar-face still needs worker tasks (Opus encode, playback, esp-sr
/// fetch) and the queues they exchange buffers through, so those live here.
/// State that the Loop owns is never touched from a worker: workers hand off with
/// bar::LoopChannel, which posts into the Loop.

#include <cstddef>
#include <type_traits>

#include "cogitor/hal/mem.hpp"
#include "esp_heap_caps.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/idf_additions.h"
#include "freertos/queue.h"
#include "freertos/semphr.h"
#include "freertos/task.h"

namespace bar {

/// Owns one task. reset() deletes it; a task whose body has returned must be
/// deleted from another task, which is what SessionManager's stop() does.
class Task final {
public:
    Task() = default;
    ~Task() { reset(); }

    Task(const Task&) = delete;
    Task& operator=(const Task&) = delete;

    Task(Task&& other) noexcept : handle_(other.handle_), external_(other.external_)
    {
        other.handle_ = nullptr;
        other.external_ = false;
    }
    Task& operator=(Task&& other) noexcept
    {
        if (this != &other) {
            reset();
            handle_ = other.handle_;
            external_ = other.external_;
            other.handle_ = nullptr;
            other.external_ = false;
        }
        return *this;
    }

    [[nodiscard]] static Task create(TaskFunction_t fn, const char* name,
                                     uint32_t stack_bytes, void* arg,
                                     UBaseType_t priority,
                                     BaseType_t core = tskNO_AFFINITY,
                                     cogitor::hal::MemPlace place =
                                         cogitor::hal::MemPlace::PreferPsram) noexcept
    {
        Task task;
        TaskHandle_t handle = nullptr;
        // Opus encode needs ~28 KB of stack, which does not fit the internal-RAM
        // budget next to esp-sr's models. The TCB itself always stays internal.
        const bool want_psram = place != cogitor::hal::MemPlace::Internal &&
                                cogitor::hal::has_psram();
#if defined(CONFIG_FREERTOS_TASK_CREATE_ALLOW_EXT_MEM) && \
    CONFIG_FREERTOS_TASK_CREATE_ALLOW_EXT_MEM
        if (want_psram &&
            xTaskCreatePinnedToCoreWithCaps(fn, name, stack_bytes, arg, priority,
                                            &handle, core, MALLOC_CAP_SPIRAM) == pdPASS) {
            task.external_ = true;
        }
#endif
        if (handle == nullptr && place != cogitor::hal::MemPlace::Psram &&
            xTaskCreatePinnedToCore(fn, name, stack_bytes, arg, priority, &handle,
                                    core) == pdPASS) {
            task.handle_ = handle;
            return task;
        }
        if (handle != nullptr) {
            task.handle_ = handle;
        }
        return task;
    }

    /// Frees the record of a task that ended by returning from its body.
    static void finishSelf() noexcept { vTaskDelete(nullptr); }

    [[nodiscard]] TaskHandle_t get() const noexcept { return handle_; }
    /// True when the stack came from PSRAM, so a stack overflow shows up as a
    /// cache fault rather than a watchpoint.
    [[nodiscard]] bool usesPsramStack() const noexcept { return external_; }
    explicit operator bool() const noexcept { return handle_ != nullptr; }

    void reset() noexcept
    {
        if (handle_ != nullptr) {
            vTaskDelete(handle_);
            handle_ = nullptr;
            external_ = false;
        }
    }

private:
    TaskHandle_t handle_ = nullptr;
    bool external_ = false;
};

/// Owns one FreeRTOS queue of fixed-size POD items.
template <class T>
class Queue final {
    static_assert(std::is_trivially_copyable_v<T>, "queue items cross tasks by copy");

public:
    Queue() = default;
    ~Queue() { reset(); }

    Queue(const Queue&) = delete;
    Queue& operator=(const Queue&) = delete;

    Queue(Queue&& other) noexcept : handle_(other.handle_) { other.handle_ = nullptr; }
    Queue& operator=(Queue&& other) noexcept
    {
        if (this != &other) {
            reset();
            handle_ = other.handle_;
            other.handle_ = nullptr;
        }
        return *this;
    }

    [[nodiscard]] static Queue create(UBaseType_t length) noexcept
    {
        Queue q;
        if (length > 0) {
            q.handle_ = xQueueCreate(length, static_cast<UBaseType_t>(sizeof(T)));
        }
        return q;
    }

    void adopt(QueueHandle_t handle) noexcept
    {
        reset();
        handle_ = handle;
    }

    QueueHandle_t release() noexcept
    {
        QueueHandle_t h = handle_;
        handle_ = nullptr;
        return h;
    }

    void reset() noexcept
    {
        if (handle_ != nullptr) {
            vQueueDelete(handle_);
            handle_ = nullptr;
        }
    }

    [[nodiscard]] QueueHandle_t get() const noexcept { return handle_; }
    explicit operator bool() const noexcept { return handle_ != nullptr; }

    bool send(const T& item, TickType_t wait = 0) const noexcept
    {
        return handle_ != nullptr &&
               xQueueSend(handle_, &item, wait) == pdTRUE;
    }
    bool sendFront(const T& item, TickType_t wait = 0) const noexcept
    {
        return handle_ != nullptr &&
               xQueueSendToFront(handle_, &item, wait) == pdTRUE;
    }
    bool sendFromIsr(const T& item, BaseType_t* higher_priority) const noexcept
    {
        return handle_ != nullptr &&
               xQueueSendFromISR(handle_, &item, higher_priority) == pdTRUE;
    }
    bool receive(T& out, TickType_t wait = portMAX_DELAY) const noexcept
    {
        return handle_ != nullptr && xQueueReceive(handle_, &out, wait) == pdTRUE;
    }
    bool peek(T& out) const noexcept
    {
        return handle_ != nullptr && xQueuePeek(handle_, &out, 0) == pdTRUE;
    }
    void flush() const noexcept
    {
        if (handle_ != nullptr) {
            xQueueReset(handle_);
        }
    }
    [[nodiscard]] UBaseType_t waiting() const noexcept
    {
        return handle_ != nullptr ? uxQueueMessagesWaiting(handle_) : 0u;
    }

private:
    QueueHandle_t handle_ = nullptr;
};

/// Mutex + guard, so `LockGuard g(mu_)` reads the same as before.
class Mutex final {
public:
    Mutex() noexcept { create(); }
    ~Mutex() { reset(); }

    Mutex(const Mutex&) = delete;
    Mutex& operator=(const Mutex&) = delete;

    bool create() noexcept
    {
        if (handle_ == nullptr) {
            handle_ = xSemaphoreCreateMutex();
        }
        return handle_ != nullptr;
    }
    void reset() noexcept
    {
        if (handle_ != nullptr) {
            vSemaphoreDelete(handle_);
            handle_ = nullptr;
        }
    }
    void lock() const noexcept
    {
        if (handle_ != nullptr) {
            (void)xSemaphoreTake(handle_, portMAX_DELAY);
        }
    }
    void unlock() const noexcept
    {
        if (handle_ != nullptr) {
            (void)xSemaphoreGive(handle_);
        }
    }
    explicit operator bool() const noexcept { return handle_ != nullptr; }

private:
    SemaphoreHandle_t handle_ = nullptr;
};

class LockGuard final {
public:
    explicit LockGuard(const Mutex& mutex) noexcept : mutex_(&mutex) { mutex_->lock(); }
    ~LockGuard() { mutex_->unlock(); }

    LockGuard(const LockGuard&) = delete;
    LockGuard& operator=(const LockGuard&) = delete;

private:
    const Mutex* mutex_ = nullptr;
};

/// Counting/binary semaphore used to gate a bounded buffer pool.
class Semaphore final {
public:
    Semaphore() noexcept = default;
    ~Semaphore() { reset(); }

    Semaphore(const Semaphore&) = delete;
    Semaphore& operator=(const Semaphore&) = delete;

    bool createBinary() noexcept
    {
        if (handle_ == nullptr) {
            handle_ = xSemaphoreCreateBinary();
        }
        return handle_ != nullptr;
    }
    bool createCounting(UBaseType_t max_count) noexcept
    {
        if (handle_ == nullptr) {
            handle_ = xSemaphoreCreateCounting(max_count, 0);
        }
        return handle_ != nullptr;
    }
    void reset() noexcept
    {
        if (handle_ != nullptr) {
            vSemaphoreDelete(handle_);
            handle_ = nullptr;
        }
    }
    [[nodiscard]] bool take(TickType_t wait = portMAX_DELAY) const noexcept
    {
        return handle_ != nullptr && xSemaphoreTake(handle_, wait) == pdTRUE;
    }
    void give() const noexcept
    {
        if (handle_ != nullptr) {
            (void)xSemaphoreGive(handle_);
        }
    }
    explicit operator bool() const noexcept { return handle_ != nullptr; }

private:
    SemaphoreHandle_t handle_ = nullptr;
};

/// esp_timer owner. Periodic callbacks run on the esp_timer task, so they must
/// only hand work to the Loop, never touch Loop-owned state directly.
class Timer final {
public:
    Timer() = default;
    ~Timer() { reset(); }

    Timer(const Timer&) = delete;
    Timer& operator=(const Timer&) = delete;

    Timer(Timer&& other) noexcept : handle_(other.handle_) { other.handle_ = nullptr; }
    Timer& operator=(Timer&& other) noexcept
    {
        if (this != &other) {
            reset();
            handle_ = other.handle_;
            other.handle_ = nullptr;
        }
        return *this;
    }

    [[nodiscard]] bool create(esp_timer_cb_t cb, void* arg,
                              const char* name = "bar_timer") noexcept
    {
        reset();
        const esp_timer_create_args_t args{
            .callback = cb,
            .arg = arg,
            .dispatch_method = ESP_TIMER_TASK,
            .name = name,
            .skip_unhandled_events = true,
        };
        return esp_timer_create(&args, &handle_) == ESP_OK;
    }

    [[nodiscard]] bool startPeriodicUs(uint64_t period_us) noexcept
    {
        return handle_ != nullptr &&
               esp_timer_start_periodic(handle_, period_us) == ESP_OK;
    }
    [[nodiscard]] bool startPeriodicMs(uint64_t period_ms) noexcept
    {
        return startPeriodicUs(period_ms * 1000ull);
    }
    [[nodiscard]] bool startOnceUs(uint64_t timeout_us) noexcept
    {
        return handle_ != nullptr && esp_timer_start_once(handle_, timeout_us) == ESP_OK;
    }
    void stop() noexcept
    {
        if (handle_ != nullptr) {
            esp_timer_stop(handle_);
        }
    }
    void reset() noexcept
    {
        if (handle_ != nullptr) {
            esp_timer_stop(handle_);
            esp_timer_delete(handle_);
            handle_ = nullptr;
        }
    }
    explicit operator bool() const noexcept { return handle_ != nullptr; }

private:
    esp_timer_handle_t handle_ = nullptr;
};

} // namespace bar
