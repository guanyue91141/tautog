#include <string.h>
#include "freertos/FreeRTOS.h"
#include "bridge.h"

static portMUX_TYPE guard = portMUX_INITIALIZER_UNLOCKED;
static struct {
    char version[16];
    uint32_t counters[12];
} diag = {.version = BRIDGE_VERSION};
_Static_assert(sizeof(diag) == 64, "diagnostic wire format");

void diag_add(unsigned index, uint32_t n)
{
    portENTER_CRITICAL(&guard);
    diag.counters[index] += n;
    portEXIT_CRITICAL(&guard);
}
void diag_set(unsigned index, uint32_t n)
{
    portENTER_CRITICAL(&guard);
    diag.counters[index] = n;
    portEXIT_CRITICAL(&guard);
}
void diag_peak(uint32_t n)
{
    portENTER_CRITICAL(&guard);
    if (diag.counters[USB_PEAK] < n) diag.counters[USB_PEAK] = n;
    portEXIT_CRITICAL(&guard);
}
void diag_read(uint8_t *data)
{
    portENTER_CRITICAL(&guard);
    memcpy(data, &diag, sizeof(diag));
    portEXIT_CRITICAL(&guard);
}

uint32_t diag_dma_count(void)
{
    portENTER_CRITICAL(&guard);
    uint32_t count = diag.counters[DMA_DONE];
    portEXIT_CRITICAL(&guard);
    return count;
}
