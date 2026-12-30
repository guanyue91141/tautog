"""Exercise public.c and both radio transitions with deterministic ESP/USB events."""
from pathlib import Path
import subprocess
import tempfile

src = Path(__file__).resolve().parents[1] / "src"
public = (src / "public.c").read_text(encoding="utf8")
radio = (src / "radio.c").read_text(encoding="utf8")
api = (src / "bridge.h").read_text(encoding="utf8").split("enum { STATUS3", 1)[1]
code = ("enum { STATUS3" + api + "\n" + radio[radio.index("static bool external_mode;"):
        radio.index("// Caller owns wifi_guard")] + "#endif\n" +
        radio[radio.index("bool radio_enter_external("):] + public[public.index("enum {"):])

stubs = r"""
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
#include <stdlib.h>
typedef int portMUX_TYPE, esp_netif_t, esp_event_base_t, esp_err_t, nvs_handle_t, wifi_interface_t;
typedef unsigned TickType_t;
typedef struct { struct { uint8_t ssid[32], password[64]; struct {int authmode;} threshold; } sta; } wifi_config_t;
typedef struct { uint8_t ssid[33]; int rssi, primary, authmode; } wifi_ap_record_t;
typedef struct { int reason; } wifi_event_sta_disconnected_t;
typedef struct { bool show_hidden; } wifi_scan_config_t;
typedef struct { struct { struct {uint32_t addr;} ip; } ip_info; } ip_event_got_ip_t;
typedef struct { unsigned op_code; const char *data_ptr; int data_len; } esp_websocket_event_data_t;
typedef struct {
    const char *uri;
    int crt_bundle_attach, disable_auto_reconnect, ping_interval_sec, network_timeout_ms, buffer_size, task_stack;
} esp_websocket_client_config_t;
typedef void *esp_websocket_client_handle_t, *StreamBufferHandle_t;
typedef int StaticStreamBuffer_t;
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) ((void)(p))
#define portEXIT_CRITICAL(p) ((void)(p))
#define pdMS_TO_TICKS(n) (n)
#define ESP_ERROR_CHECK(expr) assert((expr) == ESP_OK)
#define esp_log_level_set(...) ((void)0)
#define esp_event_handler_instance_register(...) ESP_OK
#define esp_websocket_register_events(...) ESP_OK
#define mbedtls_platform_zeroize(p,n) memset(p,0,n)
#define nvs_close(n) ((void)(n))
#define nvs_open(s,m,n) (*(n)=1, ESP_OK)
#define nvs_commit(n) (bad_nvs ? -1 : ESP_OK)
#define esp_wifi_scan_start(cfg,block) (assert((cfg)->show_hidden), ESP_OK)
#define esp_wifi_scan_stop() ((void)0)
#define esp_wifi_clear_ap_list() ((void)0)
#define esp_wifi_disconnect() ((void)0)
#define esp_wifi_connect() ESP_OK
static int esp_wifi_stop(void){return 0;}
#define esp_wifi_start() (start_err ? -1 : ESP_OK)
#define esp_wifi_set_ps(ps) ((void)0)
#define esp_wifi_set_mode(mode) (current_mode=(mode),ESP_OK)
#define esp_wifi_get_config(iface,p) ((void)(iface),*(p)=current,ESP_OK)
#define esp_wifi_set_config(iface,p) (current=*(p),ESP_OK)
#define esp_websocket_client_init(cfg) ((void *)(cfg)->uri)
#define esp_websocket_client_stop(ws) ((void)0)
#define esp_websocket_client_destroy(ws) (++destroyed)
#define esp_websocket_client_is_connected(ws) true
#define esp_websocket_client_send_bin(ws,p,n,ms) (net_sent+=(n),(n))
#define xStreamBufferCreateStatic(n,t,buf,q) ((void)(q),(void *)(buf))
#define xStreamBufferReset(q) (received=0)
#define tud_printer_write_available() 1024
#define tud_printer_write(p,n) (usb_out+=(n),(n))
#define tud_printer_write_flush() ((void)0)
enum {
  ESP_OK, ESP_ERR_NVS_NOT_FOUND, ESP_ERR_NO_MEM, WIFI_IF_AP, WIFI_IF_STA, WIFI_MODE_AP, WIFI_MODE_STA,
  WIFI_AUTH_OPEN, WIFI_AUTH_WPA2_PSK, WIFI_EVENT_SCAN_DONE, WIFI_EVENT_STA_DISCONNECTED,
  WIFI_REASON_ASSOC_LEAVE, WIFI_REASON_AUTH_EXPIRE, WIFI_REASON_4WAY_HANDSHAKE_TIMEOUT, WIFI_REASON_AUTH_FAIL,
  WIFI_REASON_HANDSHAKE_TIMEOUT, WIFI_REASON_CONNECTION_FAIL, IP_EVENT_STA_GOT_IP, WEBSOCKET_EVENT_CONNECTED,
  WEBSOCKET_EVENT_DISCONNECTED, WEBSOCKET_EVENT_CLOSED, WEBSOCKET_EVENT_FINISH, WEBSOCKET_EVENT_ERROR,
  WEBSOCKET_EVENT_DATA, esp_crt_bundle_attach
};
static unsigned ticks, phase, destroyed, net_sent, usb_in, usb_out, received;
static bool bad_nvs, start_err, overflow_test, fail_ws;
static int current_mode;
static wifi_config_t current = {.sta.ssid="pair"};
static esp_netif_t netif;
#if BRIDGE_AP
static esp_netif_t *esp_netif_create_default_wifi_sta(void){return &netif;}
#endif
static int esp_websocket_client_start(void *p){assert(p);return fail_ws ? -1 : ESP_OK;}
static TickType_t xTaskGetTickCount(void){return ticks;}
static unsigned tud_printer_read(void *p,unsigned n){(void)p;unsigned size=usb_in; usb_in=0;assert(size<=n);return size;}
static size_t xStreamBufferSend(void *q,const void *p,size_t n,int wait){
    (void)q;(void)p;(void)wait; if (overflow_test) return 0;
    received+=n;return n;
}
static size_t xStreamBufferReceive(void *q,void *p,size_t n,int wait){
    (void)q;(void)p;(void)wait; if(n>received)n=received; received-=n; return n;
}
static size_t lens[2];
static uint8_t store[2][64];
static int nvs_get_blob(int n,const char *key,void *p,size_t *len){
    (void)n; int i=!strcmp(key,"psk");
    if(!lens[0]) return ESP_ERR_NVS_NOT_FOUND;
    assert(*len>=lens[i]); *len=lens[i]; memcpy(p,store[i],*len);return ESP_OK;
}
static int nvs_set_blob(int n,const char *key,const void *p,size_t len){
    (void)n; int i=!strcmp(key,"psk"); lens[i]=len;memcpy(store[i],p,len);return ESP_OK;
}
static int nvs_erase_key(int n,const char *key){
    (void)n;int i=!strcmp(key,"psk");
    if(!lens[i]) return ESP_ERR_NVS_NOT_FOUND;
    lens[i]=0; return ESP_OK;
}
static int esp_wifi_scan_get_ap_records(uint16_t *count,wifi_ap_record_t *out){
    assert(*count>=3); *count=3;
    out[0]=(wifi_ap_record_t){"guest",-60,1,WIFI_AUTH_OPEN};
    out[1]=(wifi_ap_record_t){"test",-50,6,WIFI_AUTH_WPA2_PSK};
    out[2]=(wifi_ap_record_t){"guest",-40,11,WIFI_AUTH_OPEN};return ESP_OK;
}
static int esp_wifi_sta_get_ap_info(wifi_ap_record_t *ap){
    memcpy(ap->ssid,current.sta.ssid,32);ap->rssi=-37;return ESP_OK;
}
"""
test = r"""
void network_suspend(void){}
void schedule_wake(void){}
snapshot_t session_snapshot(void){return (snapshot_t){.phase=phase};}
static bridge_buffers_t buffers;
static const uint8_t one[]={1}, endpoint[128]="wss://localhost/terminal";
static uint8_t join[128]={4,8,'t','e','s','t',[34]='p','a','s','s','w','o','r','d'};
static ip_event_got_ip_t address={.ip_info.ip.addr=0x04030201};
static void got_ip(void){on_ip(NULL,0,IP_EVENT_STA_GOT_IP,&address);}
static void status(unsigned expected,unsigned failure,bool busy){
    uint8_t buf[64];
    assert(public_fill(0x40,0,buf,64));
    assert(buf[0]==expected && buf[40]==failure && buf[43]==busy && buf[45]==1);
    assert(buf[44]==public_holding() && buf[42]==streaming && buf[2]==saved);
}
static void stop(void){
    assert(public_submit(0x42,one,1));public_service();
    status(NET_IDLE,0,false);
    assert(!has_ip && !public_holding() && !public_pending() && !ws && !streaming && !external_mode);
    assert(!strcmp((char*)current.sta.ssid,"pair"));
}
static void start_stream(void){
    assert(public_submit(0x41,endpoint,128)); public_service();
    if(!has_ip){status(NET_JOIN,0,false);got_ip();public_service();}
    status(NET_WSS,0,false);
    assert(!streaming && ws && external_mode);
    ws_event(NULL,0,WEBSOCKET_EVENT_CONNECTED,NULL);
    assert(streaming && public_holding() && !public_submit(0x3d,one,1));
}
int main(void){
    (void)netif;
    public_start(&buffers);
    status(NET_IDLE,0,false);
    got_ip();assert(!has_ip);
    for(phase=S3_CLAIMED;phase<=S3_DRAINING;phase++){
        assert(!public_submit(0x3d,one,1) && !public_submit(0x41,endpoint,128));
        assert(public_submit(0x42,one,1) && !public_pending());
    }
    phase=S3_ONLINE;
    assert(!public_submit(0x3d,(const uint8_t[]){0},1));
    assert(!public_submit(0x3e,join,127));
    assert(!public_submit(0x41,(const uint8_t[128]){"ws://localhost/"},128));
    assert(public_submit(0x3d,one,1) && !public_submit(0x3e,join,128));
    status(NET_IDLE,0,true);
    public_service();status(NET_SCAN,0,false);
    on_wifi(NULL,0,WIFI_EVENT_SCAN_DONE,NULL);status(NET_SETUP,0,false);
    uint8_t item[40];
    assert(ap_count==2 && public_fill(0x43,0,item,40));
    assert(item[1]==1 && item[3]==11 && !memcmp(item+4,"guest",5));
    assert(public_submit(0x41,endpoint,128));public_service();status(NET_FAIL,FAIL_UNSAVED,false);
    assert(public_submit(0x3e,join,128));status(NET_FAIL,FAIL_UNSAVED,true);
    public_service();status(NET_JOIN,0,false);
    wifi_event_sta_disconnected_t disc={WIFI_REASON_AUTH_FAIL};
    on_wifi(NULL,0,WIFI_EVENT_STA_DISCONNECTED,&disc);
    got_ip(); status(NET_FAIL,FAIL_AUTH,false); assert(!has_ip && !saved && !want_save);
    ticks=UINT32_MAX-123;
    assert(public_submit(0x3e,join,128));public_service();
    ticks+=20000;public_service();status(NET_FAIL,FAIL_TIMEOUT,false);
    bad_nvs=true;
    assert(public_submit(0x3e,join,128));public_service();got_ip();public_service();
    status(NET_FAIL,FAIL_NVS,false); assert(!saved);
    bad_nvs=false;
    assert(public_submit(0x3e,join,128));public_service();
    got_ip();status(NET_JOIN,0,false);public_service();status(NET_WIFI,0,false);
    assert(saved && lens[0]==4 && lens[1]==8 && ip[3]==4 && rssi==-37);
    start_stream();
    esp_websocket_event_data_t data={2,"abc",3};
    ws_event(NULL,0,WEBSOCKET_EVENT_DATA,&data);
    data.op_code=0;ws_event(NULL,0,WEBSOCKET_EVENT_DATA,&data);
    usb_in=15;public_service();public_service();
    assert(net_sent==15 && usb_out==6);
    ws_event(NULL,0,WEBSOCKET_EVENT_CLOSED,NULL);
    status(NET_FAIL,FAIL_WSS,false);
    public_service(); assert(!ws && destroyed==1);
    start_stream(); on_wifi(NULL,0,WIFI_EVENT_STA_DISCONNECTED,&disc);
    status(NET_FAIL,FAIL_TIMEOUT,false);
    ws_event(NULL,0,WEBSOCKET_EVENT_CONNECTED,NULL);assert(!streaming);
    stop();
    assert(current_mode==(BRIDGE_AP ? WIFI_MODE_AP : WIFI_MODE_STA));
    start_stream();overflow_test=true;ws_event(NULL,0,WEBSOCKET_EVENT_DATA,&data);
    status(NET_FAIL,FAIL_WSS,false);overflow_test=false;
    fail_ws=true; assert(public_submit(0x41,endpoint,128));public_service();
    status(NET_FAIL,FAIL_WSS,false);fail_ws=false;
    start_stream();start_err=true;assert(public_submit(0x42,one,1));public_service();
    status(NET_FAIL,FAIL_RESTORE,false);assert(holding && external_mode);
    start_err=false;stop();
    assert(public_submit(0x3d,one,1));public_service();stop();
    on_wifi(NULL,0,WIFI_EVENT_SCAN_DONE,NULL);status(NET_IDLE,0,false);
    assert(public_submit(0x3e,join,128));stop();assert(!join_pass[0]);
    assert(public_submit(0x3e,join,128));public_service();stop();got_ip();assert(!has_ip);
    bad_nvs=true;assert(public_submit(0x3f,one,1));public_service();
    status(NET_FAIL,FAIL_NVS,false);assert(saved);
    bad_nvs=false;assert(public_submit(0x3f,one,1));public_service();
    status(NET_SETUP,0,false);assert(!saved && !ssid_len && !lens[0] && !lens[1]);
    stop();
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "public.exe"
    for ap in (0, 1):
        subprocess.run(["gcc", "-std=gnu11", "-Wall", "-Wextra", "-Werror", f"-DBRIDGE_AP={ap}",
                        "-x", "c", "-", "-o", str(exe)], input=stubs + code + test, text=True, check=True)
        subprocess.run([str(exe)], check=True, timeout=10)
print("Public Wi-Fi, NVS, streaming, interruption and pair restore OK: Station and AP")
