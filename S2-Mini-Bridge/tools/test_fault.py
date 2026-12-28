"""Exercise actual fault capture, USB recovery gates and NVS retention with a fake clock."""
from pathlib import Path
import subprocess
import tempfile

src = Path(__file__).resolve().parents[1] / "src"
header = (src / "bridge.h").read_text(encoding="utf8").replace("#pragma once", "")
body = (src / "fault.c").read_text(encoding="utf8").split('#include "bridge.h"', 1)[1]
stubs = r"""
#include <string.h>
#include <assert.h>
enum { ESP_RST_POWERON, ESP_RST_TASK_WDT, ESP_RST_INT_WDT, ESP_RST_WDT, ESP_RST_PANIC, ESP_RST_BROWNOUT };
static int reset;
static int esp_reset_reason(void) { return reset; }
#define NVS_READONLY 0
#define NVS_READWRITE 1
#define ESP_OK 0
#define ESP_ERR_NVS_NOT_FOUND 1
#define portMUX_TYPE int
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) do { assert(!(*(p))); ++(*(p)); } while (0)
#define portEXIT_CRITICAL(p) do { assert(*(p)==1); --(*(p)); } while (0)
#define pdMS_TO_TICKS(n) (n)
#define MALLOC_CAP_INTERNAL 1
#define MALLOC_CAP_8BIT 2
typedef int nvs_handle_t, esp_err_t;
static uint8_t rom[64], staging[64];
static uint32_t writes, disconnects, connects, pauses, failure;
static bool present, suspended, mounted=true;
static int64_t us;
static int64_t esp_timer_get_time(void){return us;}
static uint32_t heap_caps_get_minimum_free_size(int caps){assert(caps==3);return 87500;}
static bool tud_mounted(void){return mounted;}
static bool tud_suspended(void){return suspended;}
static bool tud_disconnect(void){++disconnects;return true;}
static void tud_connect(void){assert(disconnects==connects+1);++connects;}
static void vTaskDelay(int ms){assert(ms==150 && pauses<disconnects);++pauses;}
void diag_read(uint8_t *p){
    uint32_t diag[16]={0};
    diag[4+IN_DONE]=888888;
    diag[4+TCP_TX]=12345;
    diag[4+TCP_RX]=654;
    memcpy(p,diag,sizeof(diag));
}
static int nvs_open(const char *name,int mode,int *h){
    assert(!strcmp(name,"s2_fault"));
    assert(mode==0 || mode==1);
    *h=mode+1;
    if(failure==1)return -1;
    return mode==0 && !present ? ESP_ERR_NVS_NOT_FOUND : 0;
}
static int nvs_get_blob(int h,const char *name,void *p,size_t *n){
    assert(h==1 && !strcmp(name,"last") && *n==64);
    memcpy(p,rom,64);
    if(failure==2)*n=63;
    return 0;
}
static int nvs_set_blob(int h,const char *name,const void *p,size_t n){
    assert(h==2 && !strcmp(name,"last") && n==64);
    if(failure==3)return -1;
    memcpy(staging,p,n);
    return 0;
}
static int nvs_commit(int h){
    assert(h==2);
    if(failure==4)return -1;
    memcpy(rom,staging,64);
    ++writes;
    present=true;
    return 0;
}
static void nvs_close(int h){assert(h==1 || h==2);}
"""
test = r"""
static void reboot(void){
    record=(fault_t){.magic="UF03"};
    setup_op=ack_op=ack_count=0;
    ack_us=next_save_us=us=0;
    fault_init();
}
int main(void){
    reboot();
    assert(record.storage==EMPTY && !writes);
    for(int i=0;i<12;i++){
        if(i!=2 && i!=3 && i<8)fault_finish(i,0,0);
    }
    assert(!writes && !disconnects);
    us=1000000;
    fault_control(KEEP3,false);
    fault_control(KEEP3,true);
    us+=750000;
    fault_control(STATE3,false);
    us+=4250000;
    assert(!writes);
    fault_finish(END_EXPIRED,262144,0);
    assert(writes==1 && connects==1 && pauses==1);
    fault_t copy;
    fault_read((uint8_t*)&copy);
    assert(!memcmp(rom,&copy,sizeof(copy)) && !memcmp(copy.magic,"UF03",4));
    assert(copy.storage==SAVED && copy.reconnect==1 && copy.number==1);
    assert(copy.setup==STATE3 && copy.ack==KEEP3 && copy.acks==1 && copy.ack_age_ms==5000);
    assert(copy.in_done==888888 && copy.sent==12345 && copy.received==654);
    assert(copy.tx_pending==262144 && !copy.rx_pending && copy.min_internal==87500);
    us+=59000000;
    fault_finish(END_USB_STALL,0,871);
    assert(writes==1 && record.storage==THROTTLED && record.number==2 && !record.reconnect);
    reboot();
    assert(!memcmp(&record,&copy,sizeof(copy)));
    us=5000000;
    fault_control(STATUS3,true);
    us+=3999000;
    fault_finish(END_EXPIRED,0,0);
    assert(!record.reconnect && writes==2 && connects==1);
    us+=60000000;
    suspended=true;
    fault_finish(END_EXPIRED,0,0);
    assert(writes==3 && !record.reconnect);
    suspended=false; mounted=false;
    us+=60000000;
    fault_finish(END_EXPIRED,0,0);
    assert(!record.reconnect && connects==1 && writes==4);
    mounted=true;
    for(failure=1; failure<=4; ++failure){
        if(failure==2)continue;
        us+=60000000;
        fault_finish(END_TCP_STALL,0,0);
        assert(record.storage==WRITE_ERROR && !record.reconnect && writes==4);
    }
    for(failure=1;failure<=2;++failure){
        reboot();
        assert(record.storage==READ_ERROR);
    }
    failure=0;
    fault_t invalid;
    memcpy(&invalid,rom,sizeof(invalid));
    invalid.tx_pending=BRIDGE_BUFFER+1;
    memcpy(rom,&invalid,sizeof(invalid));
    reboot();
    assert(record.storage==READ_ERROR && !record.number);
    invalid.tx_pending=0;
    memcpy(rom,&invalid,sizeof(invalid));
    rom[0]='Z';
    reboot();
    assert(record.storage==READ_ERROR && !record.number);
    for(reset=ESP_RST_TASK_WDT;reset<=ESP_RST_BROWNOUT;reset++){
        reboot();
        assert(record.storage==SAVED && record.reason==(unsigned)(reset+11));
        assert(record.uptime_ms==0 && !record.sent && !record.reconnect);
    }
    reset=ESP_RST_POWERON;
    reboot();
    assert(record.storage==SAVED && record.reason==BROWNOUT_RESET);
    fault_finish(END_ABORT,600,0);
    reboot();
    assert(record.reason==END_ABORT && record.tx_pending==600);
    fault_finish(END_TCP_ERROR,60,0);
    reboot();
    assert(record.reason==END_TCP_ERROR && record.tx_pending==60);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "fault.exe"
    subprocess.run(["gcc", "-O2", "-std=c11", "-Wall", "-Wextra", "-Werror",
                    "-x", "c", "-", "-o", str(exe)],
                   input=header + stubs + body + test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("FAULT3 capture, expiry gates, storage failure, rate limit and restart OK")
