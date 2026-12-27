"""Single-host hardware acceptance test for one paired AP and Station."""
import argparse
from concurrent.futures import FIRST_EXCEPTION, ThreadPoolExecutor, wait
from contextlib import ExitStack, closing
import os
import threading
import time

import bridge


def online(pair, previous=None):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        states = [dev.request(0xc1, 0x30, length=26) for dev in pair]
        for s in states:
            if len(s) != 26 or s[0] != 3 or s[1] > 1 or s[2] > 1 or s[3]:
                raise OSError("Unexpected status or device in use")
        if states[0][1] == states[1][1]:
            raise OSError("Expected one AP and one Station")
        gen = states[0][10:]
        if all(s[2] and s[10:] == gen for s in states) and gen != previous:
            return gen
        time.sleep(0.1)
    raise TimeoutError("No new shared generation within 12 seconds")


def exercise(pool, pair, size, batch, pause):
    payload = [os.urandom(size), os.urandom(size)]
    counts = [0] * 4
    cancelled = threading.Event()
    start = time.perf_counter()

    def run(i, offset, stop):
        reading = i >= 2
        if reading and offset == 0 and cancelled.wait(pause):
            return
        dev = pair[i % 2]
        data = payload[(i % 2) ^ reading]
        chunk = batch or 4096
        for pos in range(offset, stop, chunk):
            if cancelled.is_set():
                return
            block = data[pos:min(pos + chunk, stop)]
            if reading:
                if dev.read(len(block)) != block:
                    raise ValueError(f"Data mismatch at offset {pos}, reader {i - 2}")
            else:
                dev.write(block)
            counts[i] += len(block)

    try:
        report = start + 5
        for offset in range(0, size, batch or size):
            end = min(size, offset + (batch or size))
            pending = [pool.submit(run, i, offset, end) for i in range(4)]
            while pending:
                done, pending = wait(pending, timeout=1, return_when=FIRST_EXCEPTION)
                for job in done:
                    job.result()
                now = time.perf_counter()
                if now >= report:
                    print(f"{now-start:.1f}s TX0 TX1 RX0 RX1", *counts, flush=True)
                    report = now + 5
    finally:
        # Stop new blocks before the executor waits for pending USB requests.
        cancelled.set()
    if counts != [size] * 4:
        raise OSError(f"Short transfer: {counts}")
    return time.perf_counter() - start


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bytes", type=int, default=1048576, help="bytes per direction")
    parser.add_argument("--batch", type=int, choices=[4096, 8192, 16384],
                        help="wait for both reads after each batch (default: continuous)")
    parser.add_argument("--pause-ms", type=int, default=0, help="delay both readers")
    args = parser.parse_args()
    if not 1 <= args.bytes <= 100 * 1024**2 or not 0 <= args.pause_ms < 5000:
        parser.error("Use 1..104857600 bytes and 0..4999 ms")
    paths = bridge.paths()
    if len(paths) != 2:
        parser.error("Connect exactly two boards and close the GUI")
    with ExitStack() as stack:
        pair = [stack.enter_context(closing(bridge.Device(p))) for p in paths]
        for i, dev in enumerate(pair):
            print(i, bridge.diagnostics(dev), flush=True)
        gen = online(pair)
        a, b = pair
        try:
            with ThreadPoolExecutor(4) as pool:
                peer = pool.submit(b.claim, gen, False)
                a.claim(gen, True)
                peer.result()
                elapsed = exercise(pool, pair, args.bytes, args.batch, args.pause_ms / 1000)
                reply = pool.submit(b.reply, b"end")
                if bridge.receive(a) != b"end":
                    raise ValueError("Unexpected end marker")
                a.confirm_response()
                a.release()
                reply.result()
        except BaseException:
            for dev in pair:
                dev.release(abort=True)
            raise
        finally:
            for i, dev in enumerate(pair):
                print(i, bridge.diagnostics(dev), bridge.performance(dev), flush=True)
        online(pair, gen)
        print(f"Verified {args.bytes} bytes each way in {elapsed:.3f}s, "
              f"aggregate {2*args.bytes/elapsed/1e6:.4f} MB/s, reconnected")


if __name__ == "__main__":
    main()
