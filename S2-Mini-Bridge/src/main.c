#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_err.h"
#include "lwip/sockets.h"
#include "tusb.h"
#include "bridge.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
void tud_printer_rx_cb(uint8_t itf)
{
    (void)itf;
    schedule_wake();
}

void tud_printer_tx_complete_cb(uint8_t itf)
{
    diag_add(DMA_DONE, 1);
    (void)itf;
    schedule_wake();
}

static void bridge(void *arg)
{
    (void)arg;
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
    schedule_start();
    usb_start();
    radio_start();
    BaseType_t ok = xTaskCreate(bridge, "bridge", 6144, NULL, 5, NULL);
    ESP_ERROR_CHECK(ok == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);
}
