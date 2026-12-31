#pragma once
#include <stdbool.h>
#include <stdint.h>

enum { STATUS3=0x30, CLAIM3, KEEP3, CLOSE3, DIAG3, READY3, GRANT3, STATE3, ABORT3, PERF3, FAULT3, REBOOT3, BOOTLOADER3 };
enum { S3_DOWN, S3_ONLINE, S3_CLAIMED, S3_SYNCED, S3_READY, S3_ACTIVE, S3_CLOSING, S3_DRAINING };
enum { END_NONE, END_CLOSE, END_ABORT, END_EXPIRED, END_RESET, END_TCP, END_ROLE, END_USB, END_DRAIN_TIMEOUT, END_USB_STALL, END_TCP_STALL, END_TCP_ERROR };
enum { LINKS, EXPIRED, USB_FULL, TCP_WAIT, USB_PEAK, IN_DONE, TCP_TX, TCP_RX,
       WIFI_LOST, LAST_REASON, RSSI, SESSIONS };
typedef struct { uint8_t token[32], phase, role; } snapshot_t;

enum { BRIDGE_CHUNK = 8192, BRIDGE_BUFFER = 256 * 1024 };
typedef struct {
    uint8_t tx[BRIDGE_BUFFER], rx[BRIDGE_BUFFER];
} bridge_buffers_t;
void maintenance_request(uint8_t op);
void watchdog_progress(void);
void schedule_wake(void);
bool schedule_wait(bool want_usb, bool want_space);
void fault_init(void);
void fault_control(uint8_t op, bool ack);
void fault_read(uint8_t *data);
void fault_finish(uint8_t reason, uint32_t tx_pending, uint32_t rx_pending);
void perf_start(void);
void perf_sample(bool final);
void perf_wait(bool waiting);
void perf_submit(void);
void perf_complete(uint32_t bytes);
void perf_read(uint8_t *data);
int radio_rssi(void);
void usb_start(void);
void radio_start(void);
#if !BRIDGE_AP
void station_end_wait(void);
bool station_ready(uint32_t *gateway);
#endif
int peer_socket(void);
bool transfer(int fd, bridge_buffers_t *buffers);
void peer_close(int fd, bool drained);
void report_link(const uint8_t *generation, const uint8_t *key);
snapshot_t session_snapshot(void);
bool session_advance(uint8_t from, uint8_t to);
uint8_t session_end(uint8_t reason);
bool session_control(uint8_t op, uint16_t role, const uint8_t token[32]);
bool session_reply(uint8_t op, uint8_t *reply, uint16_t length);
void diag_add(unsigned index, uint32_t n);
void diag_peak(uint32_t n);
void diag_set(unsigned index, uint32_t n);
void diag_read(uint8_t *data);
void network_suspend(void);
bool radio_enter_external(void);
bool radio_restore_pair(void);
bool public_out(uint8_t op);
uint16_t public_out_len(uint8_t op);
bool public_in(uint8_t op, uint16_t len);
bool public_submit(uint8_t op, const uint8_t *data, uint16_t len);
bool public_fill(uint8_t op, uint16_t value, uint8_t *data, uint16_t len);
bool public_holding(void);
bool public_pending(void);
void public_start(bridge_buffers_t *buffers);
void public_service(void);
