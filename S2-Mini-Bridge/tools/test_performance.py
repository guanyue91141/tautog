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
#define CFG_TUD_PRINTER_RX_EPSIZE 512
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
#define CONFIG_FREERTOS_HZ 1000
#define CONFIG_FREERTOS_UNICORE 1
#define pdTRUE 1
typedef unsigned *TaskHandle_t;
static unsigned pending, signals, waits, usb_in, space, mode, delays;
static void vTaskDelay(unsigned n){assert(n==1);++delays;idle+=1000;}
static TaskHandle_t xTaskGetCurrentTaskHandle(void){return &pending;}
void schedule_wake(void);
static void xTaskNotifyGive(TaskHandle_t t){
    assert(t==&pending && !pending);
    ++pending;
    ++signals;
}
static unsigned ulTaskNotifyTake(int clear, unsigned wait){
    assert(clear && wait<=1);
    if(wait) {
        ++waits;
        if(mode==1){schedule_wake();schedule_wake();}
        if(mode==5) usb_in=64; // One full OUT packet, no completion yet.
        if(!pending && mode!=4) idle+=1000;
        ++ticks;
    }
    unsigned n=pending;
    pending=0;
    if(wait && mode==2) schedule_wake(); // after timeout
    return n;
}
static unsigned tud_printer_read_available(void){
    if(mode==3) schedule_wake(); // between arm and FIFO check
    return usb_in;
}
#define tud_printer_write_available() space
typedef int xfer_result_t;
#define XFER_RESULT_SUCCESS 0
static bool reject;
enum { END_USB = 7 };
static unsigned usb_errors;
static void session_end(uint8_t cause) { assert(cause == END_USB); ++usb_errors; }
static uint16_t submitted;
typedef uint8_t tu_fifo_t;
static uint16_t rx_space;
#define tu_fifo_remaining(f) ((void)(f),rx_space)
static uint16_t tu_fifo_read_n(tu_fifo_t *f, uint8_t *dst, uint16_t n) {
    (void)f;assert(dst && n && n<=CFG_TUD_PRINTER_TX_EPSIZE);return n;
}
static bool usbd_edpt_xfer(uint8_t p,uint8_t e,uint8_t *b,uint16_t l,bool i){
    assert(!p && e==0x81 && b && l && !i);submitted=l;return !reject;
}
bool __real_usbd_edpt_xfer_fifo(uint8_t p,uint8_t e,uint8_t *b,uint16_t l,bool i){
    assert(e!=0x81 || !l);
    (void)p;(void)e;(void)b;(void)i;submitted=l;return !reject;
}
bool __real_printerd_xfer_cb(uint8_t p,uint8_t e,xfer_result_t r,uint32_t n){
    (void)p;(void)e;(void)r;(void)n;return true;
}
"""
test = r"""
static void submit(uint16_t n){assert(__wrap_usbd_edpt_xfer_fifo(0,0x81,NULL,n,false));}
static void complete(unsigned n){assert(__wrap_printerd_xfer_cb(0,0x81,0,n));}
int main(void){
    schedule_wake();
    usb_in=1;
    assert(!schedule_wait(true,false));
    usb_in=0; space=1;
    assert(!schedule_wait(false,true));
    assert(!waits && !signals && !waiting);
    space=0; mode=1;
    assert(!schedule_wait(false,true));
    assert(waits==1 && signals==1 && !pending && !waiting);
    mode=3; usb_in=1;
    assert(!schedule_wait(true,false));
    assert(waits==1 && signals==2 && !pending && !waiting);
    usb_in=0; mode=2;
    assert(schedule_wait(true,true));
    assert(waits==2 && signals==3 && !pending && !waiting);
    mode=4; assert(!schedule_wait(true,false));
    mode=0;
    for(int i=0;i<1000;i++) assert(schedule_wait(false,false));
    assert(!pending && !waiting && signals==3 && waits==3 && delays==1000);
    mode=5;
    uint32_t before=ticks;
    assert(schedule_wait(true,false));
    assert(usb_in==64 && !schedule_wait(true,false));
    assert(ticks==before+1 && signals==3 && waits==4 && !pending && !waiting);
    usb_in=mode=0;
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
    assert(!usb_errors);
    reject=true;
    assert(!__wrap_usbd_edpt_xfer_fifo(0,0x81,NULL,2048,false));
    assert(!in.pending && usb_errors==1);
    complete(36);
    reject=false;
    for (rx_space=64; rx_space<=8192; ++rx_space) {
        assert(__wrap_usbd_edpt_xfer_fifo(0,0x01,NULL,64,false));
        assert(submitted >= 64 && submitted <= CFG_TUD_PRINTER_RX_EPSIZE && submitted%64 == 0);
        assert(submitted <= rx_space && (submitted == CFG_TUD_PRINTER_RX_EPSIZE || rx_space-submitted < 64));
        assert(!in.pending);
    }
    assert(__wrap_usbd_edpt_xfer_fifo(0,0x01,NULL,0,false));
    assert(!submitted && !in.pending);
    assert(__wrap_usbd_edpt_xfer_fifo(0,0x80,NULL,64,false));
    assert(submitted == 64 && !in.pending);
    submit(8192); assert(submitted==2048 && in.pending); complete(submitted);
    submit(0); assert(!submitted && !in.pending); complete(0);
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
    assert(out.completions==5 && out.mean_in==256 && usb_errors==1);
    return 0;
}
"""
# Check actual supervisor code without initiating a real board reset.
monitor = body("main.c")
supervision = (monitor[monitor.index("static TaskHandle_t supervisor;"):monitor.index("static void bridge(")]
               + "static void supervisor_loop(void){\n"
               + monitor[monitor.index("    ESP_ERROR_CHECK(esp_register_shutdown_handler"):monitor.index("    usb_start();")]
               + monitor[monitor.index("    esp_task_wdt_config_t wdt"):monitor.index("// EP 0x81")])
monitor_stubs = r"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <assert.h>
#include <setjmp.h>
typedef unsigned TaskHandle_t, esp_task_wdt_user_handle_t, TickType_t;
typedef int BaseType_t;
typedef struct { unsigned timeout_ms, idle_core_mask; bool trigger_panic; } esp_task_wdt_config_t;
static unsigned ticks, msg, resets, probes, wait_count, suspended_ms, disconnected, force;
static jmp_buf env;
#define ESP_ERROR_CHECK(x) assert((x)==0)
#define ESP_OK 0
#define ESP_ERR_NO_MEM 1
#define pdPASS 1
#define pdTRUE 1
#define pdMS_TO_TICKS(n) (n)
#define xTaskCreate(fn,name,stack,arg,prio,out) pdPASS
#define xTaskGetTickCount() ticks
#define esp_task_wdt_reset() (++resets, 0)
#define esp_task_wdt_add_user(n,u) (*(u)=7, 0)
#define esp_task_wdt_reset_user(u) (assert((u)==7), ++probes, 0)
#define esp_task_wdt_reconfigure(c) (assert((c)->timeout_ms==12000 && (c)->idle_core_mask==1 && (c)->trigger_panic),0)
#define xTaskNotify(h,o,m) (assert((h)==1), msg=(o))
#define usbd_defer_func(f,a,isr) f(a)
#define vTaskDelay(n) (suspended_ms+=(n))
#define tud_disconnect() (assert(suspended_ms==50), ++disconnected)
static unsigned usb_step;
static void (*shutdown_cb)(void);
#define esp_register_shutdown_handler(f) (shutdown_cb=(f), 0)
#define dcd_int_disable(port) (assert((port)==0 && disconnected && suspended_ms==250 && usb_step==0), ++usb_step)
#define PERIPH_USB_MODULE 7
#define periph_ll_reset(p) (assert((p)==PERIPH_USB_MODULE && usb_step==1), ++usb_step)
#define periph_ll_enable_clk_clear_rst(p) (assert((p)==PERIPH_USB_MODULE && usb_step==2), ++usb_step)
#define RTC_CNTL_OPTION1_REG 9
#define RTC_CNTL_FORCE_DOWNLOAD_BOOT 1
#define REG_WRITE(r,b) (assert((r)==9 && (b)==1 && usb_step==3), ++force)
#define esp_restart() (shutdown_cb(), longjmp(env,1))
static int xTaskNotifyWait(unsigned start, unsigned end, uint32_t *op, unsigned timeout) {
    assert(start==0 && end==UINT32_MAX && timeout==1000 && ++wait_count<=3);
    *op = wait_count==3 ? msg : 0xff;
    return wait_count>1;
}
"""
monitor_test = r"""
int main(void) {
    supervisor=1;
    ticks=499;watchdog_progress();assert(!resets);
    ticks=500;watchdog_progress();watchdog_progress();assert(resets==1);
    ticks=UINT32_MAX-200;watchdog_progress();
    ticks=299;watchdog_progress();assert(resets==3);
    maintenance_request(REBOOT3);
    if(!setjmp(env)) supervisor_loop();
    assert(probes==3 && !usb_step && !force && disconnected==1 && suspended_ms==250);
    wait_count=suspended_ms=disconnected=0;
    maintenance_request(BOOTLOADER3);
    if(!setjmp(env)) supervisor_loop();
    assert(probes==6 && usb_step==3 && force==1 && disconnected==1 && suspended_ms==250);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "supervisor.exe"
    header = (src / "bridge.h").read_text(encoding="utf8").replace("#pragma once","")
    subprocess.run(["gcc", "-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                   input=header + monitor_stubs + supervision + monitor_test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("Supervisor watchdog setup, idle USB probes, restart ordering and download flag OK")

    exe = Path(tmp) / "test.exe"
    subprocess.run(["gcc", "-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                   input=stubs + body("schedule.c") + body("performance.c") + "\nbool __real_usbd_edpt_xfer_fifo" +
                         body("main.c").split("bool __real_usbd_edpt_xfer_fifo", 1)[1] + test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("USB task notifications, coalescing, timeout races and PERF3 counters OK")
