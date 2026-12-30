#include <assert.h>
#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_event.h"
#include "esp_wifi.h"
#include "esp_netif.h"
#include "bridge.h"
#include TAUTOG_PAIR_HEADER

#ifndef BRIDGE_AP
#error Select ap or station
#endif
static esp_netif_t *network;
static bool external_mode;
static wifi_config_t saved_pair;
#if BRIDGE_AP
static esp_netif_t *extra_sta;
#endif
#if !BRIDGE_AP
static portMUX_TYPE wifi_guard = portMUX_INITIALIZER_UNLOCKED;
static bool sta_associated;
static bool sta_connecting;
// USB suspension can stop polling beyond half a 32-bit tick cycle.
static int64_t retry_at_us;
static unsigned backoff_s = 1;

// Caller owns wifi_guard. Both failure paths use the same retry clock.
static void defer_retry(void)
{
    sta_connecting = false;
    retry_at_us = esp_timer_get_time() + backoff_s * 1000000;
    if (backoff_s < 3) ++backoff_s;
}

static void wifi_event(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    (void)data;
    portENTER_CRITICAL(&wifi_guard);
    if (id == WIFI_EVENT_STA_START) {
        sta_associated = false;
        sta_connecting = false;
        backoff_s = 1;
        retry_at_us = 0;
    } else if (id == WIFI_EVENT_STA_CONNECTED) {
        sta_associated = true;
        sta_connecting = false;
        backoff_s = 1;
    } else if (id == WIFI_EVENT_STA_DISCONNECTED) {
        diag_add(WIFI_LOST, 1);
        sta_associated = false;
        if (external_mode) sta_connecting = false;
        else defer_retry();
    }
    portEXIT_CRITICAL(&wifi_guard);
}
#endif

#if BRIDGE_AP
// Scan once, before creating the AP. Prefer 6 on ties. Weight nearby
// overlapping channels and strong beacons more than faint distant ones.
static const uint8_t candidates[] = {6, 1, 11};
static void weigh(uint32_t scores[3], int channel, int rssi)
{
    if (channel < 1 || channel > 14) return;
    unsigned strength = rssi > -60 ? 16 : rssi > -75 ? 4 : 1;
    for (int i = 0; i < 3; ++i) {
        int distance = channel - candidates[i];
        if (distance < 0) distance = -distance;
        if (distance < 5) scores[i] += (unsigned)(5 - distance) * strength;
    }
}

static void weigh_ap(uint32_t scores[3], const wifi_ap_record_t *ap)
{
    weigh(scores, ap->primary, ap->rssi);
    if (ap->second == WIFI_SECOND_CHAN_ABOVE)
        weigh(scores, ap->primary + 4, ap->rssi);
    if (ap->second == WIFI_SECOND_CHAN_BELOW)
        weigh(scores, ap->primary - 4, ap->rssi);
}

static uint8_t choose_channel(const uint32_t scores[3])
{
    int best = 0;
    for (int i = 1; i < 3; ++i)
        if (scores[i] < scores[best]) best = i;
    return candidates[best];
}

static uint8_t startup_channel(void)
{
    uint32_t scores[3] = {0};
    if (esp_wifi_set_mode(WIFI_MODE_STA) != ESP_OK || esp_wifi_start() != ESP_OK)
        return 6;
    wifi_scan_config_t cfg = {.scan_type = WIFI_SCAN_TYPE_PASSIVE,
                              .scan_time.passive = 120, .show_hidden = true};
    uint16_t count = 0;
    bool ok = esp_wifi_scan_start(&cfg, true) == ESP_OK &&
              esp_wifi_scan_get_ap_num(&count) == ESP_OK;
    for (unsigned i = 0; ok && i < count; ++i) {
        wifi_ap_record_t record;
        ok = esp_wifi_scan_get_ap_record(&record) == ESP_OK;
        if (ok) weigh_ap(scores, &record);
    }
    esp_wifi_clear_ap_list();
    // A failed scan falls back to 6. A missing Wi-Fi driver at teardown
    // would also prevent bringing up the AP and is fatal.
    ESP_ERROR_CHECK(esp_wifi_stop());
    if (!ok || !count) {
        ESP_LOGW("S2", "Channel survey %s; using 6", ok ? "empty" : "failed");
        return 6;
    }
    return choose_channel(scores);
}
#endif

int radio_rssi(void)
{
#if BRIDGE_AP
    wifi_sta_list_t stations;
    if (esp_wifi_ap_get_sta_list(&stations) == ESP_OK && stations.num > 0)
        return stations.sta[0].rssi;
#else
    wifi_ap_record_t ap;
    if (esp_wifi_sta_get_ap_info(&ap) == ESP_OK) return ap.rssi;
#endif
    return 0;
}

void radio_start(void)
{
    ESP_ERROR_CHECK(esp_netif_init());
    ESP_ERROR_CHECK(esp_event_loop_create_default());
    network = BRIDGE_AP ? esp_netif_create_default_wifi_ap() : esp_netif_create_default_wifi_sta();
    assert(network);
    wifi_init_config_t init = WIFI_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_wifi_init(&init));
    ESP_ERROR_CHECK(esp_wifi_set_storage(WIFI_STORAGE_RAM));
#if BRIDGE_AP
    wifi_config_t wifi = { .ap = {
        .ssid = LINK_SSID, .password = LINK_KEY, .max_connection = 1,
        .channel = startup_channel(), .authmode = WIFI_AUTH_WPA2_PSK
    }};
    ESP_ERROR_CHECK(esp_wifi_set_mode(WIFI_MODE_AP));
    ESP_ERROR_CHECK(esp_wifi_set_config(WIFI_IF_AP, &wifi));
#else
    ESP_ERROR_CHECK(esp_event_handler_instance_register(WIFI_EVENT, ESP_EVENT_ANY_ID, &wifi_event, NULL, NULL));
    wifi_config_t wifi = { .sta = {
        .ssid = LINK_SSID, .password = LINK_KEY,
        .threshold.authmode = WIFI_AUTH_WPA2_PSK
    }};
    ESP_ERROR_CHECK(esp_wifi_set_mode(WIFI_MODE_STA));
    ESP_ERROR_CHECK(esp_wifi_set_config(WIFI_IF_STA, &wifi));
#endif
    ESP_ERROR_CHECK(esp_wifi_start());
#if !BRIDGE_AP
    ESP_ERROR_CHECK(esp_wifi_set_ps(WIFI_PS_NONE));
#endif
}

#if !BRIDGE_AP
bool station_ready(uint32_t *gateway)
{
    if (external_mode) return false;
    esp_netif_ip_info_t ip = {0};
    wifi_ap_record_t ap;
    bool associated = false;
    bool should_connect = false;
    portENTER_CRITICAL(&wifi_guard);
    associated = sta_associated;
    if (!sta_associated && !sta_connecting && esp_timer_get_time() >= retry_at_us) {
        sta_connecting = true;
        should_connect = true;
    }
    portEXIT_CRITICAL(&wifi_guard);
    if (should_connect) {
        esp_err_t err = esp_wifi_connect();
        if (err != ESP_OK) {
            portENTER_CRITICAL(&wifi_guard);
            // A failed request may never produce a DISCONNECTED event.
            if (sta_connecting) defer_retry();
            portEXIT_CRITICAL(&wifi_guard);
        }
        return false;
    }
    if (!associated || esp_wifi_sta_get_ap_info(&ap) != ESP_OK) return false;
    if (esp_netif_get_ip_info(network, &ip) != ESP_OK || !ip.gw.addr) return false;
    *gateway = ip.gw.addr;
    diag_set(RSSI, (uint32_t)(int32_t)ap.rssi);
    return true;
}
#endif

bool radio_enter_external(void)
{
    if (external_mode) return true;
    wifi_interface_t iface = BRIDGE_AP ? WIFI_IF_AP : WIFI_IF_STA;
    if (esp_wifi_get_config(iface, &saved_pair) != ESP_OK) return false;
    network_suspend();
#if BRIDGE_AP
    if (!extra_sta) extra_sta = esp_netif_create_default_wifi_sta();
    if (!extra_sta) return false;
#endif
    if (esp_wifi_stop() != ESP_OK) return false;
    external_mode = true;
    if (esp_wifi_set_mode(WIFI_MODE_STA) != ESP_OK || esp_wifi_start() != ESP_OK) {
        radio_restore_pair();
        return false;
    }
    esp_wifi_set_ps(WIFI_PS_NONE);
    return true;
}

bool radio_restore_pair(void)
{
    if (!external_mode) return true;
    esp_wifi_stop();
#if BRIDGE_AP
    if (esp_wifi_set_mode(WIFI_MODE_AP) != ESP_OK ||
        esp_wifi_set_config(WIFI_IF_AP, &saved_pair) != ESP_OK) return false;
#else
    if (esp_wifi_set_mode(WIFI_MODE_STA) != ESP_OK ||
        esp_wifi_set_config(WIFI_IF_STA, &saved_pair) != ESP_OK) return false;
    portENTER_CRITICAL(&wifi_guard);
    sta_associated = false;
    sta_connecting = false;
    retry_at_us = 0;
    backoff_s = 1;
    portEXIT_CRITICAL(&wifi_guard);
#endif
    if (esp_wifi_start() != ESP_OK) return false;
    external_mode = false;
#if !BRIDGE_AP
    esp_wifi_set_ps(WIFI_PS_NONE);
#endif
    return true;
}
