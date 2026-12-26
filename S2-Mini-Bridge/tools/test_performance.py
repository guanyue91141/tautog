"""Compile the actual readiness and telemetry code with deterministic I/O."""
from pathlib import Path
import subprocess
import tempfile

src = Path(__file__).resolve().parents[1] / "src"
def body(file):
    return (src / file).read_text(encoding="utf8").split('#include "bridge.h"', 1)[1]

stubs = r"""
#include <stdint.h>
#include <stdbool.h>
#include <stdatomic.h>
#include <assert.h>
#include <string.h>
#define MALLOC_CAP_INTERNAL 1
#define MALLOC_CAP_8BIT 2
#define MALLOC_CAP_DMA 4
#define MALLOC_CAP_SPIRAM 8
#define CONFIG_ESP_DEFAULT_CPU_FREQ_MHZ 240
#define CFG_TUD_PRINTER_TX_BUFSIZE 8192
#define CFG_TUD_PRINTER_TX_EPSIZE 2048
#define portMUX_TYPE int
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) ((void)(p))
#define portEXIT_CRITICAL(p) ((void)(p))
#define pdMS_TO_TICKS(n) (n)
typedef uint32_t TickType_t;
typedef int wifi_second_chan_t;
static uint64_t now, idle;
static uint32_t ticks, count;
static uint64_t esp_timer_get_time(void){return now;}
#define ulTaskGetIdleRunTimeCounter() idle_time()
static uint64_t idle_time(void){return idle;}
#define diag_dma_count() count_dma()
static uint32_t count_dma(void){return count;}
#define xTaskGetTickCount() ticks
#define esp_wifi_get_channel(chan, other) (*(chan)=11, (void)(other))
#define radio_rssi() (-62)
#define heap_caps_get_free_size(caps) (70000+(caps))
#define heap_caps_get_minimum_free_size(caps) (50000+(caps))
#define heap_caps_get_largest_free_block(caps) (30000+(caps))
#define heap_caps_get_total_size(caps) ((caps)==8 ? 2097152 : 0)
#define ESP_OK 0
typedef struct { int max_fds; } esp_vfs_eventfd_config_t;
#define esp_vfs_eventfd_register(cfg) ((cfg)->max_fds-1)
#define eventfd(x,y) 3
typedef unsigned fd_set;
#define FD_SETSIZE 32
#define FD_SET(i,p) (*(p)|=1u<<(i))
#define FD_ZERO(p) (*(p)=0)
#define FD_ISSET(i,p) (*(p)&(1u<<(i)))
struct timeval { int tv_usec; };
static unsigned delays, writes, reads, polls, usb_in, space, mode;
#define vTaskDelay(n) (delays+=(n))
void schedule_wake(void);
static unsigned tud_printer_read_available(void){
    if (mode==3) schedule_wake();
    return usb_in;
}
#define tud_printer_write_available() space
static int mock_write(int fd, uint64_t *v, unsigned n){
    assert(fd==3 && *v==1 && n==8); writes++; return 8;
}
static int mock_read(int fd, uint64_t *v, unsigned n){
    assert(fd==3 && n==8); reads++; *v=1; return 8;
}
void schedule_wake(void);
static int mock_select(int n, fd_set *rd, fd_set *wr, void *err, struct timeval *tv){
    assert(n==8 && FD_ISSET(3,rd) && !err && tv->tv_usec==5000);
    polls++;
    if(mode==1){
        assert(!FD_ISSET(7,rd) && FD_ISSET(7,wr));
        schedule_wake(); schedule_wake();
        return 1;
    }
    assert(FD_ISSET(7,rd) && !FD_ISSET(7,wr));
    *rd=0;
    return mode==2 ? -1 : 0;
}
#define write mock_write
#define read mock_read
#define select mock_select
"""
test = r"""
int main(void){
    assert(schedule_wait(7,true,false,true,false));
    assert(delays==1);
    schedule_start();
    schedule_wake();
    usb_in=1;
    assert(!schedule_wait(7,true,false,true,false));
    usb_in=0; space=1;
    assert(!schedule_wait(7,false,true,false,true));
    assert(!polls && !writes);
    space=0; mode=1;
    assert(!schedule_wait(7,false,true,false,true));
    assert(polls==1 && writes==1 && reads==1);
    mode=3; usb_in=1;
    assert(!schedule_wait(7,true,false,true,false));
    assert(polls==1 && writes==2 && reads==2);
    usb_in=0;
    mode=0; assert(schedule_wait(7,true,false,true,false));
    mode=2; assert(schedule_wait(7,true,false,true,false));
    assert(polls==3 && delays==2 && reads==2 && !armed);
    perf_t out;
    perf_read((uint8_t*)&out);
    assert(!memcmp(out.magic,"PF03",4) && !out.cpu_mhz);
    ticks=UINT32_MAX-500; count=UINT32_MAX-2;
    now=UINT32_MAX-100; idle=now-100;
    perf_start(); perf_sample(false);
    perf_wait(true); now+=50000; perf_wait(false);
    perf_bytes(8000); count+=5;
    ticks+=999; now+=949000; idle+=400000;
    perf_sample(false); perf_read((uint8_t*)&out);
    assert(out.active && !out.elapsed_ms);
    ticks++; now+=1000; perf_sample(false); perf_read((uint8_t*)&out);
    assert(out.active && out.elapsed_ms==1000 && out.idle_permille==400);
    assert(out.psram==2097152 && out.channel==11 && out.rssi==-62);
    assert(out.mean_in==1600 && out.completions==5 && out.wait_ms==50);
    perf_wait(true); now+=10000; perf_sample(true); perf_read((uint8_t*)&out);
    assert(!out.active && out.wait_ms==60);
    perf_start(); perf_sample(true); perf_read((uint8_t*)&out);
    assert(!out.active && !out.wait_ms && !out.mean_in && !out.completions);
    // Advance one complete revolution and five more completions, keeping
    // every individual sample increment strictly smaller than 2^32.
    for(unsigned i=0;i<65536;i++) {
        count+=65536;
        perf_bytes(65536*256);
        ticks+=1000;
        now+=1000000;
        perf_sample(false);
    }
    perf_read((uint8_t*)&out);
    assert(out.completions==0 && out.mean_in==256);
    count+=5; perf_bytes(5*256); perf_sample(true);
    perf_read((uint8_t*)&out);
    assert(out.completions==5 && out.mean_in==256);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "test.exe"
    subprocess.run(["gcc", "-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                   input=stubs + body("schedule.c") + body("performance.c") + test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("USB/TCP readiness, coalescing, fallback and PERF3 counters OK")
