"""Compile both firmware roles' USB session control handlers with a fake clock."""
import subprocess
import tempfile
from pathlib import Path

src = Path(__file__).resolve().parents[1] / "src"
def body(name, start):
    s = (src / name).read_text(encoding="utf8")
    return s[s.index(start):]
requests = body("bridge.h", "enum { STATUS3")
handlers = (body("public.c", "bool public_out(").split("static void status_ssid")[0] +
            body("diagnostics.c", "static portMUX_TYPE") +
            body("session.c", "static portMUX_TYPE") +
            body("usb.c", "const uint8_t *tud_printer_get_device_id_cb").split("void usb_start")[0] +
            body("bridge.c", "static bool retryable").split("static bool healthy")[0])
stubs = r"""
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
static uint8_t requested;
void maintenance_request(uint8_t op){assert(!requested);requested=op;}
void schedule_wake(void){}
void fault_control(uint8_t op, bool ack){(void)op; (void)ack;}
void fault_read(uint8_t *data){memcpy(data,"UF03",4);}
void perf_read(uint8_t *data){ memcpy(data,"PF03",4); }
#define BRIDGE_VERSION "0.4.4"
#define portMUX_TYPE int
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) ((void)(p))
#define portEXIT_CRITICAL(p) ((void)(p))
#define pdMS_TO_TICKS(n) (n)
#define CONTROL_STAGE_SETUP 1
#define CONTROL_STAGE_DATA 2
#define CONTROL_STAGE_ACK 3
typedef uint32_t TickType_t;
static TickType_t now;
static TickType_t xTaskGetTickCount(void) {return now;}
static uint8_t msos, device_id[4], mac[6]={0,1,2,3,4,255}, reply_copy[128];
typedef struct {
    uint8_t bmRequestType, bRequest;
    uint16_t wValue, wIndex, wLength;
} tusb_control_request_t;
#include <errno.h>
#define mbedtls_platform_zeroize(p,n) memset(p,0,n)
#define MSG_PEEK 2
#define MS_CODE 0x20
static uint8_t input[120],output[36],host[128],peer;
static size_t pos,len,writes,announced;
static unsigned rx_resets, tx_resets;
static void tud_printer_read_flush(void){++rx_resets;len=pos=0;}
static void tud_printer_write_clear(void){++tx_resets;writes=0;}
static unsigned tud_printer_read(void *p,unsigned n){
    if(n>7)n=7;
    if(n>len-pos)n=len-pos;
    memcpy(p,input+pos,n);pos+=n;return n;
}
static unsigned tud_printer_write_available(void){return 9;}
static unsigned tud_printer_write(const void *p,unsigned n){
    assert(writes+n<=36);memcpy(output+writes,p,n);writes+=n;return n;
}
#define tud_printer_write_flush() ((void)0)
static int send(int fd,const void *p,int n,int flags){
    (void)fd;(void)flags;assert(n==1 && *(const uint8_t*)p==1);announced++;return 1;
}
static int recv(int fd,void *p,int n,int flags){
    (void)fd;assert(n==1);
    if(peer && !flags){*(uint8_t*)p=peer;peer=0;return 1;}
    errno=EAGAIN;return -1;
}
static bool fail_xfer;
static bool tud_control_xfer(int port, const tusb_control_request_t *r, void *p, size_t n) {
    (void)port;
    if (fail_xfer) return false;
    assert(n==r->wLength && n<=sizeof(reply_copy));
    if(r->bmRequestType==0x41)memcpy(p,host,n);else memcpy(reply_copy, p, n);
    return true;
}
"""
public_stubs = r"""
static bool held;
bool public_holding(void){ return held; }
bool public_submit(uint8_t op, const uint8_t *packet, uint16_t size){
    assert(size == public_out_len(op));
    if (!packet[0]) return false;
    held = op != 0x42;
    return true;
}
bool public_fill(uint8_t op, uint16_t index, uint8_t *packet, uint16_t size){
    assert(public_in(op, size));
    if (op == 0x40 && index) return false;
    memset(packet, 0, size);
    packet[0] = held;
    return true;
}
"""
test = r"""
static bool query_raw(uint8_t bm, int op, uint16_t owner, uint16_t index, int n) {
    tusb_control_request_t r={bm,op,owner,index,n};
    if(!tud_vendor_control_xfer_cb(0,CONTROL_STAGE_SETUP,&r))return false;
    if(bm==0x41 && !tud_vendor_control_xfer_cb(0,CONTROL_STAGE_DATA,&r))return false;
    return tud_vendor_control_xfer_cb(0,CONTROL_STAGE_ACK,&r);
}
static bool query(int op, uint16_t owner, int n) {
    return query_raw(0xc1, op, owner, 0, n);
}
static bool cmd(int op){return query_raw(0x41,op,op==CLAIM3,0,32);}
int main(void){
    uint8_t key[32]={42};
    assert(!query_raw(0xc0,MS_CODE,1,7,1) && query_raw(0xc0,MS_CODE,0,7,1));
    assert(!query(STATUS3,0,18) && !cmd(CLAIM3));
    for(unsigned i=0;i<1000;i++){
        now=UINT32_MAX-2000;
        memset(host,0,32);memcpy(host,&i,sizeof(i));host[16]=9;
        report_link(host,key);
        assert(query(STATUS3,0,26) && reply_copy[0]==3 && reply_copy[1]==BRIDGE_AP);
        gate_t gate={0};peer=i==1?1:2;pos=len=writes=announced=0;
        assert(query(STATUS3,0,26) && reply_copy[2] && !reply_copy[3]);
        assert(gate_step(1,&gate,session_snapshot()));
        assert(!writes && !announced && !pos);
        host[0]^=1;assert(!cmd(CLAIM3));host[0]^=1;
        assert(rx_resets==i && tx_resets==i);
        len=72; writes=36;
        assert(cmd(CLAIM3) && !len && !writes);
        assert(query(STATUS3,0,26) && reply_copy[2] && reply_copy[3]);
        assert(rx_resets==i+1 && tx_resets==i+1);
        len=7; writes=3;
        assert(!cmd(CLAIM3) && !cmd(READY3) && len==7 && writes==3);
        assert(rx_resets==i+1 && tx_resets==i+1);
        len=writes=0;
        fail_xfer=true;assert(!query(GRANT3,0,64));fail_xfer=false;
        assert(query(GRANT3,0,64)&&!memcmp(reply_copy+32,key,32));
        host[16]^=1;assert(!cmd(KEEP3)&&!cmd(CLOSE3));host[16]^=1;
        memcpy(input,"S3TX",4);memcpy(input+4,host,32);input[4]^=1;
        memcpy(input+36,"S3TX",4);memcpy(input+40,host,32);len=72;
        for(int j=0;j<25;j++)assert(gate_step(1,&gate,session_snapshot()));
        assert(writes==36 && !announced && !memcmp(output,"S3RX",4)&&!memcmp(output+4,host,32));
        assert(query(STATUS3,0,26) && reply_copy[2] && reply_copy[3]);
        assert(cmd(KEEP3)&&cmd(READY3));
        assert(query(STATUS3,0,26) && reply_copy[2] && reply_copy[3]);
        assert(gate_step(1,&gate,session_snapshot())==(i!=1));
        assert(announced==1 && query(STATE3,0,34));
        if(i==1)assert(reply_copy[32]==S3_CLOSING && reply_copy[33]==END_ROLE);
        else {
            assert(reply_copy[32]==S3_ACTIVE);
            assert(query(STATUS3,0,26) && reply_copy[2] && reply_copy[3]);
            if(i==2){now+=5000;assert(!cmd(KEEP3));}
            else if(i==3)tud_printer_soft_reset_cb(0);
            else if(i%2) {
                assert(cmd(CLOSE3) && session_snapshot().phase==S3_DRAINING);
                now+=1999;
                assert(query(STATUS3,0,26) && reply_copy[2] && reply_copy[3]);
                assert(!memcmp(reply_copy+10,host,16));
                assert(!cmd(KEEP3) && !cmd(CLAIM3));
                if(i==5) {
                    now++;
                    assert(query(STATUS3,0,26) && !reply_copy[2] && !reply_copy[3]);
                    assert(session_snapshot().phase==S3_CLOSING && last_reason==END_DRAIN_TIMEOUT);
                }
                else if(i==7) {assert(cmd(ABORT3) && last_reason==END_ABORT);}
                else session_end(END_CLOSE);
            } else assert(cmd(ABORT3));
        }
        assert(session_snapshot().phase==S3_CLOSING && !cmd(KEEP3));
        assert(query(STATUS3,0,26) && !reply_copy[2] && !reply_copy[3]);
        report_link(NULL,NULL);
        assert(query(STATUS3,0,26) && !reply_copy[2] && !reply_copy[3]);
    }
    // EP0 dispatch and FIFO ownership. The radio state machine runs in test_public.py.
    host[0] = 1;
    assert(query_raw(0x41,0x3d,0,0,1) && held);
    assert(query(0x40,0,64) && reply_copy[0] && !query(0x40,1,64));
    assert(query(0x43,3,40) && !query(0x43,0,39));
    assert(!query_raw(0x41,0x3e,0,0,127) && !query_raw(0x41,0x41,1,0,128));
    assert(query_raw(0x41,0x3e,0,0,128) && query_raw(0x41,0x3f,0,0,1));
    state.phase=S3_ONLINE;
    memcpy(state.token,host,16); host[16]=state.token[16]^1;
    assert(!cmd(CLAIM3));
    state.phase=S3_DOWN;
    len=7; writes=3;
    host[0]=0;
    assert(!query_raw(0x41,0x41,0,0,128) && len==7 && writes==3);
    host[0]=1;
    assert(query_raw(0x41,0x41,0,0,128) && len==0 && writes==0);
    assert(query_raw(0x41,0x42,0,0,1) && !held);
    assert(query(FAULT3,0,64) && !memcmp(reply_copy,"UF03",4));
    assert(!query(FAULT3,0,63) && !query(FAULT3,1,64) && !cmd(FAULT3));
    assert(query(PERF3,0,64) && !memcmp(reply_copy,"PF03",4));
    assert(!query(PERF3,0,63) && !query(PERF3,1,64));
    assert(query(DIAG3,0,64) && !strcmp((char*)reply_copy,BRIDGE_VERSION));
    const int op=BRIDGE_AP ? BOOTLOADER3 : REBOOT3;
    tusb_control_request_t r={0x41,op,0,0,8};
    memcpy(host,mac,6);
    memcpy(host+6,BRIDGE_AP?"DL":"RB",2);
    assert(!query_raw(0x41,op,1,0,8) && !query_raw(0x41,op,0,1,8));
    assert(!query_raw(0x41,op,0,0,7) && !query_raw(0x41,op,0,0,32));
    assert(!query(op,0,8));
    host[7]=0;
    assert(!query_raw(0x41,op,0,0,8));
    host[7]=BRIDGE_AP?'L':'B';
    host[0]^=1;assert(!query_raw(0x41,op,0,0,8));host[0]^=1;
    for(unsigned phase=S3_CLAIMED;phase<=S3_DRAINING;phase++){
        state.phase=phase;last=now;
        assert(!query_raw(0x41,op,0,0,8));
    }
    state.phase=S3_DOWN;
    assert(tud_vendor_control_xfer_cb(0,CONTROL_STAGE_SETUP,&r));
    assert(tud_vendor_control_xfer_cb(0,CONTROL_STAGE_DATA,&r) && !requested);
    assert(query(STATUS3,0,26) && !requested);
    state.phase=BRIDGE_AP?S3_DOWN:S3_ONLINE;
    assert(query_raw(0x41,op,0,0,8) && requested==op);
    assert(!query_raw(0x41,op,0,0,8));
    assert(diag.counters[LINKS]==1000 && diag.counters[EXPIRED]==1 && diag.counters[SESSIONS]==999);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "session.exe"
    for ap in (0, 1):
        subprocess.run(["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-DBRIDGE_AP=%d" % ap, "-x", "c", "-", "-o", str(exe)],
                       input=stubs + requests + public_stubs + handlers + test, text=True, check=True)
        subprocess.run([str(exe)], check=True, timeout=10)
    print("Firmware session control OK: Station and AP")
