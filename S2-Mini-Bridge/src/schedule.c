#include <stdatomic.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/semphr.h"
#include "lwip/sockets.h"
#include "lwip/sys.h"
#include "tusb.h"
#include "bridge.h"

// ESP-IDF 5.5 uses a per-thread binary semaphore for lwip_select(), as in
// port/esp32xx/vfs_lwip.c. Borrow it only during this task's readiness wait.
// No VFS descriptor tables, heap allocations per wait or callback locks.
#if !LWIP_NETCONN_SEM_PER_THREAD || LWIP_MPU_COMPATIBLE || !CONFIG_FREERTOS_UNICORE
#error This scheduler requires single-core ESP-IDF with per-thread lwIP semaphores
#endif
static _Atomic(SemaphoreHandle_t) waiting;

void schedule_wake(void)
{
    // Called only from the higher-priority TinyUSB task on the single S2 core.
    SemaphoreHandle_t sem = atomic_exchange(&waiting, NULL);
    if (sem) (void)xSemaphoreGive(sem);
}

bool schedule_wait(int fd, bool want_rx, bool want_tx, bool want_usb, bool want_space)
{
    sys_sem_t *slot = sys_thread_sem_get();
    if (!slot || !*slot || fd < 0 || fd >= FD_SETSIZE) {
        vTaskDelay(1);
        return true;
    }
    SemaphoreHandle_t sem = *slot;
    int rc = 0;
    uint64_t idle = ulTaskGetIdleRunTimeCounter();
    atomic_store(&waiting, sem);
    // Recheck both FIFOs with the wakeup armed. No socket API except
    // lwip_select may use the borrowed semaphore until we disarm it.
    if (!(want_usb && tud_printer_read_available()) &&
        !(want_space && tud_printer_write_available())) {
        if (want_rx || want_tx) {
            fd_set rd, wr;
            FD_ZERO(&rd);
            FD_ZERO(&wr);
            if (want_rx) FD_SET(fd, &rd);
            if (want_tx) FD_SET(fd, &wr);
            // IDF adds a guard tick (two ticks on the pure timeout path).
            struct timeval timeout = {.tv_usec = 1000};
            rc = lwip_select(fd + 1, &rd, &wr, NULL, &timeout);
        } else {
            (void)xSemaphoreTake(sem, 1);
        }
    }
    // A USB notification can race with socket readiness or the FIFO
    // recheck. Never let a pending signal escape to the next lwIP call.
    if (!atomic_exchange(&waiting, NULL)) (void)xSemaphoreTake(sem, 0);
    if (rc < 0) {
        vTaskDelay(1);
        return true;
    }
    // Reset the work budget only if idle actually got CPU time.
    return ulTaskGetIdleRunTimeCounter() != idle;
}
