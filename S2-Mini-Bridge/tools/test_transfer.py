"""Compile the actual firmware establish() and transfer() loops against deterministic stubs."""
import subprocess
import tempfile
from pathlib import Path

source = (Path(__file__).resolve().parents[1] / "src/bridge.c").read_text(encoding="utf8")
loop = source[source.index("static bool establish"):len(source)]
network = (Path(__file__).resolve().parents[1] / "src/network.c").read_text(encoding="utf8")
loop += network[network.index("void peer_close"):network.index("int peer_socket")]
stubs = (Path(__file__).resolve().parents[1]/"src/bridge.h").read_text().replace("#pragma once","") + r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>
#include <stdio.h>
struct timeval { long tv_sec, tv_usec; };
#define SOL_SOCKET 1
#define SO_SNDTIMEO 2
#define SO_RCVTIMEO 3
#define SO_KEEPALIVE 4
#define SO_LINGER 5
struct linger { int l_onoff, l_linger; };
static int linger_seconds = -1, closed, blocking_error;
static void close(int fd) { assert(fd == 1 && linger_seconds >= 0); ++closed; }
#define IPPROTO_TCP 6
#define TCP_NODELAY 1
#define TCP_KEEPIDLE 2
#define TCP_KEEPINTVL 3
#define TCP_KEEPCNT 4
#define F_SETFL 4
#define O_NONBLOCK 1
#define LINK_KEY "0123456789abcdef0123456789abcdef"
#define MBEDTLS_MD_SHA256 1
static int setsockopt(int fd, int level, int opt, const void *val, size_t len) {
    if (level == SOL_SOCKET && opt == SO_LINGER) {
        const struct linger *policy = val;
        assert(fd == 1 && len == sizeof(*policy) && policy->l_onoff == 1);
        linger_seconds = policy->l_linger;
    }
    return 0;
}
static int fcntl(int fd, int cmd, int flags) {
    assert(fd == 1 && cmd == F_SETFL);
    return flags == 0 && blocking_error ? -1 : 0;
}
#define ESP_LOGI(...) ((void)0)
#define ESP_LOGW(...) ((void)0)
#define tud_printer_write_flush() ((void)0)
void watchdog_progress(void) {}
#define taskYIELD() ((void)0)
#define mbedtls_platform_zeroize(p,n) memset(p,0,n)
#define N (1024*1024+17)
static uint8_t a[N],b[N],out_a[N],out_b[N];
static size_t at,bt,ra,rb,ticks;
static bool linked, est_bad_magic, force_reset, draining;
static unsigned wait_ends;
#if !BRIDGE_AP
void station_end_wait(void) { assert(linked); ++wait_ends; }
#endif
static size_t limit=N;
static bool bulk;
// Use distinct bytes on successive laps of the ring. Compare the long
// stream in place without a 400 MiB host allocation.
#define PERIOD (512*1024)
_Static_assert(BRIDGE_BUFFER == 256*1024, "unexpected bridge capacity");
_Static_assert(PERIOD + BRIDGE_CHUNK <= N, "pattern must include wrap overlap");
static void verify_bulk(const void *p, size_t n, const uint8_t *pattern, size_t *pos) {
    assert(n && n<=BRIDGE_CHUNK && *pos+n<=limit);
    assert(!memcmp(p,pattern+*pos%PERIOD,n));
    *pos+=n;
}
static unsigned reason;
static uint8_t est_peer[20], est_sent[20];
static size_t est_send_off, est_recv_off;
static void esp_fill_random(void *p, size_t n) {
    uint8_t *q = (uint8_t *)p;
    for (size_t i = 0; i < n; i++) q[i] = (uint8_t)(0x30 + i + (BRIDGE_AP ? 0 : 16));
}
static const uint8_t md_sha256_tag = 1;
static const void *mbedtls_md_info_from_type(int t) { assert(t == MBEDTLS_MD_SHA256); return &md_sha256_tag; }
static int mbedtls_md_hmac(const void *info, const uint8_t *k, size_t kl, const uint8_t *in, size_t il, uint8_t *out) {
    (void)info;
    assert(kl == 32 && il == 56);
    for (size_t i = 0; i < 32; i++) out[i] = (uint8_t)(k[i] ^ in[i % il] ^ in[il - 1 - i]);
    return 0;
}
void report_link(const uint8_t *g, const uint8_t *k) { (void)k; linked = (g != NULL); }
static bool tud_mounted(void) { return draining ? (ticks < 150) : force_reset ? (ticks < 20) : (ra < limit || rb < limit); }
static bool tud_suspended(void) { return false; }
static size_t pressure[2];
#define MSG_PEEK 2
#define SO_ERROR 8
#define pdMS_TO_TICKS(ms) (ms)
typedef uint32_t TickType_t;
typedef unsigned socklen_t;
static unsigned failure, probes_seen, fault_calls;
static bool idle_link;
bool public_holding(void){ return idle_link && ticks >= 8; }
static TickType_t xTaskGetTickCount(void) {return (TickType_t)(ticks - 50);}
static int getsockopt(int fd,int level,int option,int *value,socklen_t *size){
    assert(fd==1 && level==SOL_SOCKET && option==SO_ERROR && *size==sizeof(int));
    ++probes_seen;
    *value = failure==1 ? ECONNRESET : 0;
    return 0;
}
void diag_peak(uint32_t n) {assert(n<=8192);}
void diag_add(unsigned i,uint32_t n){if(i==USB_FULL||i==TCP_WAIT)pressure[i==USB_FULL]+=n;}
snapshot_t session_snapshot(void){return (snapshot_t){.phase=idle_link ? S3_ONLINE : draining && ticks ? S3_DRAINING : force_reset&&ticks>=5?S3_CLOSING:S3_ACTIVE};}
uint8_t session_end(uint8_t r){if(!reason) reason=r;return reason;}
bool session_advance(uint8_t a,uint8_t b){(void)a;(void)b;assert(0);return false;}
static unsigned voluntary;
static void vTaskDelay(int n) { (void)n; assert(linked); ++voluntary; assert(++ticks < 200000); }
#define CFG_TUD_PRINTER_TX_BUFSIZE 8192
static size_t waits;
static bool measuring, immediate, sparse, drain_only;
static size_t fin_at;
void perf_start(void) { assert(!measuring && !drain_only); measuring=true; }
void perf_sample(bool final) {assert(measuring);if(final) measuring=false;}
void perf_wait(bool waiting) {(void)waiting;assert(measuring);}
void fault_finish(uint8_t r, uint32_t tx, uint32_t rx) {
    ++fault_calls;
    assert(!linked && r==reason && tx<=BRIDGE_BUFFER && rx<=BRIDGE_BUFFER);
}
bool schedule_wait(bool usb, bool space) {
    if(bulk && ticks<16) {
        assert(!usb && space);
        assert(at==BRIDGE_BUFFER && bt==BRIDGE_BUFFER && !ra && !rb);
    }
    ++waits;
    if (sparse) { ticks+=4; return true; }
    assert(++ticks < 200000);
    return !immediate;
}
static size_t min_sz(size_t x, size_t y) { return x < y ? x : y; }
static int tud_printer_read_available(void) { return at < limit; }
static int tud_printer_read(void *p, size_t n) {
    if(bulk) {
        n=min_sz(n,limit-at);
        memcpy(p,a+at%PERIOD,n);
        at+=n;
        return (int)n;
    }
    n = min_sz(n, N - at); memcpy(p, a + at, n); at += n; return (int)n;
}
static int send(int fd, const void *p, size_t n, int flags) {
    (void)fd; (void)flags;
    if (est_send_off < 20) {
        size_t take = min_sz(n, 7);
        if (take > 20 - est_send_off) take = 20 - est_send_off;
        memcpy(est_sent + est_send_off, p, take);
        est_send_off += take;
        return (int)take;
    }
    if(bulk) {
        if(ticks<16) {errno=EAGAIN; return -1;}
        n=min_sz(n,3671);
        verify_bulk(p,n,a,&rb);
        return (int)n;
    }
    if (failure==6) { errno=ECONNRESET; return -1; }
    if (failure==5 || ticks % 7 == 0) { errno = EAGAIN; return -1; }
    n = min_sz(n, 113); assert(rb + n <= N); memcpy(out_b + rb, p, n); rb += n; return (int)n;
}
static int recv(int fd, void *p, size_t n, int flags) {
    (void)fd; (void)flags;
    if (est_recv_off < 20) {
        size_t take = min_sz(n, 9);
        if (take > 20 - est_recv_off) take = 20 - est_recv_off;
        memcpy(p, est_peer + est_recv_off, take);
        est_recv_off += take;
        return (int)take;
    }
    if(bulk) {
        if(bt==limit) {errno=EAGAIN;return -1;}
        n=min_sz(n,limit-bt);
        memcpy(p,b+bt%PERIOD,n);
        bt+=n;
        return (int)n;
    }
    if (failure==7) { errno=ECONNRESET; return -1; }
    if (idle_link) { errno=EAGAIN; return -1; }
    if (fin_at) {
        if (bt==fin_at) return 0;
        n=min_sz(n,fin_at-bt);
    }
    if (sparse) {
        if (bt==6400 && ra==bt) return 0;
        if (bt/64==ticks/4) { errno=EAGAIN; return -1; }
        assert(n>=64); memcpy(p,b+bt,64); bt+=64; return 64;
    }
    if (flags==MSG_PEEK) {
        if (failure==2) return 0;
        if (failure==3) {errno=ECONNRESET; return -1;}
        if (bt==N) {errno=EAGAIN; return -1;}
        *(uint8_t*)p=b[bt];return 1;
    }
    if (ticks % 3 == 0 || bt == N) { errno = EWOULDBLOCK; return -1; }
    n = min_sz(n, N - bt); memcpy(p, b + bt, n); bt += n; return (int)n;
}
static size_t tud_printer_write_available(void) {
    if (bulk) return ticks<16 ? 0 : 6103;
    if (sparse) return 8192;
    if (failure && failure!=5) return 0;
    return (ticks < 200 || ticks % 5 == 0) ? 0 : (ticks % 99) + 1;
}
static int tud_printer_write(const void *p, size_t n) {
    assert(n > 0 && n <= tud_printer_write_available());
    if (bulk) {verify_bulk(p,n,b,&ra);return (int)n;}
    n = min_sz(n, 47); assert(ra + n <= N); memcpy(out_a + ra, p, n); ra += n; return (int)n;
}
"""
test = r"""
static void reset_est(void) {
    est_send_off = 0;
    est_recv_off = 0;
    memcpy(est_peer, BRIDGE_AP ? "S2B3" : "S2A3", 4);
    for (size_t i = 0; i < 16; i++) est_peer[4 + i] = (uint8_t)(0x30 + i + (BRIDGE_AP ? 16 : 0));
}
static bridge_buffers_t buffers;
int main(void) {
    peer_close(1, true);
    assert(linger_seconds == 2 && closed == 1);
    peer_close(1, false);
    assert(linger_seconds == 0 && closed == 2);
    blocking_error=1; linger_seconds=-1;
    peer_close(1, true);
    assert(linger_seconds == 0 && closed == 3);
    blocking_error=0;
    uint8_t gen[16] = {0}, key[32] = {0};
    reset_est();
    assert(establish(1, gen, key));
    assert(est_send_off == 20 && est_recv_off == 20);
    assert(!memcmp(est_sent, BRIDGE_AP ? "S2A3" : "S2B3", 4));
    for (size_t i = 0; i < 16; i++) assert(gen[i] == (uint8_t)(0x30 + i));
    // Bad peer magic must fail establish().
    reset_est();
    est_peer[0] = 'X';
    est_bad_magic = true;
    assert(!establish(1, gen, key));
    reset_est();
    est_peer[0] = 'X';
    assert(!transfer(1, &buffers) && !linked && !wait_ends);
    est_bad_magic = false;

    // Full bidirectional transfer (including establish() inside transfer()) with backpressure.
    reset_est();
    for (size_t i = 0; i < N; i++) { a[i] = (uint8_t)((i * 13) ^ (i >> 9) ^ (i >> 11)); b[i] = (uint8_t)((i * 29) ^ (i >> 5) ^ (i >> 11)); }
    transfer(1, &buffers);
    assert(!linked && ra == N && rb == N);
    assert(wait_ends == (BRIDGE_AP ? 0 : 1));
    assert(waits > 0 && pressure[0] && pressure[1]);
    assert(!memcmp(out_a, b, N) && !memcmp(out_b, a, N));

    // Hold both sinks closed, then recover through repeated wrap and
    // non-aligned short writes. The last fragment ends inside a USB packet.
    bulk=true;
    limit=100*1024*1024+17;
    at=rb=bt=ra=ticks=reason=0;
    reset_est();
    transfer(1, &buffers);
    assert(!linked && ra==limit && rb==limit);
    bulk=false;
    limit=N;
    puts("Simultaneous full queues and recovery OK: 100 MiB + 17 bytes per direction");
    // A short burst ends with FIN while USB is stalled for 200 ms. Exercise
    // ordinary recv, a completely full ring (MSG_PEEK) and a wrapped tail.
    for(fin_at=BRIDGE_BUFFER-1;fin_at<=BRIDGE_BUFFER+1;fin_at++) {
        at=rb=N; bt=ra=ticks=reason=probes_seen=0;
        memset(out_a,0,fin_at);
        reset_est();
        assert(!transfer(1, &buffers));
        assert(!linked && reason==END_TCP && ra==fin_at && bt==ra && !memcmp(out_a,b,ra));
        if (fin_at==BRIDGE_BUFFER) assert(probes_seen>0);
    }
    fin_at=0;
    // 100 sparse arrivals with idle time between work periods.
    at=rb=N; bt=ra=ticks=voluntary=0; sparse=true;
    reset_est();
    transfer(1, &buffers);
    assert(!linked && ticks==400 && !voluntary && ra==6400 && !memcmp(out_a,b,ra));
    sparse=false;
    // Rechecking USB can cross a tick without ever blocking. A stream of
    // immediate returns must still force periodic voluntary delays.
    at=rb=N; bt=ra=ticks=voluntary=0; immediate=true; failure=2;
    reset_est();
    transfer(1, &buffers);
    assert(!linked && ticks>=100 && voluntary>=20);
    immediate=false; failure=0;
    // Reset signal must terminate transfer() promptly and clear link state.
    at = bt = ra = rb = ticks = 0;
    pressure[1] = 0;
    force_reset = true;
    reset_est();
    transfer(1, &buffers);
    assert(!linked && ticks == 5 && pressure[1] == 1);
    // First send sees EAGAIN, then CLOSE while 24 bytes are pending.
    // Also cover one full block plus unread OUT data in the FIFO.
    force_reset=false; draining=true;
    drain_only=true;
    // No ACTIVE iteration. Exercise empty CLOSE and a blocked drain with
    // a short write tail and more bytes waiting in the USB FIFO.
    const unsigned tails[]={0, 24, 6000, BRIDGE_BUFFER+17};
    for(size_t i=0;i<sizeof(tails)/sizeof(tails[0]);i++) {
        unsigned n=tails[i];
        at=rb=N-n; bt=ra=N; reason=0; ticks=7;
        memset(out_b+rb,0,n);
        reset_est(); assert(transfer(1, &buffers));
        assert(!linked && !measuring && reason==END_CLOSE && rb==N);
        if(n) assert(ticks>7 && !memcmp(out_b+N-n,a+N-n,n));
    }
    drain_only=false;
    for(size_t i=1;i<sizeof(tails)/sizeof(tails[0]);i++) {
        unsigned n=tails[i];
        reset_est();
        reason=ticks=0;
        at=rb=N-n;bt=N;
        memset(out_b+rb,0,n);
        assert(transfer(1, &buffers));
        assert(!linked && reason==END_CLOSE && rb==N && !memcmp(out_b+N-n,a+N-n,n));
    }
    draining=false;
    for(failure=1;failure<=4;failure++) {
        reset_est();
        at=rb=N;
        reason=probes_seen=ticks=bt=ra=0;
        assert(!transfer(1, &buffers));
        assert(!linked && bt==BRIDGE_BUFFER && !ra && probes_seen>0);
        if(failure==4 || failure==2) assert(reason==END_USB_STALL && ticks>=15000 && ticks<15100);
        else assert(reason==END_TCP_ERROR && ticks<110);
    }
    for(failure=6;failure<=7;failure++) {
        at=rb=bt=ra=ticks=reason=fault_calls=0;
        reset_est();
        assert(!transfer(1, &buffers) && reason==END_TCP_ERROR && !linked);
        assert(fault_calls==1);
    }
    // Same socket reset before the transfer starts: DIAG only, no NVS write.
    idle_link=true;
    failure=7;
    at=rb=bt=ra=ticks=reason=fault_calls=0;
    reset_est();
    assert(!transfer(1, &buffers) && reason==END_TCP_ERROR && !linked);
    assert(!fault_calls);
    // A healthy idle connection must hand control to a public request.
    failure=0;
    at=rb=bt=ra=ticks=reason=fault_calls=0;
    reset_est();
    assert(!transfer(1, &buffers) && !linked && ticks==8);
    assert(reason==END_TCP && !at && !bt && !ra && !rb);
    idle_link=false;
    // The peer can keep sending while our send window never reopens.
    // RX progress must not prolong TX. Exercise timer wrap and recovery.
    failure=5;
    at=rb=bt=ra=ticks=reason=0;
    reset_est();
    assert(!transfer(1, &buffers) && reason==END_TCP_STALL && ticks>=15000 && ticks<15100);
    assert(ra>0 && rb==0 && at==BRIDGE_BUFFER && !linked);
    failure=0;
    at=rb=bt=ra=ticks=reason=0;
    reset_est();
    transfer(1, &buffers);
    assert(ra==N && rb==N && !memcmp(out_a,b,N) && !memcmp(out_b,a,N));
    gate_t gate={0};
    reason=bt=0;
    ticks=1;
    b[0]=5;
    assert(!gate_step(1, &gate, (snapshot_t){.phase=S3_ONLINE}) && reason==END_ROLE);
    gate.peer=1;
    reason=bt=0;
    b[0]=1;
    assert(!gate_step(1, &gate, (snapshot_t){.phase=S3_ONLINE}) && reason==END_ROLE);
    puts("Backpressure reset/FIN/error/timeout, tick wrap and recovery OK");
    puts("Bidirectional simulated transfer OK: 1048593 bytes per direction");
    return 0;
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "test.exe"
    for ap in (0, 1):
        subprocess.run(["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-DBRIDGE_AP=%d" % ap, "-x", "c", "-", "-o", str(exe)],
                       input=stubs + loop + test, text=True, check=True)
        subprocess.run([str(exe)], check=True, timeout=10)
