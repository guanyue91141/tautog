#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_timer.h"
#include "esp_heap_caps.h"
#include "nvs.h"
#include "esp_system.h"
#include "tusb.h"
#include "bridge.h"

// One bounded, non-payload record. EP0 only touches RAM. The bridge task
// performs NVS I/O after dropping the generation, before allowing a new claim.
typedef struct {
    char magic[4];
    uint32_t number, reason, uptime_ms, setup, ack, ack_age_ms, acks;
    uint32_t sent, received, tx_pending, rx_pending, in_done, min_internal;
    uint32_t reconnect, storage;
} fault_t;
_Static_assert(sizeof(fault_t) == 64, "FAULT3 size");
enum { EMPTY, SAVED, WRITE_ERROR, THROTTLED, READ_ERROR };
static fault_t record = {.magic = "UF03"};
static portMUX_TYPE fault_guard = portMUX_INITIALIZER_UNLOCKED;
static uint32_t setup_op, ack_op, ack_count;
static int64_t ack_us, next_save_us;

// These codes belong only to FAULT, never to the live session state.
enum { TASK_WDT_RESET = 12, INT_WDT_RESET, OTHER_WDT_RESET, PANIC_RESET, BROWNOUT_RESET };

static bool transfer_fault(uint32_t reason)
{
    return reason == END_ABORT || reason == END_TCP_ERROR || reason == END_EXPIRED || reason == END_DRAIN_TIMEOUT ||
           reason == END_USB_STALL || reason == END_TCP_STALL;
}

static void load_fault(void)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open("s2_fault", NVS_READONLY, &h);
    if (err == ESP_ERR_NVS_NOT_FOUND) return;
    if (err == ESP_OK) {
        fault_t saved;
        size_t len = sizeof(saved);
        err = nvs_get_blob(h, "last", &saved, &len);
        nvs_close(h);
        if (err == ESP_ERR_NVS_NOT_FOUND) return;
        if (err == ESP_OK && len == sizeof(saved) && saved.storage == SAVED &&
            !memcmp(saved.magic, record.magic, sizeof(record.magic)) &&
            (transfer_fault(saved.reason) ||
             (saved.reason >= TASK_WDT_RESET && saved.reason <= BROWNOUT_RESET)) &&
            saved.setup <= UINT8_MAX && saved.ack <= UINT8_MAX &&
            saved.tx_pending <= BRIDGE_BUFFER && saved.rx_pending <= BRIDGE_BUFFER &&
            (!saved.reconnect || (saved.reconnect == 1 && saved.reason == END_EXPIRED))) {
            record = saved;
            return;
        }
    }
    record.storage = READ_ERROR;
}

void fault_control(uint8_t op, bool ack)
{
    portENTER_CRITICAL(&fault_guard);
    if (ack) {
        ack_op = op;
        ack_us = esp_timer_get_time();
        ++ack_count;
    } else {
        setup_op = op;
    }
    portEXIT_CRITICAL(&fault_guard);
}

void fault_read(uint8_t *data)
{
    portENTER_CRITICAL(&fault_guard);
    memcpy(data, &record, sizeof(record));
    portEXIT_CRITICAL(&fault_guard);
}

static bool save_fault(const fault_t *fault)
{
    nvs_handle_t h;
    if (nvs_open("s2_fault", NVS_READWRITE, &h) != ESP_OK) return false;
    bool ok = nvs_set_blob(h, "last", fault, sizeof(*fault)) == ESP_OK &&
              nvs_commit(h) == ESP_OK;
    nvs_close(h);
    return ok;
}

// Persist the reset cause on the next boot, never write NVS from the panic handler.
// A normal boot or requested restart leaves the previous fault intact.
void fault_init(void)
{
    load_fault();
    uint32_t reason;
    switch (esp_reset_reason()) {
    case ESP_RST_TASK_WDT: reason = TASK_WDT_RESET; break;
    case ESP_RST_INT_WDT: reason = INT_WDT_RESET; break;
    case ESP_RST_WDT: reason = OTHER_WDT_RESET; break;
    case ESP_RST_PANIC: reason = PANIC_RESET; break;
    case ESP_RST_BROWNOUT: reason = BROWNOUT_RESET; break;
    default: return;
    }
    fault_t f = {.magic = "UF03", .number = record.number + 1, .reason = reason,
                 .storage = SAVED};
    if (!save_fault(&f)) f.storage = WRITE_ERROR;
    record = f;
    next_save_us = esp_timer_get_time() + 60000000;
}

void fault_finish(uint8_t reason, uint32_t tx_pending, uint32_t rx_pending)
{
    if (!transfer_fault(reason)) return;

    uint32_t diag[16];
    diag_read((uint8_t *)diag);
    fault_t f = {
        .magic = "UF03", .number = record.number + 1, .reason = reason,
        .sent = diag[4 + TCP_TX], .received = diag[4 + TCP_RX],
        .tx_pending = tx_pending, .rx_pending = rx_pending, .in_done = diag[4 + IN_DONE],
        .min_internal = heap_caps_get_minimum_free_size(MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT)
    };
    portENTER_CRITICAL(&fault_guard);
    int64_t now = esp_timer_get_time();
    f.uptime_ms = (uint32_t)(now / 1000);
    f.setup = setup_op;
    f.ack = ack_op;
    f.acks = ack_count;
    f.ack_age_ms = (uint32_t)((now - ack_us) / 1000);
    portEXIT_CRITICAL(&fault_guard);

    // A timed-out host cannot issue a reset over an unresponsive EP0.
    // Pulse the pull-up once, only after lease expiry with a silent EP0.
    // A live status reader, suspended port or ordinary close needs no reset.
    f.reconnect = reason == END_EXPIRED && f.ack_age_ms >= 4000 &&
                  tud_mounted() && !tud_suspended() && tud_disconnect();
    // Finish any flash write before the host starts enumerating EP0 again.
    if (now >= next_save_us) {
        next_save_us = now + 60000000;
        f.storage = SAVED;
        if (!save_fault(&f)) f.storage = WRITE_ERROR;
    } else {
        f.storage = THROTTLED;
    }
    portENTER_CRITICAL(&fault_guard);
    record = f;
    portEXIT_CRITICAL(&fault_guard);
    if (f.reconnect) {
        vTaskDelay(pdMS_TO_TICKS(150));
        tud_connect();
    }
}
