#include "stdatomic.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_err.h"
#include "lwip/sockets.h"
#include "tusb.h"
#include "bridge.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
// TinyUSB invokes these callbacks from its task, not an ISR. Only the
// permanent bridge task touches the FIFOs. Coalesce wakeups across a burst.
static _Atomic(TaskHandle_t) bridge_task;
static void wake_bridge(void)
{
    TaskHandle_t task = atomic_load(&bridge_task);
    if (task) xTaskNotifyGive(task);
}

void tud_printer_rx_cb(uint8_t itf)
{
    (void)itf;
    wake_bridge();
}

void tud_printer_tx_complete_cb(uint8_t itf)
{
    diag_add(DMA_DONE, 1);
    (void)itf;
    wake_bridge();
}

static void bridge(void *arg)
{
    (void)arg;
    atomic_store(&bridge_task, xTaskGetCurrentTaskHandle());
    for (;;) {
        if (tud_mounted() && !tud_suspended()) {
            int fd = peer_socket();
            if (fd >= 0) {
                transfer(fd);
                close(fd);
            }
        }
        vTaskDelay(pdMS_TO_TICKS(BRIDGE_AP ? 100 : 500));
    }
}

void app_main(void)
{
    usb_start();
    radio_start();
    BaseType_t ok = xTaskCreate(bridge, "bridge", 6144, NULL, 5, NULL);
    ESP_ERROR_CHECK(ok == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);
}
