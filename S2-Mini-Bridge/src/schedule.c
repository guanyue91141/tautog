#include <stdatomic.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "tusb.h"
#include "bridge.h"

#if !CONFIG_FREERTOS_UNICORE || CONFIG_FREERTOS_HZ != 1000
#error The S2 bridge requires one CPU and a 1 ms tick
#endif

// This notification belongs exclusively to the permanent bridge task.
// TinyUSB runs at a higher priority on the same core, in task context.
// A burst of completions can wake a given wait at most once.
static _Atomic(TaskHandle_t) waiting;

void schedule_wake(void)
{
    TaskHandle_t task = atomic_exchange(&waiting, NULL);
    if (task) xTaskNotifyGive(task);
}

bool schedule_wait(bool want_usb, bool want_space)
{
    uint64_t idle = ulTaskGetIdleRunTimeCounter();
    // Arm before checking the FIFOs. Never signal lwIP's thread semaphore.
    // Nonblocking socket I/O is retried after at most one tick, even if
    // there are no USB completions. Do not spin when both queues are full.
    if (!want_usb && !want_space) {
        vTaskDelay(1);
        return ulTaskGetIdleRunTimeCounter() != idle;
    }
    atomic_store(&waiting, xTaskGetCurrentTaskHandle());
    if (!(want_usb && tud_printer_read_available()) &&
        !(want_space && tud_printer_write_available())) {
        (void)ulTaskNotifyTake(pdTRUE, 1);
    }
    // The callback can run during a FIFO check or just after a timeout.
    if (!atomic_exchange(&waiting, NULL)) (void)ulTaskNotifyTake(pdTRUE, 0);
    return ulTaskGetIdleRunTimeCounter() != idle;
}
