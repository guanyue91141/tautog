#include <string.h>
#include "esp_timer.h"
#include "esp_heap_caps.h"
#include "esp_wifi.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "bridge.h"

// Only the bridge task updates the accumulator. Publish a complete snapshot
// to EP0, retaining the final result across idle TCP reconnects.
typedef struct {
    char magic[4];
    uint32_t active, elapsed_ms, idle_permille, cpu_mhz;
    uint32_t free_internal, min_internal, largest_dma, psram, channel;
    int32_t rssi;
    uint32_t mean_in, completions, wait_ms, fifo, batch;
} perf_t;
_Static_assert(sizeof(perf_t) == 64, "PERF3 size");
static portMUX_TYPE perf_guard = portMUX_INITIALIZER_UNLOCKED;
static perf_t published = {.magic = "PF03"};
static struct {
    uint64_t start, idle, wait_start, wait_us, bytes, completions;
    uint32_t dma;
    TickType_t sampled;
    bool waiting;
} metrics;

void perf_wait(bool waiting)
{
    uint64_t now = esp_timer_get_time();
    if (waiting) metrics.wait_start = now;
    else if (metrics.waiting) metrics.wait_us += now - metrics.wait_start;
    metrics.waiting = waiting;
}

void perf_bytes(uint32_t n)
{
    metrics.bytes += n;
}

void perf_start(void)
{
    memset(&metrics, 0, sizeof(metrics));
    metrics.start = esp_timer_get_time();
    metrics.idle = ulTaskGetIdleRunTimeCounter();
    metrics.dma = diag_dma_count();
    metrics.sampled = xTaskGetTickCount() - pdMS_TO_TICKS(1000);
}

void perf_sample(bool final)
{
    TickType_t tick = xTaskGetTickCount();
    if (!final && (TickType_t)(tick - metrics.sampled) < pdMS_TO_TICKS(1000)) return;
    metrics.sampled = tick;
    uint64_t now = esp_timer_get_time();
    uint64_t elapsed = now - metrics.start;
    uint64_t idle = ulTaskGetIdleRunTimeCounter() - metrics.idle;
    // The device counter wraps. Accumulate per-sample deltas so a session
    // can span any number of full 32-bit turns without skewing the mean.
    uint32_t current = diag_dma_count();
    metrics.completions += (uint32_t)(current - metrics.dma);
    metrics.dma = current;
    uint64_t count = metrics.completions;
    uint64_t waiting = metrics.wait_us + (metrics.waiting ? now - metrics.wait_start : 0);
    uint8_t channel = 0;
    wifi_second_chan_t secondary;
    esp_wifi_get_channel(&channel, &secondary);
    int rssi = radio_rssi();
    const uint32_t caps = MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT;
    perf_t next = {
        .magic = "PF03", .active = !final, .elapsed_ms = elapsed / 1000,
        .idle_permille = elapsed ? (idle >= elapsed ? 1000 : idle * 1000 / elapsed) : 0,
        .cpu_mhz = CONFIG_ESP_DEFAULT_CPU_FREQ_MHZ,
        .free_internal = heap_caps_get_free_size(caps),
        .min_internal = heap_caps_get_minimum_free_size(caps),
        .largest_dma = heap_caps_get_largest_free_block(MALLOC_CAP_DMA | MALLOC_CAP_INTERNAL),
        .psram = heap_caps_get_total_size(MALLOC_CAP_SPIRAM),
        .channel = channel, .rssi = rssi,
        .mean_in = count ? metrics.bytes / count : 0, .completions = (uint32_t)count,
        .wait_ms = waiting / 1000,
        .fifo = CFG_TUD_PRINTER_TX_BUFSIZE, .batch = CFG_TUD_PRINTER_TX_EPSIZE,
    };
    portENTER_CRITICAL(&perf_guard);
    published = next;
    portEXIT_CRITICAL(&perf_guard);
}

void perf_read(uint8_t *data)
{
    portENTER_CRITICAL(&perf_guard);
    memcpy(data, &published, sizeof(published));
    portEXIT_CRITICAL(&perf_guard);
}
