"""Verify and package the two locally paired PlatformIO builds."""
from pathlib import Path
import hashlib
import re
import struct
import zipfile
from bridge import FIRMWARE, GUID

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"
ROLES = ("ap", "station")


def validate(role, secrets):
    directory = ROOT / ".pio" / "build" / role
    config = (directory / "config" / "sdkconfig.h").read_text().splitlines()
    for key, value in {
        "ESP_DEFAULT_CPU_FREQ_MHZ": 240, "COMPILER_OPTIMIZATION_PERF": 1,
        "TINYUSB_MODE_DMA": 1, "LWIP_TCP_SND_BUF_DEFAULT": 32768,
        "LWIP_TCP_WND_DEFAULT": 32768, "LWIP_TCP_RECVMBOX_SIZE": 25,
        "FREERTOS_UNICORE": 1, "FREERTOS_HZ": 1000, "FREERTOS_GENERATE_RUN_TIME_STATS": 1,
        "FREERTOS_RUN_TIME_COUNTER_TYPE_U64": 1, "FREERTOS_RUN_TIME_STATS_USING_ESP_TIMER": 1,
        "ESPTOOLPY_FLASHMODE_QIO": 1, "ESPTOOLPY_FLASHFREQ_80M": 1,
    }.items():
        if f"#define CONFIG_{key} {value}" not in config:
            raise ValueError(f"{role}: stale CONFIG_{key}, rebuild in a clean directory")
    if "#define CONFIG_ESP_WIFI_STA_DISCONNECTED_PM_ENABLE 1" in config:
        raise ValueError(f"{role}: unexpected station power-saving mode")
    if "#define CONFIG_SPIRAM 1" in config:
        for option in ("SPIRAM_SPEED_80M", "SPIRAM_IGNORE_NOTFOUND", "SPIRAM_USE_CAPS_ALLOC"):
            if f"#define CONFIG_{option} 1" not in config:
                raise ValueError(f"{role}: unexpected PSRAM profile: {option}")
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
    assert len(app) < 0x300000
    assert app[48:80].rstrip(b"\0") == FIRMWARE
    assert all(s in app for s in secrets)
    assert bytes.fromhex("1201100200000040f003b152000201020301") in app
    assert bytes.fromhex("050f2100011c100500") in app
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
    start = app.index(b"WINUSB") - 30
    ms = app[start:start + 178]
    assert ms[:26] == bytes.fromhex("0a00000000000306b200080001000000aa00080002000000a200")
    assert ms[54:96].decode("utf-16-le") == "DeviceInterfaceGUIDs\0"
    assert ms[96:98] == b"P\0"
    assert ms[98:].decode("utf-16-le").lower() == "{" + str(GUID) + "}\0\0"
    return parts


def main():
    if not __debug__:
        raise RuntimeError("Run without -O")
    secrets = re.findall(rb'"([^"]+)"', (ROOT / "src" / "pair.h").read_bytes())
    assert len(secrets) == 2 and len(secrets[1]) == 32
    builds = {role: validate(role, secrets) for role in ROLES}
    assert builds["ap"]["firmware"] != builds["station"]["firmware"]
    DIST.mkdir(exist_ok=True)
    files = {}
    for role, parts in builds.items():
        for name, data in parts.items():
            files[f"{role}/{name}.bin"] = data
    for name in ("tools/bridge.py", "README.md"):
        files[name] = (ROOT / name).read_bytes()
    files["SHA256SUMS.txt"] = "".join(
        f"{hashlib.sha256(data).hexdigest()}  {name}\n" for name, data in files.items()
    ).encode()
    path = DIST / f"S2-Mini-Bridge-pair-{FIRMWARE.decode('ascii')}.zip"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data in files.items():
            archive.writestr(name, data)
    with zipfile.ZipFile(path) as archive:
        assert archive.testzip() is None
    print("Verified both USB descriptors, images, partitions and pairing. Output:", path)


if __name__ == "__main__":
    main()
