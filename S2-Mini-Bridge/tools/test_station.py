"""Compile the Station state machine and bridge loop with virtual time and Wi-Fi events."""
from pathlib import Path
import subprocess
import tempfile

src = Path(__file__).resolve().parents[1] / "src"
source = (src / "radio.c").read_text(encoding="utf8")
main = (src / "main.c").read_text(encoding="utf8")
radio = source[source.index("static esp_netif_t *network;"):source.index("int radio_rssi(")]
radio += source[source.rindex("#if !BRIDGE_AP", 0, source.index("static bool station_running(")):]
scoring = source[source.index("static const uint8_t candidates"):source.index("static uint8_t startup_channel")]
bridge = main[main.index("static void bridge("):main.index("void app_main(")]

stubs = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
enum { WIFI_SECOND_CHAN_NONE, WIFI_SECOND_CHAN_ABOVE, WIFI_SECOND_CHAN_BELOW };
typedef struct {int primary, second, rssi;} wifi_ap_record_t;
typedef int esp_event_base_t, esp_err_t, portMUX_TYPE, esp_netif_t, wifi_config_t, wifi_interface_t;
typedef struct { struct { uint32_t addr; } ip, gw; } esp_netif_ip_info_t;
enum { WIFI_EVENT_STA_START, WIFI_EVENT_STA_CONNECTED, WIFI_EVENT_STA_DISCONNECTED };
enum { ESP_OK, ESP_ERR_WIFI_CONN, ESP_FAIL, WIFI_IF_STA, WIFI_IF_AP, WIFI_MODE_STA, WIFI_PS_NONE };
static bool locked, running = true, mounted = true, suspended, holding, pending;
static unsigned calls, stops, starts, ps, sockets, services;
static int64_t now;
static esp_err_t result, stop_err, start_err, info_err, ip_err;
static esp_netif_ip_info_t address = {.ip.addr=42, .gw.addr=43};
static bool delayed_start, async_loss, peer_online;
static unsigned links;
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) do { (void)(p); assert(!locked); locked=true; } while (0)
#define portEXIT_CRITICAL(p) do { (void)(p); assert(locked); locked=false; } while (0)
#define diag_add(...) ((void)0)
#define diag_set(...) ((void)0)
#define ESP_LOGW(...) ((void)0)
static int64_t esp_timer_get_time(void) { return now; }
static void wifi_event(void *, esp_event_base_t, int32_t, void *);
static void event(int id) { wifi_event(NULL, 0, id, NULL); }
static esp_err_t esp_wifi_connect(void) {
    assert(running && !locked);
    ++calls;
    if (async_loss) event(WIFI_EVENT_STA_DISCONNECTED);
    return result;
}
static esp_err_t esp_wifi_stop(void) {
    assert(!locked && running);
    ++stops;
    if (!stop_err) running=false;
    return stop_err;
}
static esp_err_t esp_wifi_start(void) {
    assert(!locked && !running);
    ++starts;
    if (!start_err) {
        running=true;
        if (!delayed_start) event(WIFI_EVENT_STA_START);
    }
    return start_err;
}
static esp_err_t esp_wifi_set_ps(int mode) {
    assert(!locked && running && mode==WIFI_PS_NONE); ++ps; return ESP_OK;
}
static esp_err_t esp_wifi_sta_get_ap_info(wifi_ap_record_t *ap) {
    assert(running && !locked); ap->rssi=-40; return info_err;
}
static esp_err_t esp_netif_get_ip_info(esp_netif_t *n, esp_netif_ip_info_t *ip) {
    (void)n; assert(!locked); *ip=address; return ip_err;
}
static int config = 1;
#define esp_wifi_get_config(iface, p) (assert((iface)==WIFI_IF_STA), *(p)=config, ESP_OK)
#define esp_wifi_set_config(iface, p) (assert((iface)==WIFI_IF_STA), config=*(p), ESP_OK)
#define esp_wifi_set_mode(mode) (assert((mode)==WIFI_MODE_STA), ESP_OK)
static bool radio_restore_pair(void);
static void network_suspend(void) {}
static bool public_pending(void) { return pending; }
static bool public_holding(void) { return holding; }
static void public_service(void) { ++services; }
static bool tud_mounted(void) { return mounted; }
static bool tud_suspended(void) { return suspended; }
"""

loop_stubs = r"""
typedef int bridge_buffers_t;
#define esp_task_wdt_add(...) ESP_OK
#define ESP_ERROR_CHECK(expr) assert((expr)==ESP_OK)
#define watchdog_progress() ((void)0)
#define pdMS_TO_TICKS(n) (n)
// Stop after one actual bridge loop iteration. The test advances the clock.
#define vTaskDelay(n) do { assert((n)==1 || (n)==500); return; } while(0)
static int peer_socket(void) {
    uint32_t gw;
    if (!station_ready(&gw)) return -1;
    assert(gw==43);
    if (peer_online) return 1;
    ++sockets;
    return -1;
}
static bool transfer(int fd, bridge_buffers_t *buffers) {
    (void)buffers;
    assert(fd==1 && peer_online);
    station_end_wait(); // test_transfer.py checks the actual handshake gate
    ++links;
    return true;
}
#define peer_close(fd, drained) assert((fd)==1 && (drained))
"""

test = r"""
static uint32_t gw;
static void poll_after(int64_t us) { now+=us; bridge(NULL); assert(!locked); }
static void associate(void) {
    unsigned before=calls;
    assert(!station_ready(&gw) && calls==before+1);
    event(WIFI_EVENT_STA_CONNECTED);
    assert(station_ready(&gw) && gw==43);
}
static void paired(void) {
    unsigned before=links;
    peer_online=true;
    poll_after(0);
    assert(links==before+1);
    peer_online=false;
}
static void check_channel(void) {
    uint32_t scores[3] = {0};
    assert(choose_channel(scores) == 6);
    weigh(scores, 6, -45);
    assert(choose_channel(scores) == 1);
    weigh(scores, 2, -55);
    assert(choose_channel(scores) == 11);
    weigh(scores, 11, -85);
    assert(choose_channel(scores) == 11);
    uint32_t wide[3] = {0};
    weigh_ap(wide, &(wifi_ap_record_t){1, WIFI_SECOND_CHAN_ABOVE, -50});
    assert(choose_channel(wide) == 11 && wide[0] > 0 && wide[2] == 0);
    weigh_ap(wide, &(wifi_ap_record_t){11, WIFI_SECOND_CHAN_BELOW, -50});
    assert(wide[0] == 128 && wide[1] == 96 && wide[2] == 96);
}
static void check_backoff(void) {
    now = (UINT32_MAX - 500LL) * 1000;
    event(WIFI_EVENT_STA_START);
    result=ESP_ERR_WIFI_CONN;
    poll_after(0);
    poll_after(999999);
    assert(calls==1);
    // A synchronous error and a simultaneous disconnect back off only once.
    result=ESP_FAIL; async_loss=true;
    poll_after(1);
    poll_after(1999999);
    assert(calls==2);
    async_loss=false;
    poll_after(1);
    poll_after(2999999);
    assert(calls==3);
    result=ESP_OK;
    poll_after(1);
    poll_after(4000000);
    assert(calls==4 && !stops);
    event(WIFI_EVENT_STA_CONNECTED);
    paired();
    event(WIFI_EVENT_STA_DISCONNECTED);
    poll_after(999999);
    assert(calls==4);
    poll_after(1);
    assert(calls==5);
    event(WIFI_EVENT_STA_CONNECTED);
    paired();
}
static void check_stalled_links(void) {
    // AP disappears. The driver accepts connect but never reports the result.
    event(WIFI_EVENT_STA_DISCONNECTED);
    poll_after(0);
    unsigned before=calls;
    poll_after(1000000);
    poll_after(13999999);
    assert(calls==before+1 && !stops);
    delayed_start=true;
    poll_after(1);
    assert(stops==1 && starts==1 && ps==1);
    // Late notifications from the previous radio must not restore its state.
    event(WIFI_EVENT_STA_CONNECTED);
    event(WIFI_EVENT_STA_DISCONNECTED);
    poll_after(500000);
    assert(calls==before+1 && !sockets);
    event(WIFI_EVENT_STA_START);
    delayed_start=false;
    associate();
    paired();

    // A healthy session can run for months without consuming the next window.
    now+=100LL*86400000000;
    for (int fault=0; fault<5; ++fault) {
        unsigned resets=stops, attempts=sockets;
        info_err=fault==0 ? ESP_FAIL : ESP_OK;
        ip_err=fault==1 ? ESP_FAIL : ESP_OK;
        address.ip.addr=fault==2 ? 0 : 42;
        address.gw.addr=fault==3 ? 0 : 43;
        // Last case: valid AP and IPv4, but the peer never accepts TCP.
        for (int i=0;i<30;++i) poll_after(500000);
        assert(stops==resets && sockets==attempts+(fault==4 ? 30 : 0));
        poll_after(500000);
        assert(stops==resets+1 && starts==stops && ps==starts);
        info_err=ip_err=ESP_OK; address.ip.addr=42; address.gw.addr=43;
        associate();
        paired();
    }
    // Continual radio events or failed handshakes must not renew the deadline.
    unsigned resets=stops;
    poll_after(0);
    for (int i=0; i<7; ++i) {
        event(WIFI_EVENT_STA_DISCONNECTED);
        poll_after(1000000);
        event(WIFI_EVENT_STA_CONNECTED);
        poll_after(1000000);
    }
    assert(stops==resets);
    poll_after(1000000);
    assert(stops==resets+1);
    associate();
    paired();
}
static void check_pause_and_public(void) {
    unsigned resets=stops, attempts=sockets;
    poll_after(0);
    suspended=true; poll_after(15000000);
    poll_after(25LL*86400000000);
    suspended=false; poll_after(0);
    mounted=false; poll_after(15000000);
    mounted=true; poll_after(60000000);
    assert(stops==resets && sockets==attempts+3);
    pending=true; poll_after(15000000);
    pending=false; holding=true; poll_after(60000000);
    assert(services==2 && stops==resets && sockets==attempts+3);
    assert(radio_enter_external());
    config=2;
    event(WIFI_EVENT_STA_CONNECTED);
    event(WIFI_EVENT_STA_DISCONNECTED);
    now+=60000000;
    assert(!station_ready(&gw) && stops==resets+1);
    assert(radio_restore_pair() && config==1);
    holding=false;
    associate();
    paired();
}
static void check_repeated_ap_loss(void) {
    // Repeatedly unplug the AP while the Station stays powered. Each failed
    // request gets a disconnect event except for the last one in each round.
    for (unsigned round=0; round<100; ++round) {
        unsigned resets=stops, attempts=calls;
        event(WIFI_EVENT_STA_DISCONNECTED);
        async_loss=true;
        for (unsigned i=0; i<160; ++i) poll_after(500000);
        assert(stops==resets+5 && running && calls>attempts+20);
        async_loss=false;
        for (unsigned i=0; i<7; ++i) poll_after(500000);
        event(WIFI_EVENT_STA_CONNECTED);
        paired();
        assert(stops==resets+5);
    }
    // The driver can also lose its own START event after a Wi-Fi restart.
    unsigned before=calls, resets=stops;
    delayed_start=true;
    poll_after(0); poll_after(15000000);
    delayed_start=false;
    poll_after(500000); poll_after(14999999);
    assert(calls==before && stops==resets+1);
    poll_after(1);
    assert(stops==resets+2);
    associate();
    paired();
}
static void check_restart_failure(void) {
    unsigned resets=stops, boots=starts, before=calls;
    poll_after(0);
    stop_err=ESP_FAIL;
    poll_after(15000000);
    poll_after(2999999);
    assert(stops==resets+1 && starts==boots && running);
    stop_err=ESP_OK; start_err=ESP_FAIL;
    poll_after(1);
    poll_after(2999999);
    assert(stops==resets+2 && starts==boots+1 && !running);
    poll_after(1);
    assert(stops==resets+2 && starts==boots+2 && !running);
    start_err=ESP_OK;
    suspended=true; poll_after(60000000);
    assert(!running && starts==boots+2);
    suspended=false; poll_after(0);
    assert(stops==resets+2 && starts==boots+3 && running && calls==before);
    associate();
    paired();

    // A public request can take over even when the paired restart failed.
    poll_after(0); start_err=ESP_FAIL; poll_after(15000000);
    assert(!running);
    start_err=ESP_OK;
    assert(radio_enter_external() && running);
    assert(radio_restore_pair());
    associate();
    paired();
}
int main(void) {
    check_channel();
    check_backoff();
    check_stalled_links();
    check_pause_and_public();
    check_repeated_ap_loss();
    check_restart_failure();
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "station.exe"
    subprocess.run(["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-DBRIDGE_AP=0",
                    "-x", "c", "-", "-o", str(exe)],
                   input=stubs + scoring + radio + loop_stubs + bridge + test,
                   text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("Station retry, 100 AP outages, lost events, IPv4/TCP, USB/public pause and driver restart OK")
