#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_err.h"
#include "esp_system.h"
#include "esp_task_wdt.h"
#include "soc/rtc_cntl_reg.h"
#include "soc/soc.h"
#include "hal/clk_gate_ll.h"
#include "device/dcd.h"
#include "device/usbd_pvt.h"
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

// Run restart outside the control callback, after the host received its ACK.
static TaskHandle_t supervisor;
static esp_task_wdt_user_handle_t usb_watch;
static bool enter_download;

static void usb_shutdown(void)
{
    if (!enter_download) return;
    // An S2 CPU restart leaves DWC2 in TinyUSB's soft-disconnect state.
    // Hand the ROM a reset controller with its bus clock running.
    dcd_int_disable(0);
    periph_ll_reset(PERIPH_USB_MODULE);
    periph_ll_enable_clk_clear_rst(PERIPH_USB_MODULE);
    REG_WRITE(RTC_CNTL_OPTION1_REG, RTC_CNTL_FORCE_DOWNLOAD_BOOT);
}

void maintenance_request(uint8_t op)
{
    xTaskNotify(supervisor, op, eSetValueWithOverwrite);
}

static void usb_progress(void *unused)
{
    (void)unused;
    ESP_ERROR_CHECK(esp_task_wdt_reset_user(usb_watch));
}

void watchdog_progress(void)
{
    static TickType_t last;
    TickType_t now = xTaskGetTickCount();
    if ((TickType_t)(now - last) >= pdMS_TO_TICKS(500)) {
        ESP_ERROR_CHECK(esp_task_wdt_reset());
        last = now;
    }
}

static void bridge(void *arg)
{
    bridge_buffers_t *buffers = arg;
    ESP_ERROR_CHECK(esp_task_wdt_add(NULL));
    for (;;) {
        watchdog_progress();
        bool external = public_pending() || public_holding();
        bool pairing = !external && tud_mounted() && !tud_suspended();
#if !BRIDGE_AP
        if (!pairing) station_end_wait();
#endif
        if (external) {
            public_service();
            vTaskDelay(1);
            continue;
        }
        if (pairing) {
            int fd = peer_socket();
            if (fd >= 0) {
                bool drained = transfer(fd, buffers);
                peer_close(fd, drained);
            }
        }
        if (!public_pending()) vTaskDelay(pdMS_TO_TICKS(BRIDGE_AP ? 100 : 500));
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
    supervisor = xTaskGetCurrentTaskHandle();
    // Shutdown handlers run in reverse order. Let Wi-Fi stop first.
    ESP_ERROR_CHECK(esp_register_shutdown_handler(usb_shutdown));
    usb_start();
    radio_start();
    public_start(buffers);
    // Keep the idle-task check and allow for bounded TCP connect/handshake time.
    esp_task_wdt_config_t wdt = {.timeout_ms = 12000, .idle_core_mask = 1,
                                .trigger_panic = true};
    ESP_ERROR_CHECK(esp_task_wdt_reconfigure(&wdt));
    ESP_ERROR_CHECK(esp_task_wdt_add_user("TinyUSB", &usb_watch));
    BaseType_t ok = xTaskCreate(bridge, "bridge", 6144, buffers, 5, NULL);
    ESP_ERROR_CHECK(ok == pdPASS ? ESP_OK : ESP_ERR_NO_MEM);
    for (;;) {
        // A quiet/disconnected bus is healthy if TinyUSB processes this event.
        usbd_defer_func(usb_progress, NULL, false);
        uint32_t op = 0;
        if (xTaskNotifyWait(0, UINT32_MAX, &op, pdMS_TO_TICKS(1000)) == pdTRUE &&
            (op == REBOOT3 || op == BOOTLOADER3)) {
            vTaskDelay(pdMS_TO_TICKS(50));
            tud_disconnect();
            vTaskDelay(pdMS_TO_TICKS(200));
            enter_download = op == BOOTLOADER3;
            esp_restart();
        }
    }
}

// EP 0x81 has at most one outstanding transfer. Mark ownership before
// submission because completion can preempt the submitting task.
bool __real_usbd_edpt_xfer_fifo(uint8_t, uint8_t, tu_fifo_t *, uint16_t, bool);
bool __wrap_usbd_edpt_xfer_fifo(uint8_t port, uint8_t ep, tu_fifo_t *buf, uint16_t len, bool is_isr)
{
    enum { packet = 64, max_batch = 127 * packet,
           tx_batch = CFG_TUD_PRINTER_TX_EPSIZE, rx_batch = CFG_TUD_PRINTER_RX_EPSIZE };
    _Static_assert(tx_batch > 0 && tx_batch <= max_batch && tx_batch % packet == 0,
                   "Invalid full-speed IN batch");
    _Static_assert(rx_batch > 0 && rx_batch <= max_batch && rx_batch % packet == 0,
                   "Invalid full-speed OUT batch");

    // In slave mode TinyUSB requests the whole FIFO, bypassing xfer_len.
    // A full 8 KiB would need 128 packets. Keep the submitted prefix
    // separate so a new CLAIM can clear the FIFO while an old IN finishes.
    if (ep == 0x81 && len) {
        static _Alignas(4) uint8_t stage[tx_batch];
        if (len > tx_batch) len = tx_batch;
        len = tu_fifo_read_n(buf, stage, len);
        if (len) perf_submit();
        bool accepted = usbd_edpt_xfer(port, ep, stage, len, is_isr);
        if (len && !accepted) {
            // The prefix has left the FIFO. Never continue a partial stream.
            perf_complete(0);
            session_end(END_USB);
        }
        return accepted;
    }

    // TinyUSB arms one OUT packet after claiming the endpoint. Only the
    // reader can free space until submission. DWC2 publishes each packet
    // to this FIFO immediately, so the 1 ms poll sees even a lone full
    // packet before the multi-packet transfer completes.
    if (ep == 0x01 && len == packet) {
        uint16_t space = tu_fifo_remaining(buf);
        len = space >= rx_batch ? rx_batch : space - space % packet;
    }
    return __real_usbd_edpt_xfer_fifo(port, ep, buf, len, is_isr);
}

bool __real_printerd_xfer_cb(uint8_t, uint8_t, xfer_result_t, uint32_t);
bool __wrap_printerd_xfer_cb(uint8_t port, uint8_t ep, xfer_result_t status, uint32_t bytes)
{
    if (ep == 0x81) perf_complete(status == XFER_RESULT_SUCCESS ? bytes : 0);
    return __real_printerd_xfer_cb(port, ep, status, bytes);
}
