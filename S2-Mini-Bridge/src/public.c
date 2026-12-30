#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/stream_buffer.h"
#include "esp_log.h"
#include "esp_wifi.h"
#include "esp_event.h"
#include "esp_netif.h"
#include "nvs.h"
#include "mbedtls/platform_util.h"
#include "esp_websocket_client.h"
#include "esp_crt_bundle.h"
#include "tusb.h"
#include "bridge.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif

enum {
    NET_IDLE = 0,
    NET_SCAN = 1,
    NET_JOIN = 2,
    NET_WIFI = 3,
    NET_WSS = 4,
    NET_FAIL = 5,
    NET_SETUP = 6
};
enum { FAIL_NONE, FAIL_AUTH, FAIL_TIMEOUT, FAIL_WSS, FAIL_UNSAVED };
enum { REQ_NONE, REQ_SCAN, REQ_JOIN, REQ_FORGET, REQ_OPEN, REQ_STOP };

#define MAX_AP 16

typedef struct {
    int8_t rssi;
    uint8_t auth;
    uint8_t ssid_len;
    uint8_t channel;
    uint8_t ssid[32];
} ap_t;

static portMUX_TYPE pub_mux = portMUX_INITIALIZER_UNLOCKED;
static StreamBufferHandle_t from_net;
static esp_websocket_client_handle_t ws;
static bool holding;
static bool has_ip;
static bool streaming;
static bool pending_open;
static bool want_save;
static bool drop_ws;
static bool overflow;
static uint8_t request;
static uint8_t state;
static uint8_t fail;
static uint8_t saved;
static uint8_t ssid_len;
static uint8_t ssid[32];
static uint8_t ip[4];
static int8_t rssi;
static uint8_t join_ssid_len;
static uint8_t join_pass_len;
static uint8_t join_ssid[32];
static uint8_t join_pass[64];
static char url[128];
static ap_t aps[MAX_AP];
static uint8_t ap_count;
static uint8_t pend[1024];
static unsigned pend_len, pend_off;
static TickType_t join_deadline;
static bool handlers_ready;

bool public_holding(void)
{
    bool value;
    portENTER_CRITICAL(&pub_mux);
    value = holding;
    portEXIT_CRITICAL(&pub_mux);
    return value;
}

bool public_pending(void)
{
    bool value;
    portENTER_CRITICAL(&pub_mux);
    value = request != REQ_NONE || drop_ws || pending_open;
    portEXIT_CRITICAL(&pub_mux);
    return value;
}

static bool pair_claimed(void)
{
    uint8_t phase = session_snapshot().phase;
    return phase >= S3_CLAIMED;
}

bool public_out(uint8_t op)
{
    return op == 0x3d || op == 0x3e || op == 0x3f || op == 0x41 || op == 0x42;
}

uint16_t public_out_len(uint8_t op)
{
    if (op == 0x3e || op == 0x41) return 128;
    if (op == 0x3d || op == 0x3f || op == 0x42) return 1;
    return 0;
}

bool public_in(uint8_t op, uint16_t len)
{
    return (op == 0x40 && len == 64) || (op == 0x43 && len == 40);
}

static void status_ssid(const uint8_t *name, uint8_t len)
{
    if (len > 32) len = 32;
    memset(ssid, 0, sizeof(ssid));
    memcpy(ssid, name, len);
    ssid_len = len;
}

static bool load_saved(uint8_t *name, uint8_t *name_len, uint8_t *pass, uint8_t *pass_len)
{
    nvs_handle_t nvs;
    if (nvs_open("tautog", NVS_READONLY, &nvs) != ESP_OK) return false;
    size_t nlen = 32, plen = 64;
    bool ok = nvs_get_blob(nvs, "ssid", name, &nlen) == ESP_OK && nlen >= 1 && nlen <= 32;
    if (ok) {
        esp_err_t err = nvs_get_blob(nvs, "psk", pass, &plen);
        if (err == ESP_ERR_NVS_NOT_FOUND) plen = 0;
        else ok = err == ESP_OK && (plen == 0 || (plen >= 8 && plen <= 63));
    }
    nvs_close(nvs);
    if (!ok) {
        mbedtls_platform_zeroize(pass, 64);
        return false;
    }
    *name_len = (uint8_t)nlen;
    *pass_len = (uint8_t)plen;
    return true;
}

static void remember_current(void)
{
    wifi_config_t cfg = {0};
    if (esp_wifi_get_config(WIFI_IF_STA, &cfg) != ESP_OK) return;
    uint8_t nlen = strnlen((char *)cfg.sta.ssid, 32);
    uint8_t plen = strnlen((char *)cfg.sta.password, 64);
    if (nlen < 1 || (plen != 0 && (plen < 8 || plen > 63))) {
        mbedtls_platform_zeroize(&cfg, sizeof(cfg));
        return;
    }
    nvs_handle_t nvs;
    if (nvs_open("tautog", NVS_READWRITE, &nvs) == ESP_OK) {
        if (nvs_set_blob(nvs, "ssid", cfg.sta.ssid, nlen) == ESP_OK &&
            nvs_set_blob(nvs, "psk", cfg.sta.password, plen) == ESP_OK)
            nvs_commit(nvs);
        nvs_close(nvs);
    }
    portENTER_CRITICAL(&pub_mux);
    status_ssid(cfg.sta.ssid, nlen);
    saved = 1;
    portEXIT_CRITICAL(&pub_mux);
    mbedtls_platform_zeroize(&cfg, sizeof(cfg));
}

static void forget_saved(void)
{
    nvs_handle_t nvs;
    if (nvs_open("tautog", NVS_READWRITE, &nvs) == ESP_OK) {
        nvs_erase_key(nvs, "ssid");
        nvs_erase_key(nvs, "psk");
        nvs_commit(nvs);
        nvs_close(nvs);
    }
    portENTER_CRITICAL(&pub_mux);
    saved = 0;
    ssid_len = 0;
    memset(ssid, 0, sizeof(ssid));
    portEXIT_CRITICAL(&pub_mux);
}

bool public_submit(uint8_t op, const uint8_t *data, uint16_t len)
{
    if (len != public_out_len(op)) return false;
    if (op != 0x42 && pair_claimed()) return false;
    portENTER_CRITICAL(&pub_mux);
    if (op == 0x3d) {
        request = REQ_SCAN;
        holding = true;
    } else if (op == 0x3f) {
        request = REQ_FORGET;
        holding = true;
    } else if (op == 0x42) {
        request = REQ_STOP;
    } else if (op == 0x3e) {
        uint8_t nlen = data[0], plen = data[1];
        if (nlen < 1 || nlen > 32 || !(plen == 0 || (plen >= 8 && plen <= 63))) {
            portEXIT_CRITICAL(&pub_mux);
            return false;
        }
        join_ssid_len = nlen;
        join_pass_len = plen;
        memset(join_ssid, 0, sizeof(join_ssid));
        memset(join_pass, 0, sizeof(join_pass));
        memcpy(join_ssid, data + 2, nlen);
        memcpy(join_pass, data + 34, plen);
        request = REQ_JOIN;
        holding = true;
    } else if (op == 0x41) {
        size_t n = strnlen((const char *)data, len);
        if (n < 8 || n > 120 || memcmp(data, "wss://", 6) || memchr(data, ' ', n)) {
            portEXIT_CRITICAL(&pub_mux);
            return false;
        }
        memset(url, 0, sizeof(url));
        memcpy(url, data, n);
        request = REQ_OPEN;
        holding = true;
    } else {
        portEXIT_CRITICAL(&pub_mux);
        return false;
    }
    portEXIT_CRITICAL(&pub_mux);
    schedule_wake();
    return true;
}

bool public_fill(uint8_t op, uint16_t value, uint8_t *out, uint16_t len)
{
    if (!public_in(op, len)) return false;
    memset(out, 0, len);
    portENTER_CRITICAL(&pub_mux);
    if (op == 0x40) {
        if (value) {
            portEXIT_CRITICAL(&pub_mux);
            return false;
        }
        out[0] = state;
        out[1] = (uint8_t)rssi;
        out[2] = saved;
        out[3] = ssid_len;
        memcpy(out + 4, ssid, ssid_len);
        memcpy(out + 36, ip, 4);
        out[40] = fail;
        out[41] = ap_count;
        out[42] = streaming;
    } else {
        if (value >= ap_count) {
            portEXIT_CRITICAL(&pub_mux);
            return true;
        }
        const ap_t *ap = &aps[value];
        out[0] = (uint8_t)ap->rssi;
        out[1] = ap->auth;
        out[2] = ap->ssid_len;
        out[3] = ap->channel;
        memcpy(out + 4, ap->ssid, ap->ssid_len);
    }
    portEXIT_CRITICAL(&pub_mux);
    return true;
}

static void set_fail(uint8_t code)
{
    portENTER_CRITICAL(&pub_mux);
    streaming = false;
    state = NET_FAIL;
    fail = code;
    pending_open = false;
    drop_ws = true;
    portEXIT_CRITICAL(&pub_mux);
}

static void add_ap(const wifi_ap_record_t *ap)
{
    uint8_t len = strnlen((const char *)ap->ssid, 32);
    if (!len) return;
    for (uint8_t i = 0; i < ap_count; ++i) {
        if (aps[i].ssid_len == len && !memcmp(aps[i].ssid, ap->ssid, len)) {
            if (ap->rssi > aps[i].rssi) {
                aps[i].rssi = ap->rssi;
                aps[i].auth = ap->authmode == WIFI_AUTH_OPEN ? 1 : 2;
                aps[i].channel = ap->primary;
            }
            return;
        }
    }
    uint8_t slot;
    if (ap_count < MAX_AP) slot = ap_count++;
    else {
        slot = 0;
        for (uint8_t i = 1; i < ap_count; ++i)
            if (aps[i].rssi < aps[slot].rssi) slot = i;
        if (ap->rssi <= aps[slot].rssi) return;
    }
    memset(&aps[slot], 0, sizeof(aps[slot]));
    aps[slot].rssi = ap->rssi;
    aps[slot].auth = ap->authmode == WIFI_AUTH_OPEN ? 1 : 2;
    aps[slot].ssid_len = len;
    aps[slot].channel = ap->primary;
    memcpy(aps[slot].ssid, ap->ssid, len);
}

static void sort_aps(void)
{
    for (uint8_t i = 1; i < ap_count; ++i) {
        ap_t item = aps[i];
        int j = i;
        while (j > 0 && aps[j - 1].rssi < item.rssi) {
            aps[j] = aps[j - 1];
            --j;
        }
        aps[j] = item;
    }
}

static void on_wifi(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    if (id == WIFI_EVENT_SCAN_DONE) {
        uint16_t count = 20;
        wifi_ap_record_t found[20];
        esp_err_t got = esp_wifi_scan_get_ap_records(&count, found);
        esp_wifi_clear_ap_list();
        portENTER_CRITICAL(&pub_mux);
        if (got == ESP_OK) {
            ap_count = 0;
            for (uint16_t i = 0; i < count; ++i) add_ap(&found[i]);
            sort_aps();
        }
        if (state == NET_SCAN) state = has_ip ? NET_WIFI : NET_SETUP;
        portEXIT_CRITICAL(&pub_mux);
    } else if (id == WIFI_EVENT_STA_DISCONNECTED && public_holding()) {
        const wifi_event_sta_disconnected_t *disc = data;
        portENTER_CRITICAL(&pub_mux);
        has_ip = false;
        memset(ip, 0, sizeof(ip));
        uint8_t now = state;
        bool live = streaming;
        portEXIT_CRITICAL(&pub_mux);
        if (disc->reason == WIFI_REASON_ASSOC_LEAVE) return;
        if (now == NET_JOIN) {
            bool auth = disc->reason == WIFI_REASON_AUTH_EXPIRE ||
                        disc->reason == WIFI_REASON_4WAY_HANDSHAKE_TIMEOUT ||
                        disc->reason == WIFI_REASON_AUTH_FAIL ||
                        disc->reason == WIFI_REASON_HANDSHAKE_TIMEOUT ||
                        disc->reason == WIFI_REASON_CONNECTION_FAIL;
            set_fail(auth ? FAIL_AUTH : FAIL_TIMEOUT);
        } else if (now == NET_WSS || live) {
            set_fail(FAIL_TIMEOUT);
        }
    }
}

static void on_ip(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    if (id != IP_EVENT_STA_GOT_IP) return;
    const ip_event_got_ip_t *event = data;
    const uint8_t *octets = (const uint8_t *)&event->ip_info.ip.addr;
    wifi_ap_record_t ap = {0};
    int8_t level = 0;
    if (esp_wifi_sta_get_ap_info(&ap) == ESP_OK) level = ap.rssi;
    bool save = false;
    portENTER_CRITICAL(&pub_mux);
    memcpy(ip, octets, 4);
    rssi = level;
    has_ip = true;
    fail = FAIL_NONE;
    if (ap.ssid[0]) status_ssid(ap.ssid, strnlen((char *)ap.ssid, 32));
    if (state == NET_JOIN || state == NET_SCAN || state == NET_SETUP || state == NET_FAIL)
        state = NET_WIFI;
    save = want_save;
    want_save = false;
    portEXIT_CRITICAL(&pub_mux);
    if (save) remember_current();
}

static bool connect_saved(void)
{
    uint8_t name[32] = {0}, pass[64] = {0}, nlen = 0, plen = 0;
    if (!load_saved(name, &nlen, pass, &plen)) {
        mbedtls_platform_zeroize(pass, sizeof(pass));
        return false;
    }
    wifi_config_t cfg = {0};
    memcpy(cfg.sta.ssid, name, nlen);
    memcpy(cfg.sta.password, pass, plen);
    cfg.sta.threshold.authmode = plen ? WIFI_AUTH_WPA2_PSK : WIFI_AUTH_OPEN;
    bool ok = radio_enter_external() && esp_wifi_set_config(WIFI_IF_STA, &cfg) == ESP_OK &&
              esp_wifi_connect() == ESP_OK;
    mbedtls_platform_zeroize(pass, sizeof(pass));
    mbedtls_platform_zeroize(&cfg, sizeof(cfg));
    if (!ok) return false;
    portENTER_CRITICAL(&pub_mux);
    status_ssid(name, nlen);
    state = NET_JOIN;
    fail = FAIL_NONE;
    join_deadline = xTaskGetTickCount() + pdMS_TO_TICKS(20000);
    portEXIT_CRITICAL(&pub_mux);
    return true;
}

static void close_ws(void)
{
    overflow = false;
    pend_len = pend_off = 0;
    if (from_net) xStreamBufferReset(from_net);
    if (ws) {
        esp_websocket_client_stop(ws);
        esp_websocket_client_destroy(ws);
        ws = NULL;
    }
    portENTER_CRITICAL(&pub_mux);
    streaming = false;
    portEXIT_CRITICAL(&pub_mux);
}

static void ws_event(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    if (id == WEBSOCKET_EVENT_CONNECTED) {
        portENTER_CRITICAL(&pub_mux);
        streaming = true;
        state = NET_WSS;
        fail = FAIL_NONE;
        pending_open = false;
        portEXIT_CRITICAL(&pub_mux);
    } else if (id == WEBSOCKET_EVENT_DATA) {
        const esp_websocket_event_data_t *event = data;
        if (event->op_code == 0x2 && event->data_len > 0 && from_net) {
            size_t sent = xStreamBufferSend(from_net, event->data_ptr, event->data_len, 0);
            if (sent != event->data_len) {
                portENTER_CRITICAL(&pub_mux);
                overflow = true;
                portEXIT_CRITICAL(&pub_mux);
            }
        }
    } else if (id == WEBSOCKET_EVENT_DISCONNECTED || id == WEBSOCKET_EVENT_ERROR) {
        portENTER_CRITICAL(&pub_mux);
        bool live = streaming || state == NET_WSS;
        streaming = false;
        if (live && state != NET_FAIL) {
            state = NET_FAIL;
            fail = FAIL_WSS;
        }
        pending_open = false;
        drop_ws = true;
        portEXIT_CRITICAL(&pub_mux);
    }
}

static void open_ws(void)
{
    close_ws();
    portENTER_CRITICAL(&pub_mux);
    drop_ws = false;
    portEXIT_CRITICAL(&pub_mux);
    esp_websocket_client_config_t cfg = {
        .uri = url,
        .crt_bundle_attach = esp_crt_bundle_attach,
        .disable_auto_reconnect = true,
        .ping_interval_sec = 20,
        .network_timeout_ms = 10000,
        .buffer_size = 2048,
        .task_stack = 8192,
    };
    ws = esp_websocket_client_init(&cfg);
    if (!ws ||
        esp_websocket_register_events(ws, WEBSOCKET_EVENT_ANY, ws_event, NULL) != ESP_OK ||
        esp_websocket_client_start(ws) != ESP_OK) {
        close_ws();
        set_fail(FAIL_WSS);
        return;
    }
    portENTER_CRITICAL(&pub_mux);
    state = NET_WSS;
    fail = FAIL_NONE;
    portEXIT_CRITICAL(&pub_mux);
}

static void apply_join(void)
{
    uint8_t nlen, plen, name[32], pass[64];
    portENTER_CRITICAL(&pub_mux);
    nlen = join_ssid_len;
    plen = join_pass_len;
    memcpy(name, join_ssid, sizeof(name));
    memcpy(pass, join_pass, sizeof(pass));
    memset(join_pass, 0, sizeof(join_pass));
    want_save = true;
    portEXIT_CRITICAL(&pub_mux);
    wifi_config_t cfg = {0};
    memcpy(cfg.sta.ssid, name, nlen);
    memcpy(cfg.sta.password, pass, plen);
    cfg.sta.threshold.authmode = plen ? WIFI_AUTH_WPA2_PSK : WIFI_AUTH_OPEN;
    bool ok = radio_enter_external() && esp_wifi_set_config(WIFI_IF_STA, &cfg) == ESP_OK &&
              esp_wifi_connect() == ESP_OK;
    mbedtls_platform_zeroize(pass, sizeof(pass));
    mbedtls_platform_zeroize(&cfg, sizeof(cfg));
    if (!ok) {
        set_fail(FAIL_TIMEOUT);
        return;
    }
    portENTER_CRITICAL(&pub_mux);
    status_ssid(name, nlen);
    state = NET_JOIN;
    fail = FAIL_NONE;
    join_deadline = xTaskGetTickCount() + pdMS_TO_TICKS(20000);
    portEXIT_CRITICAL(&pub_mux);
}

static void restore_radio(void)
{
    close_ws();
    pending_open = false;
    radio_restore_pair();
    portENTER_CRITICAL(&pub_mux);
    holding = false;
    has_ip = false;
    streaming = false;
    state = NET_IDLE;
    fail = FAIL_NONE;
    memset(ip, 0, sizeof(ip));
    pend_len = pend_off = 0;
    portEXIT_CRITICAL(&pub_mux);
}

void public_service(void)
{
    uint8_t req = REQ_NONE;
    portENTER_CRITICAL(&pub_mux);
    req = request;
    request = REQ_NONE;
    portEXIT_CRITICAL(&pub_mux);
    if (req == REQ_STOP) {
        restore_radio();
        return;
    }
    if (req == REQ_SCAN) {
        if (radio_enter_external()) {
            portENTER_CRITICAL(&pub_mux);
            ap_count = 0;
            state = NET_SCAN;
            fail = FAIL_NONE;
            portEXIT_CRITICAL(&pub_mux);
            wifi_scan_config_t cfg = {.show_hidden = true};
            esp_wifi_scan_stop();
            if (esp_wifi_scan_start(&cfg, false) != ESP_OK) set_fail(FAIL_TIMEOUT);
        } else set_fail(FAIL_TIMEOUT);
    } else if (req == REQ_JOIN) {
        apply_join();
    } else if (req == REQ_FORGET) {
        forget_saved();
        esp_wifi_disconnect();
        portENTER_CRITICAL(&pub_mux);
        has_ip = false;
        memset(ip, 0, sizeof(ip));
        if (state != NET_WSS) state = NET_SETUP;
        portEXIT_CRITICAL(&pub_mux);
    } else if (req == REQ_OPEN) {
        bool up;
        portENTER_CRITICAL(&pub_mux);
        pending_open = true;
        up = has_ip;
        portEXIT_CRITICAL(&pub_mux);
        if (up) open_ws();
        else if (!connect_saved()) set_fail(FAIL_UNSAVED);
    }

    bool start = false;
    bool drop = false;
    bool failed = false;
    portENTER_CRITICAL(&pub_mux);
    if (state == NET_JOIN && !has_ip && (int32_t)(xTaskGetTickCount() - join_deadline) >= 0) {
        portEXIT_CRITICAL(&pub_mux);
        set_fail(FAIL_TIMEOUT);
    } else {
        start = pending_open && has_ip && !ws && state != NET_FAIL;
        drop = drop_ws;
        drop_ws = false;
        failed = overflow;
        overflow = false;
        portEXIT_CRITICAL(&pub_mux);
    }
    if (drop) close_ws();
    if (start) open_ws();
    if (failed) {
        set_fail(FAIL_WSS);
        close_ws();
        return;
    }
    if (!streaming || !ws) return;

    if (pend_off < pend_len) {
        uint32_t avail = tud_printer_write_available();
        uint32_t n = pend_len - pend_off;
        if (n > avail) n = avail;
        if (n) pend_off += tud_printer_write(pend + pend_off, n);
        tud_printer_write_flush();
        if (pend_off < pend_len) return;
        pend_len = pend_off = 0;
    }
    if (from_net && pend_len == 0) {
        size_t n = xStreamBufferReceive(from_net, pend, sizeof(pend), 0);
        if (n) {
            pend_len = (unsigned)n;
            pend_off = 0;
        }
    }
    if (!esp_websocket_client_is_connected(ws)) return;
    uint8_t buf[1024];
    size_t got = tud_printer_read(buf, sizeof(buf));
    if (!got) return;
    int sent = esp_websocket_client_send_bin(ws, (const char *)buf, (int)got, pdMS_TO_TICKS(1000));
    if (sent != (int)got) {
        set_fail(FAIL_WSS);
        close_ws();
    }
}

void public_start(void)
{
    esp_log_level_set("websocket_client", ESP_LOG_ERROR);
    esp_log_level_set("transport_ws", ESP_LOG_ERROR);
    from_net = xStreamBufferCreate(16 * 1024, 1);
    ESP_ERROR_CHECK(from_net ? ESP_OK : ESP_ERR_NO_MEM);
    uint8_t name[32] = {0}, pass[64] = {0}, nlen = 0, plen = 0;
    if (load_saved(name, &nlen, pass, &plen)) {
        saved = 1;
        status_ssid(name, nlen);
    }
    mbedtls_platform_zeroize(pass, sizeof(pass));
    if (!handlers_ready) {
        ESP_ERROR_CHECK(esp_event_handler_instance_register(
            WIFI_EVENT, ESP_EVENT_ANY_ID, on_wifi, NULL, NULL));
        ESP_ERROR_CHECK(esp_event_handler_instance_register(
            IP_EVENT, IP_EVENT_STA_GOT_IP, on_ip, NULL, NULL));
        handlers_ready = true;
    }
}
