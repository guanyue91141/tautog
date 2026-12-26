"""Run TinyUSB's actual stream TX and printer IN completion logic with a mock endpoint."""
from pathlib import Path
import re
import subprocess
import tempfile

root = Path(__file__).resolve().parents[1]
tiny = root / "managed_components/espressif__tinyusb/src"
stream = (tiny / "tusb.c").read_text(encoding="utf8")
printer = (tiny / "class/printer/printer_device.c").read_text(encoding="utf8")
config = (root / "src/CMakeLists.txt").read_text(encoding="utf8")
batch = int(re.search(r"CFG_TUD_PRINTER_TX_EPSIZE=(\d+)", config).group(1))
assert batch == 2048
assert "CFG_TUD_PRINTER_TX_BUFSIZE=8192" in config
stream = stream[stream.index("bool tu_edpt_stream_write_zlp_if_needed"):
                stream.index("uint32_t tu_edpt_stream_write_available")]
start = printer.index("  // Data sent to host", printer.index("bool printerd_xfer_cb"))
completion = printer[start:printer.index("  return true;", start)]

stubs = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#define TU_VERIFY(expr, ...) do { if (!(expr)) return 0; } while (0)
#define TU_ASSERT(expr, ...) assert(expr)
typedef struct { uint8_t bytes[8192]; uint16_t count; } fifo;
typedef struct {
    fifo ff;
    uint8_t *ep_buf;
    uint16_t mps, xfer_len;
    uint8_t ep_addr;
} tu_edpt_stream_t;
typedef struct { tu_edpt_stream_t tx_stream; } printer_interface_t;
#define tu_fifo_empty(f) (!(f)->count)
#define tu_fifo_count(f) ((f)->count)
#define tu_fifo_depth(f) (sizeof((f)->bytes))
#define tud_printer_tx_complete_cb(i) ((void)(i))
static uint16_t tu_fifo_write_n(fifo *f, const void *src, uint16_t n) {
    assert(n + f->count <= sizeof(f->bytes));
    memcpy(f->bytes + f->count, src, n);
    f->count += n;
    return n;
}
static uint16_t tu_fifo_read_n(fifo *f, void *dst, uint16_t n) {
    if (n > f->count) n = f->count;
    memcpy(dst, f->bytes, n);
    f->count -= n;
    memmove(f->bytes, f->bytes + n, f->count);
    return n;
}
static bool busy;
static unsigned active, received, transfers, zlp;
static bool stream_claim(tu_edpt_stream_t *s) { (void)s; return !busy; }
static void stream_release(tu_edpt_stream_t *s) { (void)s; busy = false; }
static bool stream_xfer(tu_edpt_stream_t *s, uint16_t n) {
    assert(!busy && n <= s->xfer_len);
    busy = true;
    active = n;
    return true;
}
"""
test = r"""
static void finish(printer_interface_t *p) {
    uint8_t ep_addr = 0x81, itf = 0;
    unsigned xferred_bytes = active;
    assert(busy);
    busy = false;
    if (!active) ++zlp;
    else ++transfers;
    for (unsigned i = 0; i < active; ++i)
        assert(p->tx_stream.ep_buf[i] == (received++ % 251));
""" + completion + r"""
}
static unsigned run(unsigned size, unsigned batch) {
    uint8_t ep[BATCH], data[4096];
    printer_interface_t p = {.tx_stream = {.mps=64, .xfer_len=batch, .ep_buf=ep, .ep_addr=0x81}};
    tu_edpt_stream_t *s = &p.tx_stream;
    received = transfers = zlp = 0;
    for (unsigned sent = 0; sent < size;) {
        if (sizeof(s->ff.bytes) - s->ff.count >= sizeof(data)) {
            unsigned n = size - sent;
            if (n > sizeof(data)) n = sizeof(data);
            for (unsigned i = 0; i < n; ++i) data[i] = (sent+i) % 251;
            assert(tu_edpt_stream_write(s, data, n) == n);
            tu_edpt_stream_write_xfer(s);
            sent += n;
        }
        finish(&p);
    }
    while (busy) finish(&p);
    assert(received == size && s->ff.count == 0);
    assert(zlp == (size % 64 == 0));
    return transfers;
}
int main(void) {
    unsigned lengths[] = {1, 63, 64, 65, 1023, 1024, 1025, 2047, 2048, 2049, 4095, 4096, 4097, 8191, 8192, 8193, 1048593};
    for (unsigned i = 0; i < sizeof(lengths)/sizeof(*lengths); i++) run(lengths[i], BATCH);
    unsigned old = run(1048576, 64);
    assert(run(1048576, 1024) == 1024);
    unsigned current = run(1048576, BATCH);
    assert(old == 16384 && current == 512);
    printf("TinyUSB simulated 1 MiB continuous IN: %u -> 1024 -> %u data transfers, ZLP OK\n", old, current);
}
"""
with tempfile.TemporaryDirectory() as tmp:
    exe = Path(tmp) / "batch.exe"
    subprocess.run(["gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-DBATCH=%d" % batch,
                    "-x", "c", "-", "-o", str(exe)], input=stubs + stream + test, text=True, check=True)
    subprocess.run([str(exe)], check=True, timeout=10)

# The control callback and IN completion run serially in the TinyUSB task.
# Exercise both orders at every valid ring index with the real FIFO.
with tempfile.TemporaryDirectory() as tmp:
    a=Path(tmp)
    (a/'tusb_config.h').write_text('''#define CFG_TUSB_MCU OPT_MCU_NONE
#define CFG_TUSB_OS OPT_OS_NONE
#define CFG_TUD_ENABLED 1
#define CFG_TUD_ENDPOINT0_SIZE 64
#define TUP_DCD_ENDPOINT_MAX 8
''', encoding='ascii')
    (a/'check.c').write_text(r'''#include <assert.h>
#include <stdio.h>
#include "osal/osal.h"
#include "common/tusb_fifo.h"
int main(void) {
    tu_fifo_t f={0};
    static unsigned char buf[8192], dst[2048];
    unsigned char marker[36]={1,2,3};
    assert(tu_fifo_config(&f,buf,sizeof buf,true));
    unsigned max=0, cases=0;
    for(unsigned i=0;i<16384;++i) for(unsigned n=0;n<=8192;n+=256) {
        for(int before=0;before<=1;++before){
            f.rd_idx=i; f.wr_idx=(i+n)%16384;
            unsigned prefix=before ? tu_fifo_read_n(&f,dst,sizeof dst) : sizeof dst;
            tu_fifo_clear(&f);
            assert(!tu_fifo_read_n(&f,dst,sizeof dst) && tu_fifo_remaining(&f)==8192);
            assert(tu_fifo_write_n(&f,marker,36)==36);
            assert(tu_fifo_read_n(&f,dst,sizeof dst)==36 && !memcmp(dst,marker,36));
            if(max<prefix) max=prefix;
            ++cases;
        }
    }
    assert(max==2048 && cases==1081344);
    printf("Serialized TinyUSB FIFO boundaries %u, max DMA prefix %u\n",cases,max);
}''', encoding='ascii')
    cmd=['gcc','-std=c11','-O2',f'-I{a}',f'-I{tiny}',str(a/'check.c'),str(tiny/'common/tusb_fifo.c'),'-o',str(a/'check.exe')]
    subprocess.run(cmd,check=True)
    subprocess.run([a/'check.exe'],check=True)
