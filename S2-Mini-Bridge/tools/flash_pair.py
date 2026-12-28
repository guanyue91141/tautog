"""Flash one locally attached pair from an unpacked package. Requires esptool 4.11."""
import argparse
from contextlib import ExitStack, closing
from hashlib import sha256
from pathlib import Path
import re
import time

import bridge

ROOT = Path(__file__).resolve().parents[1]
IMAGES = (("0x1000", "bootloader"), ("0x8000", "partitions"), ("0x10000", "firmware"))


def check_package(root):
    manifest = {}
    for row in (root / "SHA256SUMS.txt").read_text(encoding="ascii").splitlines():
        digest, name = row.split("  ", 1)
        if name in manifest or not re.fullmatch("[0-9a-f]{64}", digest):
            raise ValueError("Invalid manifest")
        manifest[name] = digest
    for role in ("ap", "station"):
        for _, stem in IMAGES:
            name = f"{role}/{stem}.bin"
            data = (root / name).read_bytes()
            if not data or sha256(data).hexdigest() != manifest.get(name):
                raise ValueError(f"Image checksum failed: {name}")
            if stem == "firmware" and data[48:80].rstrip(b"\0") != bridge.FIRMWARE:
                raise ValueError(f"Unexpected version: {name}")
    if manifest["ap/firmware.bin"] == manifest["station/firmware.bin"]:
        raise ValueError("Identical AP and Station applications")


def inventory(stack, targets):
    boards = {}
    paths = bridge.paths()
    if len(paths) != 2:
        raise OSError("Connect just the pair and close the desktop app")
    for path in paths:
        dev = stack.enter_context(closing(bridge.Device(path)))
        state = dev.request(0xc1, 0x30, length=26)
        if (len(state) != 26 or state[0] != 3 or state[1] > 1 or state[2] > 1 or state[3]):
            raise OSError("Invalid or busy board")
        role = "ap" if state[1] else "station"
        if role in boards or state[4:10].hex().upper() != targets[role]:
            raise OSError("Unexpected board identity or role")
        bridge.read_diagnostics(dev)
        boards[role] = dev, state
    return boards


def enter_download(targets):
    with ExitStack() as stack:
        boards = inventory(stack, targets)
        for role, (dev, _) in boards.items():
            bridge.maintain(dev, "bootloader", targets[role])
            print(role, targets[role], "accepted bootloader", flush=True)


def ports():
    from serial.tools.list_ports import comports
    return sorted(p.device for p in comports() if (p.vid, p.pid) == (0x303a, 0x0002))


def flash(targets, root, esptool):
    # Re-identify by silicon MAC. Never infer roles from port order.
    deadline = time.monotonic() + 20
    while len(ports()) < 2 and time.monotonic() < deadline:
        time.sleep(0.25)
    found = ports()
    if len(found) != 2:
        raise OSError(f"Expected two S2 ROM ports, found {found}")
    with ExitStack() as stack:
        devices = {}
        for port in found:
            chip = esptool.detect_chip(port=port, connect_mode="no_reset", connect_attempts=3)
            stack.callback(chip._port.close)
            if chip.CHIP_NAME != "ESP32-S2":
                raise OSError(f"{port}: expected ESP32-S2")
            serial = bytes(chip.read_mac()).hex().upper()
            print(port, serial, flush=True)
            devices[serial] = chip
        if set(devices) != set(targets.values()):
            raise OSError("ROM MACs do not match the selected pair")
        for role, serial in targets.items():
            args = ["--chip", "esp32s2", "--before", "no_reset", "--after", "hard_reset", "write_flash"]
            for address, stem in IMAGES:
                args.extend([address, str(root / role / (stem + ".bin"))])
            print("Writing", role, serial, flush=True)
            esptool.main(args, esp=devices[serial])


def verify(targets):
    deadline = time.monotonic() + 35
    last = "Waiting for WinUSB / usbfs"
    while time.monotonic() < deadline:
        time.sleep(0.5)
        try:
            with ExitStack() as stack:
                boards = inventory(stack, targets)
                a, b = [item[1] for item in boards.values()]
                if a[2] and b[2] and a[10:] == b[10:]:
                    print("Verified both boards", bridge.FIRMWARE.decode(), "linked and idle")
                    return
                last = "Waiting for wireless TCP"
        except (ValueError, OSError) as exc:
            last = str(exc)
    raise TimeoutError(last)


def main():
    import esptool
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ap", required=True)
    parser.add_argument("--station", required=True)
    parser.add_argument("--in-rom", action="store_true", help="both boards already in download mode")
    args = parser.parse_args()
    targets = {"ap": args.ap.upper(), "station": args.station.upper()}
    if len(set(targets.values())) != 2 or not all(re.fullmatch("[A-F0-9]{12}", s) for s in targets.values()):
        parser.error("Specify two distinct board serial numbers")
    if esptool.__version__ != "4.11.0":
        parser.error("Install esptool==4.11.0")
    check_package(ROOT)
    if not args.in_rom:
        if ports():
            parser.error("Remove unrelated download devices before switching the pair")
        enter_download(targets)
    flash(targets, ROOT, esptool)
    verify(targets)


if __name__ == "__main__":
    main()
