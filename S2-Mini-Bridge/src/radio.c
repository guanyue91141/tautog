#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_event.h"
#include "esp_wifi.h"
#include "esp_netif.h"
#include "nvs_flash.h"
#include "bridge.h"
#include "pair.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
static esp_netif_t *network;
#if !BRIDGE_AP
static portMUX_TYPE wifi_guard = portMUX_INITIALIZER_UNLOCKED;
static bool sta_associated;
static bool sta_connecting;
static TickType_t sta_next_retry;
static uint32_t sta_backoff_ms = 1000;

static void wifi_event(void *arg, esp_event_base_t base, int32_t id, void *data)
{
    (void)arg;
    (void)base;
    (void)data;
    TickType_t now = xTaskGetTickCount();
    portENTER_CRITICAL(&wifi_guard);
    if (id == WIFI_EVENT_STA_START) {
        sta_associated = false;
        sta_connecting = false;
        sta_backoff_ms = 1000;
        sta_next_retry = now;
    } else if (id == WIFI_EVENT_STA_CONNECTED) {
        sta_associated = true;
        sta_connecting = false;
        sta_backoff_ms = 1000;
    } else if (id == WIFI_EVENT_STA_DISCONNECTED) {
        diag_add(WIFI_LOST, 1);
        sta_associated = false;
        sta_connecting = false;
        sta_next_retry = now + pdMS_TO_TICKS(sta_backoff_ms);
        if (sta_backoff_ms < 3000) sta_backoff_ms += 1000;
    }
    portEXIT_CRITICAL(&wifi_guard);
}
#endif

void radio_start(void)
{
    // Never erase existing flash automatically after a failed initialization.
    ESP_ERROR_CHECK(nvs_flash_init());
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
        .channel = 6, .authmode = WIFI_AUTH_WPA2_PSK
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
    esp_netif_ip_info_t ip = {0};
    wifi_ap_record_t ap;
    bool associated = false;
    bool should_connect = false;
    TickType_t now = xTaskGetTickCount();
    portENTER_CRITICAL(&wifi_guard);
    associated = sta_associated;
    if (!sta_associated && !sta_connecting && (int32_t)(now - sta_next_retry) >= 0) {
        sta_connecting = true;
        should_connect = true;
    }
    portEXIT_CRITICAL(&wifi_guard);
    if (should_connect) {
        esp_err_t err = esp_wifi_connect();
        if (err != ESP_OK) {
            portENTER_CRITICAL(&wifi_guard);
            // A failed request may never produce a DISCONNECTED event.
            if (sta_connecting) {
                sta_connecting = false;
                sta_next_retry = xTaskGetTickCount() + pdMS_TO_TICKS(sta_backoff_ms);
                if (sta_backoff_ms < 3000) sta_backoff_ms += 1000;
            }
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
