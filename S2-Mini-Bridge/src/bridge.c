#include "errno.h"
#include "fcntl.h"
#include "string.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "esp_log.h"
#include "esp_random.h"
#include "mbedtls/md.h"
#include "mbedtls/platform_util.h"
#include "lwip/sockets.h"
#include "lwip/tcp.h"
#include "tusb.h"
#include "bridge.h"
#include "pair.h"

#ifndef BRIDGE_AP
#error Select ap or station
#endif
static const char *TAG = "S2";
// Both boards contribute fresh entropy. Only the derived key crosses USB.
static bool establish(int fd, uint8_t generation[16], uint8_t key[32])
{
    struct timeval timeout = {.tv_sec = 2};
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout))
        || setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout))
        || fcntl(fd, F_SETFL, 0) < 0) return false;
    struct {
        uint8_t domain[16];
        uint8_t hello[2][20];
    } context = {.domain = "tautog/s2/psk/v3"};
    uint8_t *local = context.hello[BRIDGE_AP ? 0 : 1];
    uint8_t *peer = context.hello[BRIDGE_AP ? 1 : 0];
    memcpy(local, BRIDGE_AP ? "S2A3" : "S2B3", 4);
    esp_fill_random(local + 4, 16);
    size_t written = 0, received = 0;
    while (written < 20) {
        int n = send(fd, local + written, 20 - written, 0);
        if (n <= 0) return false;
        written += n;
    }
    while (received < 20) {
        int n = recv(fd, peer + received, 20 - received, 0);
        if (n <= 0) return false;
        received += n;
    }
    if (memcmp(peer, BRIDGE_AP ? "S2B3" : "S2A3", 4)) return false;
    memcpy(generation, context.hello[0] + 4, 16);
    return mbedtls_md_hmac(mbedtls_md_info_from_type(MBEDTLS_MD_SHA256),
                           (const uint8_t *)LINK_KEY, sizeof(LINK_KEY) - 1,
                           (const uint8_t *)&context, sizeof(context), key) == 0;
}

static bool retryable(void)
{
    return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR;
}

// An endpoint may still complete an old DMA after FIFO clear. The host
// waits for an echo of its fresh token before it can send S3_READY on EP0.
typedef struct {
    uint8_t window[36], reply[36], peer;
    unsigned used, written;
    bool announced;
} gate_t;

static void synchronize(gate_t *g, const snapshot_t *s)
{
    if (s->phase != S3_CLAIMED) return;
    if (g->used < 36) {
        uint8_t buf[64];
        size_t n = tud_printer_read(buf, sizeof(buf));
        for (size_t i = 0; i < n; ++i) {
            g->window[g->used++] = buf[i];
            if (g->used == 36) {
                if (!memcmp(g->window, "S3TX", 4) && !memcmp(g->window+4, s->token, 32)) {
                    memcpy(g->reply, "S3RX", 4);
                    memcpy(g->reply+4, s->token, 32);
                    break;
                }
                memmove(g->window, g->window + 1, 35);
                g->used = 35;
            }
        }
    }
    if (g->used == 36) {
        unsigned n = 36 - g->written;
        unsigned avail = tud_printer_write_available();
        if (n > avail) n = avail;
        if (n) g->written += tud_printer_write(g->reply + g->written, n);
        if (g->written == 36) session_advance(S3_CLAIMED, S3_SYNCED);
        tud_printer_write_flush();
    }
}

// One TCP connection per generation. Each end sends exactly one role byte
// after local synchronization. Never read beyond it until both sides agree.
static bool gate_step(int fd, gate_t *g, snapshot_t s)
{
    synchronize(g, &s);
    if (!g->announced && s.phase == S3_READY) {
        int n = send(fd, &s.role, 1, 0);
        if (n == 0 || (n < 0 && !retryable())) return false;
        g->announced = n == 1;
    }
    if (!g->peer || !g->announced) {
        uint8_t b;
        int n = recv(fd, &b, 1, g->peer ? MSG_PEEK : 0);
        if (n == 0 || (n < 0 && !retryable())) return false;
        if (n == 1) {
            if (g->peer || b < 1 || b > 4) return false;
            g->peer = b;
        }
    }
    if (g->peer && g->announced) {
        if (((g->peer - 1) ^ (s.role - 1)) != 1) {
            session_end(END_ROLE);
            return false;
        }
        return session_advance(S3_READY, S3_ACTIVE);
    }
    return true;
}

// A full IN FIFO suspends TCP reads, not link supervision. MSG_PEEK sees
// an orderly shutdown without consuming payload. If unread TCP bytes mask
// FIN, bound the time a stalled host can hold this generation.
typedef struct {
    bool waiting;
    TickType_t since, checked;
} rx_watch_t;

static bool rx_healthy(rx_watch_t *watch, int fd, bool stalled)
{
    if (!stalled) {
        watch->waiting = false;
        return true;
    }
    TickType_t now = xTaskGetTickCount();
    if (!watch->waiting) {
        watch->waiting = true;
        watch->since = watch->checked = now;
    }
    if ((TickType_t)(now - watch->since) >= pdMS_TO_TICKS(15000)) {
        session_end(END_USB_STALL);
        return false;
    }
    if ((TickType_t)(now - watch->checked) < pdMS_TO_TICKS(100)) return true;
    watch->checked = now;
    int error = 0;
    socklen_t size = sizeof(error);
    if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) < 0) return retryable();
    if (error) return false;
    uint8_t byte;
    int n = recv(fd, &byte, 1, MSG_PEEK);
    return n > 0 || (n < 0 && retryable());
}

void transfer(int fd)
{
    int one = 1, idle = 4, probes = 3;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof(one));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, &one, sizeof(one));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &probes, sizeof(probes));
    uint8_t generation[16], key[32];
    if (!establish(fd, generation, key)) return;
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0 || !tud_mounted() || tud_suspended()) {
        mbedtls_platform_zeroize(key, sizeof(key));
        return;
    }

    // One owner per FIFO. Keep unsent tails instead of dropping short writes.
    // DWC2 has no single-EP DMA abort, so hosts synchronize on generation markers after reset.
    static uint8_t tx[BRIDGE_CHUNK], rx[BRIDGE_CHUNK];
    size_t sent = 0, got = 0, tx_size = 0, rx_size = 0;
    gate_t gate = {0};
    rx_watch_t watch = {0};
    bool measuring = false;
    TickType_t slice = 0;
    uint32_t bytes = 0;
    bool usb_full = false, tcp_wait = false;
    report_link(generation, key);
    mbedtls_platform_zeroize(key, sizeof(key));
    ESP_LOGI(TAG, "connected");
    while (tud_mounted() && !tud_suspended()) {
        snapshot_t current = session_snapshot();
        if (current.phase == S3_CLOSING) break;
        // CLOSE follows an application acknowledgement. Drain any remaining
        // accepted OUT bytes, including an unsent short TCP write. The session
        // clock bounds a stalled drain, while RESET/ABORT stop it immediately.
        bool draining = current.phase == S3_DRAINING;
        if (!draining && current.phase != S3_ACTIVE) {
            if (!gate_step(fd, &gate, current)) break;
            if (!gate.announced || !gate.peer) vTaskDelay(1);
            continue;
        }
        // CLOSE can precede the first active iteration. Preserve the last
        // measurement if there is no payload to drain.
        if (!measuring && draining && !tud_printer_read_available()) {
            session_end(END_CLOSE);
            break;
        }
        if (!measuring) {
            perf_start();
            measuring = true;
            slice = xTaskGetTickCount();
        }
        bool progressed = false;
        if (sent == tx_size && tud_printer_read_available()) {
            tx_size = tud_printer_read(tx, sizeof(tx));
            sent = 0;
            if (tx_size) progressed = true;
        }
        if (draining && sent == tx_size) {
            session_end(END_CLOSE);
            break;
        }
        if (sent < tx_size) {
            int n = send(fd, tx + sent, tx_size - sent, 0);
            if (n == 0 || (n < 0 && !retryable())) break;
            if (n > 0) {
                bytes += n;
                sent += n;
                if (tcp_wait) perf_wait(false);
                diag_add(TCP_TX, n);
                progressed = true;
                tcp_wait = false;
            } else if (!tcp_wait && errno != EINTR) {
                diag_add(TCP_WAIT, 1);
                tcp_wait = true;
                perf_wait(true);
            }
        }
        if (!draining && got == rx_size) {
            int n = recv(fd, rx, sizeof(rx), 0);
            if (n == 0 || (n < 0 && !retryable())) break;
            if (n > 0) {
                rx_size = n;
                diag_add(TCP_RX, n);
                got = 0;
                progressed = true;
            }
        }
        bool stalled = false;
        if (!draining && got < rx_size) {
            stalled = true;
            // TinyUSB's printer TX FIFO overwrites unread bytes on overflow.
            size_t space = tud_printer_write_available();
            // Count each continuous full period once, independent of loop speed.
            if (!space && !usb_full) diag_add(USB_FULL, 1);
            usb_full = !space;
            size_t count = rx_size - got;
            if (count > space) count = space;
            if (count) {
                size_t written = tud_printer_write(rx + got, count);
                got += written;
                diag_peak(CFG_TUD_PRINTER_TX_BUFSIZE - space + written);
                bytes += written;
                if (written) {
                    progressed = true;
                    stalled = false;
                }
            }
            tud_printer_write_flush();
        }
        if (!rx_healthy(&watch, fd, stalled)) break;
        perf_sample(false);
        TickType_t now = xTaskGetTickCount();
        if (bytes >= 32768 || (TickType_t)(now - slice) >= pdMS_TO_TICKS(4)) {
            // Bound CPU residency even on repeated immediate readiness.
            vTaskDelay(1);
            slice = xTaskGetTickCount();
            bytes = 0;
        } else if (!progressed) {
            if (schedule_wait(fd, !draining && got == rx_size, sent < tx_size,
                              sent == tx_size, !draining && got < rx_size)) {
                slice = xTaskGetTickCount();
                bytes = 0;
            }
        }
    }
    if (measuring) perf_sample(true);
    session_end(tud_mounted() && !tud_suspended() ? END_TCP : END_USB);
    report_link(NULL, NULL);
}
