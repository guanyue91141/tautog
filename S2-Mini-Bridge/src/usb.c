#include <stdio.h>
#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
typedef __CHAR16_TYPE__ char16_t;
#include "esp_mac.h"
#include "tinyusb.h"
#include "tinyusb_default_config.h"
#include "bridge.h"

// One interface, class 07 / subclass 00 / protocol 00. No HID.
static const tusb_desc_device_t dev = {
    .bLength = sizeof(tusb_desc_device_t), .bDescriptorType = TUSB_DESC_DEVICE,
    .bcdUSB = 0x0210, .bMaxPacketSize0 = 64,
    .idVendor = 0x03f0, .idProduct = 0x52b1, .bcdDevice = 0x0201,
    .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3, .bNumConfigurations = 1
};
static const uint8_t config[] = {
    TUD_CONFIG_DESCRIPTOR(1, 1, 0, TUD_CONFIG_DESC_LEN + 23, 0, 500),
    9, TUSB_DESC_INTERFACE, 0, 0, 2, 0x07, 0x00, 0x00, 4,
    7, TUSB_DESC_ENDPOINT, 0x01, TUSB_XFER_BULK, 0x40, 0x00, 0,
    7, TUSB_DESC_ENDPOINT, 0x81, TUSB_XFER_BULK, 0x40, 0x00, 0
};
static char serial[16];
static uint8_t mac[6];
static const char *strings[] = {
    (const char[]){9, 4}, "HP", "Printer", serial, "Printer"
};

// One non-composite device. WINUSB and the interface GUID belong directly
// to the device set, without configuration or function subset headers.
enum { MS_CODE = 0x20, MS_SET_LEN = 10 + 20 + 132 };
static const struct __attribute__((packed)) {
    uint8_t header[10 + 20 + 8];
    char16_t property[21];
    uint16_t data_size;
    char16_t guid[40];
} msos = {
    .header = {
        10,0,0,0, 0,0,3,6, MS_SET_LEN,0,
        20,0,3,0,'W','I','N','U','S','B',0,0, 0,0,0,0,0,0,0,0,
        132,0,4,0,7,0,42,0
    },
    .property = u"DeviceInterfaceGUIDs", .data_size = 80,
    .guid = u"{612216BE-AD68-4A84-9A12-7BA0846BC367}\0"
};
_Static_assert(sizeof(msos) == MS_SET_LEN, "MS OS length");
static const uint8_t bos[] = {
    TUD_BOS_DESCRIPTOR(TUD_BOS_DESC_LEN + TUD_BOS_MICROSOFT_OS_DESC_LEN, 1),
    TUD_BOS_MS_OS_20_DESCRIPTOR(sizeof(msos), MS_CODE)
};
const uint8_t *tud_descriptor_bos_cb(void) { return bos; }

static const char device_id[] =
    "\x00\x21"
    "MFG:HP;MDL:Printer;CLS:PRINTER;";
_Static_assert(sizeof(device_id) - 1 == 0x21, "printer device id length");

const uint8_t *tud_printer_get_device_id_cb(uint8_t itf)
{
    (void)itf;
    return (const uint8_t *)device_id;
}

uint8_t tud_printer_get_port_status_cb(uint8_t itf)
{
    (void)itf;
    return 0x18;
}

void tud_printer_soft_reset_cb(uint8_t itf)
{
    (void)itf;
    session_end(END_RESET);
    schedule_wake();
}

bool tud_vendor_control_xfer_cb(uint8_t port, uint8_t stage, tusb_control_request_t const *r)
{
    static uint8_t payload[128];
    // Only this USB task accepts commands. A new SETUP cancels an incomplete OUT.
    static uint8_t armed;
    static bool restarting;
    bool maintenance = r->bmRequestType == 0x41 &&
                       (r->bRequest == REBOOT3 || r->bRequest == BOOTLOADER3);
    if (stage == CONTROL_STAGE_SETUP) {
        armed = 0;
        if (restarting) return false;
    }
    if (stage == CONTROL_STAGE_SETUP || stage == CONTROL_STAGE_ACK)
        fault_control(r->bRequest, stage == CONTROL_STAGE_ACK);
    if (stage == CONTROL_STAGE_ACK) {
        if (maintenance && armed == r->bRequest) {
            armed = 0;
            restarting = true;
            maintenance_request(r->bRequest);
        }
        memset(payload, 0, sizeof(payload));
        return true;
    }
    if (stage == CONTROL_STAGE_DATA && r->bmRequestType == 0x41) {
        if (public_out(r->bRequest)) {
            bool ok = public_submit(r->bRequest, payload, r->wLength);
            if (ok && r->bRequest == 0x41) {
                tud_printer_read_flush();
                tud_printer_write_clear();
            }
            memset(payload, 0, sizeof(payload));
            return ok;
        }
        if (maintenance) {
            uint8_t phase = session_snapshot().phase;
            // MAC followed by a nonzero two-byte suffix also rejects short packets.
            bool valid = (phase == S3_DOWN || phase == S3_ONLINE) &&
                         !memcmp(payload, mac, 6) &&
                         !memcmp(payload + 6, r->bRequest == REBOOT3 ? "RB" : "DL", 2);
            memset(payload, 0, sizeof(payload));
            if (valid) armed = r->bRequest;
            return valid;
        }
        bool ok = session_control(r->bRequest, r->wValue, payload);
        // Only the TinyUSB task may reset the FIFO indices. Its endpoint
        // completions are serialized with this callback. The bridge is
        // gated until CLAIM and the host waits for control status before
        // sending S3TX. Never discard bytes on a rejected/repeated CLAIM.
        if (ok && r->bRequest == CLAIM3) {
            tud_printer_read_flush();
            tud_printer_write_clear();
        }
        if (ok && (r->bRequest == CLOSE3 || r->bRequest == ABORT3)) schedule_wake();
        memset(payload, 0, sizeof(payload));
        return ok;
    }
    if (stage != CONTROL_STAGE_SETUP) return true;
    memset(payload, 0, sizeof(payload));
    if (r->bmRequestType == 0xc0 && r->bRequest == MS_CODE && r->wIndex == 7 && !r->wValue)
        return tud_control_xfer(port, r, (void *)&msos, sizeof(msos));
    if (r->wIndex || r->wLength > sizeof(payload)) return false;
    if (r->bmRequestType == 0x41) {
        if (maintenance) {
            if (r->wValue || r->wLength != 8) return false;
            return tud_control_xfer(port, r, payload, 8);
        }
        if (public_out(r->bRequest)) {
            if (r->wValue || r->wLength != public_out_len(r->bRequest)) return false;
            return tud_control_xfer(port, r, payload, r->wLength);
        }
        if (r->wLength != 32) return false;
        switch (r->bRequest) {
        case CLAIM3: case READY3: case KEEP3: case CLOSE3: case ABORT3:
            return tud_control_xfer(port, r, payload, 32);
        default: return false;
        }
    }
    if (r->bmRequestType != 0xc1) return false;
    if (public_in(r->bRequest, r->wLength)) {
        if (!public_fill(r->bRequest, r->wValue, payload, r->wLength)) return false;
    } else if (r->wValue) return false;
    else if (r->bRequest == DIAG3 && r->wLength == 64) {
        diag_read(payload);
    } else if (r->bRequest == PERF3 && r->wLength == 64) {
        perf_read(payload);
    } else if (r->bRequest == FAULT3 && r->wLength == 64) {
        fault_read(payload);
    } else {
        if (!session_reply(r->bRequest, payload, r->wLength)) return false;
        if (r->bRequest == STATUS3) memcpy(payload+4, mac, 6);
    }
    if (tud_control_xfer(port, r, payload, r->wLength)) return true;
    memset(payload, 0, sizeof(payload));
    return false;
}

void usb_start(void)
{
    ESP_ERROR_CHECK(esp_read_mac(mac, ESP_MAC_WIFI_STA));
    snprintf(serial, sizeof(serial), "%02X%02X%02X%02X%02X%02X", MAC2STR(mac));
    tinyusb_config_t cfg = TINYUSB_DEFAULT_CONFIG();
    // Let endpoint completion finish before waking the priority-5 bridge.
    cfg.task.priority = 6;
    cfg.descriptor.device = &dev;
    cfg.descriptor.full_speed_config = config;
    cfg.descriptor.string = strings;
    cfg.descriptor.string_count = sizeof(strings) / sizeof(strings[0]);
    ESP_ERROR_CHECK(tinyusb_driver_install(&cfg));
}
