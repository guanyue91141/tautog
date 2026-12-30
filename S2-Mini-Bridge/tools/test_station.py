"""Exercise Station retry scheduling with synchronous and asynchronous failures."""
from pathlib import Path
import subprocess
import tempfile

source = (Path(__file__).resolve().parents[1] / "src/radio.c").read_text(encoding="utf8")
events = source[source.index("static bool external_mode;"):source.index("static wifi_config_t saved_pair;")]
events += source[source.index("static portMUX_TYPE wifi_guard"):source.index("#endif\n\n#if BRIDGE_AP")]
scoring = source[source.index("static const uint8_t candidates"):source.index("static uint8_t startup_channel")]
retry = source[source.index("    if (external_mode) return false;"):source.index("    esp_netif_ip_info_t ip = ")]
retry += source[source.index("    bool associated ="):source.index("    if (!associated ||")]

stubs = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
enum { WIFI_SECOND_CHAN_NONE, WIFI_SECOND_CHAN_ABOVE, WIFI_SECOND_CHAN_BELOW };
typedef struct {int primary, second, rssi;} wifi_ap_record_t;
typedef int esp_event_base_t, esp_err_t, portMUX_TYPE;
enum { WIFI_EVENT_STA_START, WIFI_EVENT_STA_CONNECTED, WIFI_EVENT_STA_DISCONNECTED };
enum { ESP_OK, ESP_ERR_WIFI_CONN, ESP_FAIL };
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) ((void)(p))
#define portEXIT_CRITICAL(p) ((void)(p))
#define diag_add(...) ((void)0)
static int64_t now;
static unsigned calls;
static esp_err_t result;
static int64_t esp_timer_get_time(void) { return now * 1000; }
static esp_err_t esp_wifi_connect(void) { ++calls; return result; }
"""
test = r"""
    return associated ? 1 : -1;
}
int main(void) {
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
    now = UINT32_MAX - 500;
    wifi_event(NULL, 0, WIFI_EVENT_STA_START, NULL);
    result = ESP_ERR_WIFI_CONN;
    assert(poll_station() < 0 && calls == 1);
    now += 999;
    assert(poll_station() < 0 && calls == 1);
    result = ESP_FAIL;
    ++now;
    assert(poll_station() < 0 && calls == 2);
    now += 1999;
    assert(poll_station() < 0 && calls == 2);
    result = ESP_OK;
    ++now;
    assert(poll_station() < 0 && calls == 3);
    now += 4000;
    assert(poll_station() < 0 && calls == 3);
    wifi_event(NULL, 0, WIFI_EVENT_STA_CONNECTED, NULL);
    assert(poll_station() == 1 && calls == 3);
    wifi_event(NULL, 0, WIFI_EVENT_STA_DISCONNECTED, NULL);
    now += 999;
    assert(poll_station() < 0 && calls == 3);
    ++now;
    assert(poll_station() < 0 && calls == 4);
    // While USB is suspended the task may not poll for weeks.
    wifi_event(NULL, 0, WIFI_EVENT_STA_DISCONNECTED, NULL);
    now += 25LL * 86400000;
    result = ESP_FAIL;
    assert(poll_station() < 0 && calls == 5);
    now += 2999;
    assert(poll_station() < 0 && calls == 5);
    ++now;
    assert(poll_station() < 0 && calls == 6);
    now += 100LL * 86400000;
    result = ESP_OK;
    assert(poll_station() < 0 && calls == 7);
    assert(poll_station() < 0 && calls == 7);
    external_mode = true;
    int64_t before = retry_at_us;
    wifi_event(NULL, 0, WIFI_EVENT_STA_DISCONNECTED, NULL);
    assert(!sta_connecting && retry_at_us == before);
    now += 10000;
    assert(poll_station() < 0 && calls == 7);
    external_mode = false;
    assert(poll_station() < 0 && calls == 8);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "station.exe"
    subprocess.run(["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                   input=stubs + scoring + events + "static int poll_station(void) {\n" + retry.replace("return false;", "return -1;") + test,
                   text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)
    print("Station retry, 32-bit boundary and long USB suspension OK")
