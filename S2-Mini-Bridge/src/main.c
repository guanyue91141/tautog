#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_err.h"
#include "esp_heap_caps.h"
#include "esp_psram.h"
#include "nvs_flash.h"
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
    diag_add(IN_DONE, 1);
    (void)itf;
    schedule_wake();
}

static void bridge(void *arg)
{
    bridge_buffers_t *buffers = arg;
    for (;;) {
        if (tud_mounted() && !tud_suspended()) {
            int fd = peer_socket();
            if (fd >= 0) {
                bool drained = transfer(fd, buffers);
                peer_close(fd, drained);
            }
        }
        vTaskDelay(pdMS_TO_TICKS(BRIDGE_AP ? 100 : 500));
    }
}

void app_main(void)
{
    // Allocate once, before Wi-Fi starts. Never borrow internal DMA RAM for these queues.
    ESP_ERROR_CHECK(esp_psram_get_size() >= 2 * 1024 * 1024 ? ESP_OK : ESP_ERR_INVALID_SIZE);
    bridge_buffers_t *buffers = heap_caps_malloc(sizeof(*buffers), MALLOC_CAP_SPIRAM | MALLOC_CAP_8BIT);
    ESP_ERROR_CHECK(buffers ? ESP_OK : ESP_ERR_NO_MEM);
    ESP_ERROR_CHECK(nvs_flash_init());
    fault_init();
    usb_start();
    radio_start();
    BaseType_t ok = xTaskCreate(bridge, "bridge", 6144, buffers, 5, NULL);
    ESP_ERROR_CHECK(ok == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);
}

// EP 0x81 has at most one outstanding transfer. Mark ownership before
// submission because completion can preempt the submitting task.
bool __real_usbd_edpt_xfer(uint8_t, uint8_t, uint8_t *, uint16_t, bool);
bool __wrap_usbd_edpt_xfer(uint8_t port, uint8_t ep, uint8_t *buf, uint16_t len, bool is_isr)
{
    bool tracked = ep == 0x81 && len;
    if (tracked) perf_submit();
    bool accepted = __real_usbd_edpt_xfer(port, ep, buf, len, is_isr);
    if (tracked && !accepted) perf_complete(0);
    return accepted;
}

bool __real_printerd_xfer_cb(uint8_t, uint8_t, xfer_result_t, uint32_t);
bool __wrap_printerd_xfer_cb(uint8_t port, uint8_t ep, xfer_result_t status, uint32_t bytes)
{
    if (ep == 0x81) perf_complete(status == XFER_RESULT_SUCCESS ? bytes : 0);
    return __real_printerd_xfer_cb(port, ep, status, bytes);
}
