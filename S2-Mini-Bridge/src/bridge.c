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
#include TAUTOG_PAIR_HEADER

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

// A reset or a fatal socket error must not be reported as an orderly EOF.
static bool tcp_alive(int n)
{
    if (n > 0 || (n < 0 && retryable())) return true;
    session_end(n == 0 ? END_TCP : END_TCP_ERROR);
    return false;
}

// An endpoint may still complete an old transfer after FIFO clear. The host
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
        if (!tcp_alive(n)) return false;
        g->announced = n == 1;
    }
    if (!g->peer || !g->announced) {
        uint8_t b;
        int n = recv(fd, &b, 1, g->peer ? MSG_PEEK : 0);
        if (!tcp_alive(n)) return false;
        if (n == 1) {
            if (g->peer || b < 1 || b > 4) {
                session_end(END_ROLE);
                return false;
            }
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

// When the receive queue fills, keep supervising the link. MSG_PEEK sees
// an orderly shutdown without consuming payload. If unread TCP bytes mask
// FIN, bound the time a stalled host can hold this generation.
typedef struct {
    bool waiting;
    TickType_t since, checked;
} progress_t;

// Only a successful downstream write resets that direction's stall clock.
// Reading ahead into a queue does not count as downstream progress.
static bool healthy(progress_t *watch, int fd, bool stalled, uint8_t reason, bool *peer_eof)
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
        session_end(reason);
        return false;
    }
    // The regular receive path already observes socket errors and FIN.
    if (!peer_eof || *peer_eof ||
        (TickType_t)(now - watch->checked) < pdMS_TO_TICKS(100)) return true;
    watch->checked = now;
    int error = 0;
    socklen_t size = sizeof(error);
    if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) < 0) return tcp_alive(-1);
    if (error) {
        session_end(END_TCP_ERROR);
        return false;
    }
    uint8_t byte;
    int n = recv(fd, &byte, 1, MSG_PEEK);
    if (n == 0) {
        *peer_eof = true;
        return true;
    }
    return tcp_alive(n);
}

// Only the bridge task touches the queues. Expose contiguous spans directly
// to TinyUSB's FIFO API and lwIP. The USB endpoint staging buffers stay internal.
typedef struct {
    uint8_t *data;
    size_t head, used;
} queue_t;

static size_t span(size_t offset, size_t available)
{
    size_t n = BRIDGE_BUFFER - offset;
    if (n > available) n = available;
    return n > BRIDGE_CHUNK ? BRIDGE_CHUNK : n;
}

static size_t tail(const queue_t *q)
{
    return (q->head + q->used) % BRIDGE_BUFFER;
}

static void consume(queue_t *q, size_t n)
{
    q->used -= n;
    q->head = q->used ? (q->head + n) % BRIDGE_BUFFER : 0;
}

bool transfer(int fd, bridge_buffers_t *buffers)
{
    int one = 1, idle = 4, probes = 3;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof(one));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, &one, sizeof(one));
    setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &probes, sizeof(probes));
    uint8_t generation[16], key[32];
    if (!establish(fd, generation, key)) return false;
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0 || !tud_mounted() || tud_suspended()) {
        mbedtls_platform_zeroize(key, sizeof(key));
        return false;
    }

    // Storage survives reconnects, but no queue indices cross a generation.
    queue_t tx = {.data = buffers->tx}, rx = {.data = buffers->rx};
    bool peer_eof = false;
    gate_t gate = {0};
    progress_t to_usb = {0}, to_tcp = {0};
    bool started = false, measuring = false;
    TickType_t slice = 0;
    uint32_t bytes = 0;
    bool usb_full = false;
    report_link(generation, key);
#if !BRIDGE_AP
    station_end_wait();
#endif
    mbedtls_platform_zeroize(key, sizeof(key));
    ESP_LOGI(TAG, "connected");
    while (tud_mounted() && !tud_suspended()) {
        watchdog_progress();
        snapshot_t current = session_snapshot();
        if (current.phase == S3_CLOSING) break;
        // The USB task excludes CLAIM as soon as it accepts a public request.
        // Return the idle socket to the bridge task so it can run that request.
        if (current.phase == S3_ONLINE && public_holding()) break;
        // CLOSE follows an application acknowledgement. Drain any remaining
        // accepted OUT bytes, including an unsent short TCP write. The session
        // clock bounds a stalled drain, while RESET/ABORT stop it immediately.
        bool draining = current.phase == S3_DRAINING;
        if (!draining && current.phase != S3_ACTIVE) {
            if (!gate_step(fd, &gate, current)) break;
            if (!gate.announced || !gate.peer) vTaskDelay(1);
            continue;
        }
        // If CLOSE wins the race with the first ACTIVE iteration, still
        // forward accepted OUT data but retain the last active PERF sample.
        if (!started) {
            started = true;
            slice = xTaskGetTickCount();
            measuring = !draining;
            if (measuring) perf_start();
        }
        bool progressed = false;
        if (!peer_eof && tx.used < BRIDGE_BUFFER && tud_printer_read_available()) {
            size_t at = tail(&tx);
            size_t n = tud_printer_read(tx.data + at, span(at, BRIDGE_BUFFER - tx.used));
            tx.used += n;
            if (n) progressed = true;
        }
        if (draining && !tx.used) {
            session_end(END_CLOSE);
            break;
        }
        bool blocked = false;
        if (!peer_eof && tx.used) {
            int n = send(fd, tx.data + tx.head, span(tx.head, tx.used), 0);
            if (!tcp_alive(n)) break;
            if (n > 0) {
                bytes += n;
                consume(&tx, n);
                diag_add(TCP_TX, n);
                progressed = true;
            } else {
                blocked = true;
            }
        }
        if (blocked != to_tcp.waiting) {
            if (blocked) diag_add(TCP_WAIT, 1);
            if (measuring) perf_wait(blocked);
        }
        if (!healthy(&to_tcp, fd, blocked, END_TCP_STALL, NULL)) break;
        if (!draining && !peer_eof && rx.used < BRIDGE_BUFFER) {
            size_t at = tail(&rx);
            int n = recv(fd, rx.data + at, span(at, BRIDGE_BUFFER - rx.used), 0);
            if (n == 0) {
                // Read-ahead can observe FIN while a short USB write is still pending.
                peer_eof = true;
            } else if (!tcp_alive(n)) {
                break;
            } else if (n > 0) {
                rx.used += n;
                diag_add(TCP_RX, n);
                progressed = true;
            }
        }
        bool stalled = false;
        if (!draining && rx.used) {
            stalled = true;
            // TinyUSB's printer TX FIFO overwrites unread bytes on overflow.
            size_t space = tud_printer_write_available();
            // Count each continuous full period once, independent of loop speed.
            if (!space && !usb_full) diag_add(USB_FULL, 1);
            usb_full = !space;
            size_t count = span(rx.head, rx.used);
            if (count > space) count = space;
            if (count) {
                size_t written = tud_printer_write(rx.data + rx.head, count);
                consume(&rx, written);
                diag_peak(CFG_TUD_PRINTER_TX_BUFSIZE - space + written);
                bytes += written;
                if (written) {
                    progressed = true;
                    stalled = false;
                }
            }
            tud_printer_write_flush();
        }
        if (peer_eof && (!rx.used || draining)) {
            session_end(END_TCP);
            break;
        }
        if (!healthy(&to_usb, fd, stalled, END_USB_STALL, &peer_eof)) break;
        if (measuring) perf_sample(false);
        TickType_t now = xTaskGetTickCount();
        if (bytes >= 32768 || (TickType_t)(now - slice) >= pdMS_TO_TICKS(4)) {
            // Bound CPU residency even on repeated immediate readiness.
            vTaskDelay(1);
            slice = xTaskGetTickCount();
            bytes = 0;
        } else if (!progressed) {
            if (schedule_wait(!peer_eof && tx.used < BRIDGE_BUFFER,
                              !draining && rx.used)) {
                slice = xTaskGetTickCount();
                bytes = 0;
            }
        }
    }
    if (measuring) perf_sample(true);
    uint8_t reason = session_end(tud_mounted() && !tud_suspended() ? END_TCP : END_USB);
    report_link(NULL, NULL);
    // Maintenance can reset either end of an idle TCP connection. Keep the
    // live reason in DIAG, but never overwrite the last transfer fault with it.
    if (reason == END_TCP_ERROR && !started) return false;
    // A 5 s host read timeout may abort before the 15 s firmware stall timer.
    // Capture only sustained blockage, not a user cancelling a healthy transfer.
    if (reason != END_ABORT ||
        (to_tcp.waiting && (TickType_t)(xTaskGetTickCount() - to_tcp.since) >= pdMS_TO_TICKS(4000)) ||
        (to_usb.waiting && (TickType_t)(xTaskGetTickCount() - to_usb.since) >= pdMS_TO_TICKS(4000)))
        fault_finish(reason, tx.used, rx.used);
    return reason == END_CLOSE;
}
