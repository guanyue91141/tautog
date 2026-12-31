"""Raw vendor bridge for Windows 10/11 and Debian 10.

Python 3.7 or newer, no third-party packages. The only USB interface is
class 07, subclass 00, protocol 00. Windows binds WinUSB. Debian 10 opens
the usbfs node and uses bulk transfers on endpoints 0x01 and 0x81.
"""
import argparse
import array
import ctypes as c
import errno
import hashlib
import os
import secrets
import struct
import sys
import threading
import time
import uuid

if os.name == "posix":
    import fcntl

GUID = uuid.UUID("612216be-ad68-4a84-9a12-7ba0846bc367")
P, U, B = c.c_void_p, c.c_uint32, c.c_uint8
HEADER = struct.Struct("<4sI32s")
LIMIT = 64 * 1024 * 1024


def api(lib, name, result, *args):
    f = getattr(lib, name)
    f.restype, f.argtypes = result, args
    return f


def require(ok):
    if not ok:
        raise c.WinError(c.get_last_error())


def ioc(direction, number, size):
    return (direction << 30) | (size << 16) | (ord("U") << 8) | number


class Ctrl(c.Structure):
    _fields_ = [
        ("bmRequestType", c.c_uint8),
        ("bRequest", c.c_uint8),
        ("wValue", c.c_uint16),
        ("wIndex", c.c_uint16),
        ("wLength", c.c_uint16),
        ("timeout", c.c_uint32),
        ("data", c.c_void_p),
    ]


class Bulk(c.Structure):
    _fields_ = [
        ("ep", c.c_uint),
        ("length", c.c_uint),
        ("timeout", c.c_uint),
        ("data", c.c_void_p),
    ]


def paths():
    if os.name == "nt":
        return windows_paths()
    if os.name == "posix":
        return linux_paths()
    raise OSError("This tool supports Windows 10/11 and Debian 10.")


def windows_paths():
    cm = c.WinDLL("cfgmgr32")
    guid = c.create_string_buffer(GUID.bytes_le)
    count = U()
    size = api(cm, "CM_Get_Device_Interface_List_SizeW", U, P, P, P, U)
    listing = api(cm, "CM_Get_Device_Interface_ListW", U, P, P, P, U, U)
    if size(c.byref(count), guid, None, 0):
        raise OSError("Unable to query device list")
    buf = c.create_unicode_buffer(count.value)
    if listing(guid, None, buf, count, 0):
        raise OSError("USB list changed, retry")
    return [p for p in buf[:].split("\0")
            if p.lower().split("#")[1:2] == ["vid_03f0&pid_52b1"]]


def sysfs_text(path):
    try:
        with open(path, "r") as handle:
            return handle.read().strip()
    except OSError:
        return ""


def linux_paths():
    root = "/sys/bus/usb/devices"
    if not os.path.isdir(root):
        return []
    found = []
    for name in sorted(os.listdir(root)):
        base = os.path.join(root, name)
        if sysfs_text(os.path.join(base, "idVendor")).lower() != "03f0":
            continue
        if sysfs_text(os.path.join(base, "idProduct")).lower() != "52b1":
            continue
        iface = os.path.join(base, name + ":1.0")
        if sysfs_text(os.path.join(iface, "bInterfaceClass")).lower() not in ("07", "7"):
            continue
        if sysfs_text(os.path.join(iface, "bInterfaceSubClass")) not in ("00", "0"):
            continue
        if sysfs_text(os.path.join(iface, "bInterfaceProtocol")) not in ("00", "0"):
            continue
        try:
            bus = int(sysfs_text(os.path.join(base, "busnum")))
            dev = int(sysfs_text(os.path.join(base, "devnum")))
        except ValueError:
            continue
        node = "/dev/bus/usb/%03d/%03d" % (bus, dev)
        if os.path.exists(node):
            found.append(node)
    return found


class Device:
    def __init__(self, path):
        self.fd = None
        self.usb = None
        self.handle = None
        self._ctrl_lock = threading.Lock()
        self._owner = 0
        self._stop = None
        self._keep_thread = None
        if os.name == "nt":
            self._open_windows(path)
        else:
            self._open_linux(path)

    def _open_windows(self, path):
        kernel = c.WinDLL("kernel32", use_last_error=True)
        usb = c.WinDLL("winusb", use_last_error=True)
        self.close_file = api(kernel, "CloseHandle", U, P)
        self.free = api(usb, "WinUsb_Free", U, P)
        create = api(kernel, "CreateFileW", P, c.c_wchar_p, U, U, P, U, U, P)
        self.handle = create(path, 0xc0000000, 0, None, 3, 0x40000000, None)
        require(self.handle != P(-1).value)
        self.usb = P()
        try:
            init = api(usb, "WinUsb_Initialize", U, P, P)
            require(init(self.handle, c.byref(self.usb)))
            policy = api(usb, "WinUsb_SetPipePolicy", U, P, B, U, U, P)
            for ep in (0x01, 0x81):
                require(policy(self.usb, ep, 3, 4, c.byref(U(5000))))
            self.read_pipe = api(usb, "WinUsb_ReadPipe", U, P, B, P, U, P, P)
            self.write_pipe = api(usb, "WinUsb_WritePipe", U, P, B, P, U, P, P)
            self.control = api(usb, "WinUsb_ControlTransfer", U, P, c.c_uint64, P, U, P, P)
        except Exception:
            self.close()
            raise

    def _open_linux(self, path):
        self.control_ioc = ioc(3, 0, c.sizeof(Ctrl))
        self.bulk_ioc = ioc(3, 2, c.sizeof(Bulk))
        self.claim_ioc = ioc(2, 15, c.sizeof(c.c_uint))
        self.release_ioc = ioc(2, 16, c.sizeof(c.c_uint))
        try:
            self.fd = os.open(path, os.O_RDWR | getattr(os, "O_CLOEXEC", 0))
        except PermissionError:
            raise OSError("Cannot open %s. On Debian 10 this node is usually root-only." % path)
        try:
            fcntl.ioctl(self.fd, self.claim_ioc, array.array("I", [0]))
        except OSError:
            os.close(self.fd)
            self.fd = None
            raise

    def close(self):
        self.release()
        if self.fd is not None:
            try:
                fcntl.ioctl(self.fd, self.release_ioc, array.array("I", [0]))
            except OSError:
                pass
            os.close(self.fd)
            self.fd = None
        if self.usb:
            self.free(self.usb)
            self.usb = None
        if self.handle:
            self.close_file(self.handle)
            self.handle = None

    def command(self, command, role=0):
        self.request(0x41, command, value=role, length=32)

    def _session_status(self):
        data = self.request(0xc1, 0x37, length=34)
        if len(data) != 34:
            raise OSError("Short session status")
        if data[32] > 7 or data[33] > 11:
            raise OSError(f"Invalid session status: phase={data[32]} last_reason={data[33]}")
        return data

    def state(self):
        data = self._session_status()
        if data[:32] != self._owner or data[32] not in (2, 3, 4, 5):
            raise OSError(f"USB session ended: phase={data[32]} last_reason={data[33]}")
        return data[32]

    def claim(self, generation, initiator=True):
        if len(generation) != 16:
            raise ValueError("Expected V3 generation")
        self._keep_error = None
        self._pending = bytearray()
        self._owner = generation + secrets.token_bytes(16)
        try:
            self.command(0x31, 3 if initiator else 4)
            if self.state() != 2:
                raise OSError("Unexpected claim state")
            stop = threading.Event()
            self._stop = stop

            self._keep_thread = threading.Thread(target=self._renew, args=(stop,), daemon=True)
            self._keep_thread.start()
            self.write(b"S3TX" + self._owner)
            marker = b"S3RX" + self._owner
            window = self.read(len(marker))
            remaining = 8192  # Discarded prefix, excluding the marker itself.
            while window != marker:
                if not remaining:
                    raise OSError("Stale USB stream")
                remaining -= 1
                window = window[1:] + self.read(1)
            self.command(0x35)
            deadline = time.monotonic() + 10
            while self.state() != 5:
                stop.wait(0.025)
                self._check_keep()
                if time.monotonic() >= deadline:
                    raise TimeoutError("Peer not ready")
            self._check_keep()
        except Exception:
            self.release(abort=True)
            self._check_keep()
            raise

    def _renew(self, stop):
        while not stop.wait(0.75):
            try:
                self.command(0x32)
            except OSError as error:
                self._keep_error = error
                stop.set()
                return

    def _check_keep(self):
        error = getattr(self, "_keep_error", None)
        if error is not None:
            raise OSError("USB KEEP failed: %s" % error) from error

    def _stop_renewal(self):
        stop = getattr(self, "_stop", None)
        thread = getattr(self, "_keep_thread", None)
        if stop is not None:
            stop.set()
        if thread is not None and thread is not threading.current_thread():
            thread.join()
        self._stop = self._keep_thread = None

    def confirm_response(self):
        # A TCP disconnect alone says nothing about delivery of the ACK.
        receipt = secrets.token_bytes(16)
        self.write(frame(b"ACK" + receipt))
        if receive(self) != b"DONE" + receipt:
            raise OSError("Missing receipt confirmation")
        self._stop_renewal()
        self._check_keep()

    def reply(self, payload):
        self.write(frame(payload))
        ack = receive(self)
        if len(ack) != 19 or not ack.startswith(b"ACK"):
            raise OSError("Missing response acknowledgement")
        # Do not race KEEP against the initiator closing after DONE.
        self._stop_renewal()
        self._check_keep()
        self.write(frame(b"DONE" + ack[3:]))
        # Keep the bridge open until the initiator has had time to read DONE.
        self.wait_peer_close()

    def wait_peer_close(self, timeout=3.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            data = self._session_status()
            phase, reason = data[32:]
            if phase in (0, 1, 6) and reason == 5:
                return
            if phase != 5 or data[:32] != self._owner:
                raise OSError(f"Unexpected session change during close: phase={phase} last_reason={reason}")
            time.sleep(0.05)
        raise TimeoutError("Peer did not close after acknowledgement")

    def release(self, abort=False):
        self._stop_renewal()
        owner = getattr(self, "_owner", 0)
        abort = abort or getattr(self, "_keep_error", None) is not None
        if owner and (self.fd is not None or self.usb):
            try:
                self.command(0x38 if abort else 0x33)
            except OSError:
                pass

        self._owner = 0

    def _request_unlocked(self, kind, command, value=0, length=0, payload=None):
        out = self._owner if payload is None else payload
        if payload is not None and (kind != 0x41 or len(payload) != length):
            raise ValueError("Invalid USB OUT payload")
        if self.fd is not None:
            payload = c.create_string_buffer(out, length) if kind == 0x41 else c.create_string_buffer(length)
            raw = c.create_string_buffer(c.sizeof(Ctrl))
            ctrl = c.cast(raw, c.POINTER(Ctrl)).contents
            ctrl.bmRequestType = kind
            ctrl.bRequest = command
            ctrl.wValue = value
            ctrl.wIndex = 0
            ctrl.wLength = length
            ctrl.timeout = 1000
            ctrl.data = c.addressof(payload) if length else None
            if fcntl.ioctl(self.fd, self.control_ioc, raw) != length:
                raise OSError("Short USB control transfer")
            return payload.raw if length else b""
        setup = int.from_bytes(struct.pack("<BBHHH", kind, command, value, 0, length), "little")
        buf = c.create_string_buffer(out, length) if kind == 0x41 else c.create_string_buffer(length)
        done = U()
        require(self.control(self.usb, setup, buf, length, c.byref(done), None))
        if done.value != length:
            raise OSError("Short USB control transfer")
        return buf.raw if buf else b""

    def request(self, kind, command, value=0, length=0, payload=None):
        lock = getattr(self, "_ctrl_lock", None)
        if lock is None:
            return self._request_unlocked(kind, command, value, length, payload)
        with lock:
            return self._request_unlocked(kind, command, value, length, payload)

    def _linux_bulk(self, ep, buf, timeout_ms):
        raw = c.create_string_buffer(c.sizeof(Bulk))
        bulk = c.cast(raw, c.POINTER(Bulk)).contents
        bulk.ep = ep
        bulk.length = len(buf)
        bulk.timeout = timeout_ms
        bulk.data = c.addressof(buf)
        while True:
            try:
                return fcntl.ioctl(self.fd, self.bulk_ioc, raw)
            except OSError as exc:
                if exc.errno == errno.EINTR:
                    continue
                if exc.errno in (errno.ETIMEDOUT, errno.EAGAIN):
                    return 0
                raise

    def write(self, data):
        self._check_keep()
        try:
            return self._write(data)
        finally:
            self._check_keep()

    def _write(self, data):
        if getattr(self, "fd", None) is not None:
            sent = 0
            while sent < len(data):
                self._check_keep()
                block = data[sent:sent + 16384]
                buf = c.create_string_buffer(block, len(block))
                n = self._linux_bulk(0x01, buf, 5000)
                if not n:
                    raise TimeoutError("USB write timed out")
                sent += n
            return
        sent = 0
        while sent < len(data):
            self._check_keep()
            block = data[sent:sent + 16384]
            n = U()
            if not self.write_pipe(self.usb, 1, block, len(block), c.byref(n), None):
                err = c.get_last_error()
                if err == 121:
                    raise TimeoutError("USB write timed out")
                raise c.WinError(err)
            if not n.value:
                raise OSError("Empty USB write")
            sent += n.value

    def read(self, count):
        self._check_keep()
        try:
            return self._read(count)
        finally:
            self._check_keep()

    def _read(self, count):
        # A USB packet can contain both the end of a header and payload.
        data = getattr(self, "_pending", bytearray())
        deadline = time.monotonic() + 5
        while len(data) < count:
            self._check_keep()
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("No data")
            size = min((count - len(data) + 63) // 64 * 64, 16384)
            buf = c.create_string_buffer(size)
            if getattr(self, "fd", None) is not None:
                received = self._linux_bulk(0x81, buf, max(1, int(left * 1000)))
            else:
                n = U()
                if not self.read_pipe(self.usb, 0x81, buf, size, c.byref(n), None):
                    err = c.get_last_error()
                    if err == 121:
                        received = 0
                    else:
                        raise c.WinError(err)
                else:
                    received = n.value
            if received:
                data.extend(buf.raw[:received])
                deadline = time.monotonic() + 5
        self._pending = data[count:]
        return bytes(data[:count])


def frame(payload):
    if len(payload) > LIMIT:
        raise ValueError("Maximum 64 MiB per message")
    return HEADER.pack(b"S2B1", len(payload), hashlib.sha256(payload).digest()) + payload


def receive(dev):
    header = dev.read(HEADER.size)
    if len(header) != HEADER.size:
        raise ValueError("Incomplete frame header")
    magic, size, digest = HEADER.unpack(header)
    if magic != b"S2B1" or size > LIMIT:
        raise ValueError("Invalid frame. Reconnect both boards.")
    payload = dev.read(size)
    if hashlib.sha256(payload).digest() != digest:
        raise ValueError("Checksum mismatch")
    return payload


def read_diagnostics(dev):
    data = dev.request(0xc1, 0x34, length=64)
    if len(data) != 64:
        raise ValueError("Incomplete diagnostics")
    return data


def diagnostics(dev):
    data = read_diagnostics(dev)
    label = data[:16].partition(b"\0")[0]
    version = "".join(chr(b) if 33 <= b <= 126 else "?" for b in label) or "unknown"
    links, expired, full, wait = struct.unpack("<4I", data[16:32])
    return ("firmware=%s links=%d expired=%d usb_full=%d tcp_wait=%d" %
            (version, links, expired, full, wait) +
            " peak=%d in_done=%d tx=%d rx=%d wifi_lost=%d reason=%d rssi=%d sessions=%d" %
            struct.unpack("<6IiI", data[32:]))


def network_status(dev):
    """Read the public control layout without displaying SSID, IP or credentials."""
    data = dev.request(0xc1, 0x40, length=64)
    states = ("idle", "scanning", "joining", "wifi", "wss", "failed", "setup")
    if (len(data) != 64 or data[45] != 2 or data[0] >= len(states) or
            data[2] > 1 or data[3] > 32 or data[40] > 6 or data[41] > 16 or
            max(data[42:45]) > 1 or (data[0] == 5) != bool(data[40]) or
            (data[42] and data[0] != 4) or (data[0] and not data[44]) or any(data[46:])):
        raise ValueError("Invalid public network status")
    return ("state=%s saved=%d aps=%d error=%d streaming=%d busy=%d holding=%d" %
            (states[data[0]], data[2], data[41], data[40], data[42], data[43], data[44]))


def fault(dev):
    data = dev.request(0xc1, 0x3a, length=64)
    if len(data) != 64 or data[:4] != b"UF03":
        raise ValueError("Invalid FAULT3 snapshot")
    (number, reason, ms, setup, ack, age, acks, tx, rx, pending_tcp, pending_usb,
     done, minimum, reconnect, storage) = struct.unpack("<15I", data[4:])
    if storage in (0, 4) and not any(data[4:60]):
        return "No fault recorded" if storage == 0 else "Fault record read failed"
    resets = {12: "task_watchdog", 13: "interrupt_watchdog", 14: "watchdog",
              15: "panic", 16: "brownout"}
    if reason in resets:
        if storage not in (1, 2) or any(data[12:60]):
            raise ValueError("Invalid FAULT3 reset record")
        result = ("saved", "write_error")[storage - 1]
        return f"fault={number} storage={result} reason={reason} reset={resets[reason]}"
    if (storage not in (1, 2, 3) or reason not in (2, 3, 8, 9, 10, 11) or
            max(setup, ack) > 255 or max(pending_usb, pending_tcp) > 262144 or
            reconnect > 1 or (reconnect and reason != 3)):
        raise ValueError("Invalid FAULT3 counters")
    result = ("saved", "write_error", "throttled")[storage - 1]
    return (f"fault={number} storage={result} reason={reason} uptime_ms={ms} "
            f"setup=0x{setup:02x} ack=0x{ack:02x} ack_age_ms={age} acks={acks} "
            f"tx={tx} rx={rx} pending_tcp={pending_tcp} pending_usb={pending_usb} "
            f"in_done={done} internal_min={minimum} reenumeration_requested={reconnect}")


def performance(dev):
    data = dev.request(0xc1, 0x39, length=64)
    if len(data) != 64 or data[:4] != b"PF03":
        raise ValueError("Invalid PERF3 snapshot")
    (active, ms, idle, cpu, free, minimum, largest, psram, channel, rssi,
     mean, completions, waiting, fifo, batch) = struct.unpack("<9Ii5I", data[4:])
    if active > 1 or idle > 1000:
        raise ValueError("Invalid PERF3 counters")
    if not cpu:
        return "No session sample yet"
    return (f"active={active} elapsed_ms={ms} idle={idle/10:.1f}% cpu_mhz={cpu} "
            f"internal_free={free} internal_min={minimum} largest_dma={largest} "
            f"psram={psram} channel={channel} rssi={rssi} "
            f"mean_in={mean} completions={completions} tcp_wait_ms={waiting} "
            f"fifo={fifo} batch={batch}")


def maintain(dev, action, serial):
    op, suffix = {"reboot": (0x3b, b"RB"), "bootloader": (0x3c, b"DL")}[action]
    status = dev.request(0xc1, 0x30, length=26)
    if (len(status) != 26 or status[0] != 3 or status[1] > 1 or
            status[2] > 1 or status[3] or serial.upper() != status[4:10].hex().upper()):
        raise ValueError("Check board serial, USB protocol and idle state")
    dev.request(0x41, op, length=8, payload=status[4:10] + suffix)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--index", type=int, default=0)
    sub = parser.add_subparsers(dest="cmd", required=True)
    for name in ("list", "status", "diag", "perf", "fault", "net", "recv", "echo"):
        sub.add_parser(name)
    for name in ("reboot", "bootloader"):
        sub.add_parser(name).add_argument("serial", help="12 hex digits from status")
    sub.add_parser("send").add_argument("text")
    sub.add_parser("bench").add_argument("size", type=int, nargs="?", default=1048576)
    args = parser.parse_args()
    devices = paths()
    if args.cmd == "list":
        for i, path in enumerate(devices):
            print(i, path)
        if not devices:
            if os.name == "nt":
                print("No S2 Bridge WinUSB interface found.")
            else:
                print("No S2 interface 07/00/00 found.")
        return
    if not 0 <= args.index < len(devices):
        raise OSError("Device not found. Run list first.")
    result = None
    try:
        dev = Device(devices[args.index])
    except OSError as exc:
        if exc.errno == errno.EBUSY or getattr(exc, "winerror", None) == 32:
            raise OSError("USB interface is busy. Close the other application and retry.") from exc
        raise
    try:
        status = dev.request(0xc1, 0x30, length=26)
        if len(status) != 26:
            raise OSError("Invalid wireless bridge status length")
        protocol, role, link, busy = status[:4]
        if protocol != 3:
            raise ValueError("Unsupported USB protocol")
        if role > 1 or not busy <= link <= 1:
            raise ValueError("Invalid wireless bridge status")
        if args.cmd in ("status", "diag", "perf", "fault", "net"):
            print("AP" if role else "Station", status[4:10].hex().upper(),
                  "TCP:", bool(link), "In use:", bool(busy))
            if args.cmd == "diag":
                print(diagnostics(dev))
            elif args.cmd == "fault":
                print(fault(dev))
            elif args.cmd == "perf":
                print(performance(dev))
            elif args.cmd == "net":
                print(network_status(dev))
        elif busy:
            raise OSError("Wireless bridge is busy. Wait for the current session to finish and retry.")
        elif args.cmd in ("reboot", "bootloader"):
            maintain(dev, args.cmd, args.serial)
            result = f"{args.serial.upper()} acknowledged {args.cmd}"
        elif not link:
            raise OSError("Wireless link offline")
        elif args.cmd == "send":
            dev.claim(status[10:26], args.cmd in ("send", "bench"))
            dev.write(frame(args.text.encode()))
            if receive(dev) != b"OK":
                raise OSError("Missing receiver acknowledgement")
            dev.confirm_response()
        elif args.cmd == "recv":
            dev.claim(status[10:26], args.cmd in ("send", "bench"))
            result = receive(dev).decode()
            dev.reply(b"OK")
        elif args.cmd == "echo":
            dev.claim(status[10:26], args.cmd in ("send", "bench"))
            dev.reply(receive(dev))
        elif args.cmd == "bench":
            if not 1 <= args.size <= LIMIT:
                raise ValueError("Size must be 1..67108864")
            dev.claim(status[10:26], args.cmd in ("send", "bench"))
            data = os.urandom(args.size)
            start = time.perf_counter()
            dev.write(frame(data))
            if receive(dev) != data:
                raise ValueError("Echo mismatch")
            elapsed = time.perf_counter() - start
            dev.confirm_response()
            result = "Verified %d bytes each way, %.3fs, %.3f MB/s round-trip payload" % (
                len(data), elapsed, len(data) * 2 / elapsed / 1e6)
    except BaseException:
        dev.release(abort=True)
        raise
    finally:
        dev.close()
    if result is not None:
        print(result)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as exc:
        sys.exit(str(exc))
