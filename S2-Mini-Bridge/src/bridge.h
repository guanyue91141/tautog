#pragma once
#include <stdbool.h>
#include <stdint.h>

enum { STATUS3=0x30, CLAIM3, KEEP3, CLOSE3, DIAG3, READY3, GRANT3, STATE3, ABORT3, PERF3 };
enum { S3_DOWN, S3_ONLINE, S3_CLAIMED, S3_SYNCED, S3_READY, S3_ACTIVE, S3_CLOSING, S3_DRAINING };
enum { END_NONE, END_CLOSE, END_ABORT, END_EXPIRED, END_RESET, END_TCP, END_ROLE, END_USB, END_DRAIN_TIMEOUT, END_USB_STALL };
enum { LINKS, EXPIRED, USB_FULL, TCP_WAIT, USB_PEAK, DMA_DONE, TCP_TX, TCP_RX,
       WIFI_LOST, LAST_REASON, RSSI, SESSIONS };
typedef struct { uint8_t token[32], phase, role; } snapshot_t;

enum { BRIDGE_CHUNK = 4096 };
void schedule_start(void);
void schedule_wake(void);
void schedule_wait(int fd, bool want_rx, bool want_tx, bool want_usb, bool want_space);
void perf_start(void);
void perf_sample(bool final);
void perf_wait(bool waiting);
void perf_bytes(uint32_t n);
void perf_read(uint8_t *data);
int radio_rssi(void);
void usb_start(void);
void radio_start(void);
bool station_ready(uint32_t *gateway);
int peer_socket(void);
void transfer(int fd);
void report_link(const uint8_t *generation, const uint8_t *key);
snapshot_t session_snapshot(void);
bool session_advance(uint8_t from, uint8_t to);
void session_end(uint8_t reason);
bool session_control(uint8_t op, uint16_t role, const uint8_t token[32]);
bool session_reply(uint8_t op, uint8_t *reply, uint16_t length);
void diag_add(unsigned index, uint32_t n);
void diag_peak(uint32_t n);
void diag_set(unsigned index, uint32_t n);
void diag_read(uint8_t *data);
uint32_t diag_dma_count(void);
