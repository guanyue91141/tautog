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
#define esp_clk_cpu_freq() 240000000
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
static uint32_t ticks;
static uint64_t esp_timer_get_time(void){return now;}
#define ulTaskGetIdleRunTimeCounter() idle_time()
static uint64_t idle_time(void){return idle;}
#define xTaskGetTickCount() ticks
#define esp_wifi_get_channel(chan, other) (*(chan)=11, (void)(other))
#define radio_rssi() (-62)
#define heap_caps_get_free_size(caps) (70000+(caps))
#define heap_caps_get_minimum_free_size(caps) (50000+(caps))
#define heap_caps_get_largest_free_block(caps) (30000+(caps))
#define heap_caps_get_total_size(caps) ((caps)==8 ? 2097152 : 0)
#define LWIP_NETCONN_SEM_PER_THREAD 1
#define CONFIG_FREERTOS_UNICORE 1
typedef unsigned fd_set;
#define FD_SETSIZE 32
#define FD_SET(i,p) (*(p)|=1u<<(i))
#define FD_ZERO(p) (*(p)=0)
#define FD_ISSET(i,p) (*(p)&(1u<<(i)))
struct timeval { int tv_usec; };
static unsigned delays, signals, polls, usb_in, space, mode;
#define vTaskDelay(n) (delays+=(n))
typedef unsigned *SemaphoreHandle_t;
typedef SemaphoreHandle_t sys_sem_t;
static unsigned ready;
static sys_sem_t sem=&ready;
static sys_sem_t *sys_thread_sem_get(void){return &sem;}
static int xSemaphoreGive(sys_sem_t s){signals++;*s=1;return 1;}
static int xSemaphoreTake(sys_sem_t s, unsigned wait){
    if(wait && !*s) idle+=1000;
    int ret=*s;*s=0;return ret;
}
void schedule_wake(void);
static unsigned tud_printer_read_available(void){
    if(mode==3) schedule_wake();
    return usb_in;
}
#define tud_printer_write_available() space
static int lwip_select(int n, fd_set *rd, fd_set *wr, void *err, struct timeval *tv){
    assert(n==8 && !err && tv->tv_usec==1000);
    polls++;
    if(mode==1){
        assert(!FD_ISSET(7,rd) && FD_ISSET(7,wr));
        schedule_wake(); schedule_wake();
        return 1;
    }
    assert(FD_ISSET(7,rd) && !FD_ISSET(7,wr));
    if(mode==2) return -1;
    ticks++;
    if(mode==4) return 1; // crosses tick without running idle
    idle+=1000;return 1;
}
typedef int xfer_result_t;
#define XFER_RESULT_SUCCESS 0
static bool reject;
bool __real_usbd_edpt_xfer(uint8_t p,uint8_t e,uint8_t *b,uint16_t l,bool i){
    (void)p;(void)e;(void)b;(void)l;(void)i;return !reject;
}
bool __real_printerd_xfer_cb(uint8_t p,uint8_t e,xfer_result_t r,uint32_t n){
    (void)p;(void)e;(void)r;(void)n;return true;
}
"""
test = r"""
static void submit(uint16_t n){assert(__wrap_usbd_edpt_xfer(0,0x81,NULL,n,false));}
static void complete(unsigned n){assert(__wrap_printerd_xfer_cb(0,0x81,0,n));}
int main(void){
    assert(schedule_wait(32,true,false,true,false));
    assert(delays==1);
    schedule_wake();
    usb_in=1;
    assert(!schedule_wait(7,true,false,true,false));
    usb_in=0; space=1;
    assert(!schedule_wait(7,false,true,false,true));
    assert(!polls && !signals);
    space=0; mode=1;
    assert(!schedule_wait(7,false,true,false,true));
    assert(polls==1 && signals==1 && !ready);
    mode=3; usb_in=1;
    assert(!schedule_wait(7,true,false,true,false));
    assert(polls==1 && signals==2 && !ready);
    usb_in=0;
    mode=0; assert(schedule_wait(7,false,false,true,true));
    assert(polls==1);
    mode=2; assert(schedule_wait(7,true,false,true,false));
    assert(delays==2 && !waiting);
    mode=4; assert(!schedule_wait(7,true,false,true,false));
    mode=0;
    for(int i=0;i<100;i++)
        for(int ms=0;ms<4;ms++) assert(schedule_wait(7,true,false,true,false));
    perf_t out;
    perf_read((uint8_t*)&out);
    assert(!memcmp(out.magic,"PF03",4) && !out.cpu_mhz);
    ticks=UINT32_MAX-500;
    now=UINT32_MAX-100; idle=now-100;
    perf_start(); perf_sample(false);
    perf_wait(true); now+=50000; perf_wait(false);
    for(int i=0;i<5;i++){submit(1600);complete(1600);}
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
    submit(36); perf_start(); complete(36);  // previous sync
    reject=true;
    assert(!__wrap_usbd_edpt_xfer(0,0x81,NULL,2048,false));
    assert(!in.pending);
    complete(36);
    reject=false;
    submit(2048); complete(2048);
    submit(0); complete(0);
    submit(128); assert(__wrap_printerd_xfer_cb(0,0x81,1,128));
    submit(2048); // queued, not complete at end
    perf_sample(true); perf_read((uint8_t*)&out);
    assert(out.mean_in==2048 && out.completions==1);
    perf_start(); complete(2048); // old generation
    perf_sample(true); perf_read((uint8_t*)&out);
    assert(!out.mean_in && !out.completions);
    perf_start();
    in.count=UINT32_MAX;
    in.bytes=in.count*256;
    for(int i=0;i<6;i++){ submit(256);complete(256); }
    perf_sample(true); perf_read((uint8_t*)&out);
    assert(out.completions==5 && out.mean_in==256);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "test.exe"
    subprocess.run(["gcc", "-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                   input=stubs + body("schedule.c") + body("performance.c") + "\nbool __real_usbd_edpt_xfer" +
                         body("main.c").split("bool __real_usbd_edpt_xfer", 1)[1] + test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("USB/TCP readiness, coalescing, fallback and PERF3 counters OK")
