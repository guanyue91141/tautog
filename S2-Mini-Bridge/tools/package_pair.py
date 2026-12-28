"""Verify and package the two locally paired PlatformIO builds."""
from pathlib import Path
import hashlib
import os
import re
import struct
import zipfile
from bridge import GUID

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"
ROLES = ("ap", "station")


def validate_usb(app):
    # One interface, so both features must belong to the device itself.
    name = "DeviceInterfaceGUIDs\0".encode("utf-16-le")
    value = ("{" + str(GUID).upper() + "}\0\0").encode("utf-16-le")
    compat = struct.pack("<HH8s8s", 20, 3, b"WINUSB", b"")
    prop = (struct.pack("<HHHH", 10 + len(name) + len(value), 4, 7, len(name))
            + name + struct.pack("<H", len(value)) + value)
    total = 10 + len(compat) + len(prop)
    ms = struct.pack("<HHIH", 10, 0, 0x06030000, total) + compat + prop
    bos = (bytes.fromhex("050f2100011c100500df60ddd88945c74c9cd2659d9e648a9f")
           + struct.pack("<IHBB", 0x06030000, total, 0x20, 0))
    if len(ms) != 162 or ms not in app or bos not in app:
        raise ValueError("Invalid device-level WinUSB descriptor set or BOS")
    if bytes.fromhex("1201100200000040f003b152010201020301") not in app:
        raise ValueError("Invalid USB device descriptor or bcdDevice")


def validate_role(role, app, elf):
    # The app descriptor binds the image to its unstripped PlatformIO ELF.
    # Only the Station links station_ready, only the AP queries its STA list.
    if app[176:208] != hashlib.sha256(elf).digest():
        raise ValueError(f"{role}: firmware.bin and firmware.elf do not match")
    symbols = (b"\0esp_wifi_ap_get_sta_list\0" in elf, b"\0station_ready\0" in elf)
    if symbols != (role == "ap", role == "station"):
        raise ValueError(f"{role}: wrong or unknown board role")


def validate(role, secrets, version):
    directory = ROOT / ".pio" / "build" / role
    config = (directory / "config" / "sdkconfig.h").read_text().splitlines()
    for key, value in {
        "ESP_DEFAULT_CPU_FREQ_MHZ": 240, "COMPILER_OPTIMIZATION_PERF": 1,
        "TINYUSB_MODE_SLAVE": 1, "LWIP_WND_SCALE": 1, "LWIP_TCP_RCV_SCALE": 1,
        "LWIP_TCP_SND_BUF_DEFAULT": 32768, "LWIP_TCP_WND_DEFAULT": 65536,
        "LWIP_TCP_RECVMBOX_SIZE": 48,
        "LWIP_TCP_QUEUE_OOSEQ": 1, "LWIP_TCP_OOSEQ_MAX_PBUFS": 12,
        "LWIP_TCP_MSS": 1440, "LWIP_TCP_OVERSIZE_MSS": 1, "LWIP_SO_LINGER": 1,
        "SPIRAM": 1, "SPIRAM_BOOT_INIT": 1, "SPIRAM_MEMTEST": 1,
        "SPIRAM_SPEED_80M": 1, "SPIRAM_USE_CAPS_ALLOC": 1, "SPIRAM_TRY_ALLOCATE_WIFI_LWIP": 1,
        "ESP_WIFI_STATIC_RX_BUFFER_NUM": 10, "ESP_WIFI_STATIC_TX_BUFFER_NUM": 10,
        "ESP_WIFI_CACHE_TX_BUFFER_NUM": 16, "ESP_WIFI_DYNAMIC_RX_BUFFER_NUM": 48,
        "ESP_WIFI_RX_BA_WIN": 6,
        "FREERTOS_UNICORE": 1, "FREERTOS_HZ": 1000, "FREERTOS_GENERATE_RUN_TIME_STATS": 1,
        "FREERTOS_RUN_TIME_COUNTER_TYPE_U64": 1, "FREERTOS_RUN_TIME_STATS_USING_ESP_TIMER": 1,
        "ESPTOOLPY_FLASHMODE_QIO": 1, "ESPTOOLPY_FLASHFREQ_80M": 1,
    }.items():
        if f"#define CONFIG_{key} {value}" not in config:
            raise ValueError(f"{role}: stale CONFIG_{key}, rebuild in a clean directory")
    if "#define CONFIG_TINYUSB_MODE_DMA 1" in config:
        raise ValueError(f"{role}: unexpected DWC2 buffer DMA")
    if "#define CONFIG_ESP_WIFI_STA_DISCONNECTED_PM_ENABLE 1" in config:
        raise ValueError(f"{role}: unexpected station power-saving mode")
    if "#define CONFIG_SPIRAM_IGNORE_NOTFOUND 1" in config:
        raise ValueError(f"{role}: external RAM must be mandatory")
    parts = {name: (directory / (name + ".bin")).read_bytes()
             for name in ("bootloader", "partitions", "firmware")}
    flash = (directory / "flash_args").read_text()
    assert "4MB" in flash and "0x1000 bootloader/" in flash
    assert "0x8000 partition_table/" in flash and "0x10000 " in flash
    for image in (parts["bootloader"], parts["firmware"]):
        assert image[0] == 0xe9 and image[12:14] == b"\x02\x00"
        assert hashlib.sha256(image[:-32]).digest() == image[-32:]
    assert len(parts["bootloader"]) <= 0x7000
    assert len(parts["partitions"]) <= 0x1000
    header = struct.unpack_from("<HBBII", parts["partitions"], 64)
    assert header == (0x50aa, 0, 0, 0x10000, 0x300000)
    app = parts["firmware"]
    validate_role(role, app, (directory / "firmware.elf").read_bytes())
    assert len(app) < 0x300000
    assert app[48:80].rstrip(b"\0") == version
    assert all(s in app for s in secrets)
    validate_usb(app)
    assert bytes.fromhex(
        "0902200001010080fa"
        "090400000207000004"
        "07050102400000"
        "07058102400000") in app
    assert b"HP\0" in app and b"MFG:HP;MDL:Printer;CLS:PRINTER;" in app
    assert b"Printer" in app
    assert b"S2 Lab" not in app and b"S2Lab" not in app
    assert b"S2 Data Bridge" not in app and b"S2 Wireless Receiver" not in app
    assert b"S2 Mouse" not in app and bytes.fromhex("07058203100001") not in app
    return parts


def main():
    if not __debug__:
        raise RuntimeError("Run without -O")
    header = os.environ.get("TAUTOG_PAIR_HEADER")
    cfg = Path(header) if header else ROOT / "src" / "pair.h"
    if not cfg.is_absolute():
        raise ValueError("TAUTOG_PAIR_HEADER must be an absolute path")
    secrets = re.findall(rb'"([^"]+)"', cfg.read_bytes())
    assert len(secrets) == 2 and len(secrets[1]) == 32
    cmake = (ROOT / "CMakeLists.txt").read_bytes()
    match = re.search(rb"(?m)^\s*set\(PROJECT_VER\s+([\w.+-]{1,15})\)\s*$", cmake)
    if not match:
        raise ValueError("Invalid S2 PROJECT_VER")
    version = match.group(1)
    builds = {role: validate(role, secrets, version) for role in ROLES}
    assert builds["ap"]["firmware"] != builds["station"]["firmware"]
    DIST.mkdir(exist_ok=True)
    files = {}
    for role, parts in builds.items():
        for name, data in parts.items():
            files[f"{role}/{name}.bin"] = data
    for name in ("tools/bridge.py", "tools/duplex.py", "tools/flash_pair.py", "README.md"):
        files[name] = (ROOT / name).read_bytes()
    files["SHA256SUMS.txt"] = "".join(
        f"{hashlib.sha256(data).hexdigest()}  {name}\n" for name, data in files.items()
    ).encode()
    path = DIST / f"S2-Mini-Bridge-pair-{version.decode('ascii')}.zip"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data in files.items():
            archive.writestr(name, data)
    with zipfile.ZipFile(path) as archive:
        assert archive.testzip() is None
    print("Verified both USB descriptors, images, partitions and pairing. Output:", path)


if __name__ == "__main__":
    main()
