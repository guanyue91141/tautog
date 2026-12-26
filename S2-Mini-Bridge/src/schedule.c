#include <stdatomic.h>
#include <unistd.h>
#include <sys/select.h>
#include "esp_vfs_eventfd.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "tusb.h"
#include "bridge.h"

// One descriptor for the lifetime of the device. TinyUSB callbacks run
// in task context. Never allocate, poll TCP or touch a FIFO in a callback.
static int usb_event = -1;
static atomic_bool armed;

void schedule_start(void)
{
    esp_vfs_eventfd_config_t cfg = {.max_fds = 1};
    if (esp_vfs_eventfd_register(&cfg) == ESP_OK)
        usb_event = eventfd(0, 0);
}

void schedule_wake(void)
{
    if (atomic_exchange(&armed, false)) {
        uint64_t value = 1;
        (void)write(usb_event, &value, sizeof(value));
    }
}

void schedule_wait(int fd, bool want_rx, bool want_tx, bool want_usb, bool want_space)
{
    if (usb_event < 0 || usb_event >= FD_SETSIZE || fd < 0 || fd >= FD_SETSIZE) {
        vTaskDelay(1);
        return;
    }
    fd_set rd, wr;
    FD_ZERO(&rd);
    FD_ZERO(&wr);
    FD_SET(usb_event, &rd);
    if (want_rx) FD_SET(fd, &rd);
    if (want_tx) FD_SET(fd, &wr);
    // Recheck after arming so completion between polling and select cannot
    // cost a timeout. Don't watch TCP RX while the USB destination is full.
    atomic_store(&armed, true);
    if ((want_usb && tud_printer_read_available()) ||
        (want_space && tud_printer_write_available())) {
        atomic_store(&armed, false);
        return;
    }
    struct timeval timeout = {.tv_usec = 5000};
    int n = select((fd > usb_event ? fd : usb_event) + 1, &rd, &wr, NULL, &timeout);
    atomic_store(&armed, false);
    if (n < 0) {
        vTaskDelay(1);
    } else if (n && FD_ISSET(usb_event, &rd)) {
        uint64_t value;
        (void)read(usb_event, &value, sizeof(value));
    }
}
