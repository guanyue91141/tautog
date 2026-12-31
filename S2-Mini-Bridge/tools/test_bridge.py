import io
import unittest
import struct
import bridge
import ctypes
import duplex
import hashlib
import package_pair
import flash_pair
import tempfile
from pathlib import Path
from unittest.mock import patch, Mock


class Protocol(unittest.TestCase):
    def test_package_must_match_before_switching_to_rom(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            lines = []
            for role in ("ap", "station"):
                (root / role).mkdir()
                for _, name in flash_pair.IMAGES:
                    path = f"{role}/{name}.bin"
                    data = bytes(48) + b"7.0.1".ljust(32, b"\0") + role.encode()
                    (root / path).write_bytes(data)
                    lines.append(hashlib.sha256(data).hexdigest() + "  " + path)
            (root / "SHA256SUMS.txt").write_text("\n".join(lines), encoding="ascii")
            self.assertEqual(flash_pair.check_package(root), b"7.0.1")
            image = root / "station/firmware.bin"
            different = image.read_bytes().replace(b"7.0.1", b"8.0.0")
            image.write_bytes(different)
            lines[-1] = hashlib.sha256(different).hexdigest() + "  station/firmware.bin"
            (root / "SHA256SUMS.txt").write_text("\n".join(lines), encoding="ascii")
            with self.assertRaisesRegex(ValueError, "versions differ"):
                flash_pair.check_package(root)
            image.write_bytes(b"damaged")
            with self.assertRaisesRegex(ValueError, "checksum"):
                flash_pair.check_package(root)

    @patch.object(flash_pair.time, "sleep")
    def test_start_application_clears_only_force_bit_and_resets_once(self, _sleep):
        for flags, stuck in [(0x20, False), (0x21, False), (0x21, True)]:
            with self.subTest(flags=flags, stuck=stuck):
                chip = Mock()
                stub = chip.STUB_CLASS.return_value
                stub.RTC_CNTL_OPTION1_REG = 0x3F408128
                stub.RTC_CNTL_FORCE_DOWNLOAD_BOOT_MASK = 1
                stub.read_reg.side_effect = [flags, flags if stuck else 0x20]
                if stuck:
                    with self.assertRaisesRegex(OSError, "force-download"):
                        flash_pair.start_application(chip)
                    stub.command.assert_not_called()
                else:
                    flash_pair.start_application(chip)
                    self.assertEqual(stub._port.timeout, 1)
                    stub.command.assert_called_once_with(
                        stub.ESP_WRITE_REG, struct.pack("<IIII", 0x3F408000, 1 << 31, 1 << 31, 0),
                        wait_response=False, timeout=1)
                if flags & 1:
                    stub.write_reg.assert_called_once_with(0x3F408128, 0, 1)
                    self.assertEqual(stub.read_reg.call_count, 2)
                else:
                    stub.write_reg.assert_not_called()

    @patch.object(flash_pair, "start_application")
    @patch.object(flash_pair, "ports", return_value=["COM1", "COM2"])
    def test_flash_preflights_both_rom_macs_and_matches_by_role(self, _ports, start):
        serials = {"ap": "112233445566", "station": "665544332211"}
        tool = Mock()
        a, b = Mock(CHIP_NAME="ESP32-S2"), Mock(CHIP_NAME="ESP32-S2")
        a.read_mac.return_value = bytes.fromhex(serials["ap"])
        b.read_mac.return_value = bytes(6)
        tool.detect_chip.side_effect = [b, a]
        with self.assertRaisesRegex(OSError, "MACs"):
            flash_pair.flash(serials, Path("."), tool)
        tool.main.assert_not_called()
        start.assert_not_called()
        b.read_mac.return_value = bytes.fromhex(serials["station"])
        tool.detect_chip.side_effect = [b, a]
        b.uses_usb_otg.return_value = False
        with self.assertRaisesRegex(OSError, "USB-OTG"):
            flash_pair.flash(serials, Path("."), tool)
        tool.main.assert_not_called()
        start.assert_not_called()
        b.uses_usb_otg.return_value = True
        tool.detect_chip.side_effect = [b, a]
        tool.main.side_effect = OSError("write failed")
        with self.assertRaisesRegex(OSError, "write failed"):
            flash_pair.flash(serials, Path("."), tool)
        start.assert_not_called()
        tool.main.reset_mock(side_effect=True)
        tool.detect_chip.side_effect = [b, a]
        flash_pair.flash(serials, Path("."), tool)
        self.assertEqual(tool.main.call_count, 2)
        self.assertEqual([args[0] for args, _ in start.call_args_list], [a, b])
        for (args, kwargs), role, chip in zip(tool.main.call_args_list, serials, [a, b]):
            self.assertIs(kwargs["esp"], chip)
            self.assertEqual(args[0][4:7], ["--after", "no_reset_stub", "write_flash"])
            self.assertEqual(args[0][-1], str(Path(role) / "firmware.bin"))
            self.assertEqual(args[0][-6::2], ["0x1000", "0x8000", "0x10000"])

    def test_image_must_match_elf_and_role(self):
        ap = b"\0esp_wifi_ap_get_sta_list\0"
        sta = b"\0station_ready\0"
        for role, elf, wrong in (("ap", ap, sta), ("station", sta, ap)):
            image = bytes(176) + hashlib.sha256(elf).digest()
            package_pair.validate_role(role, image, elf)
            with self.assertRaisesRegex(ValueError, "do not match"):
                package_pair.validate_role(role, image, wrong)
            with self.assertRaisesRegex(ValueError, "board role"):
                package_pair.validate_role(role, bytes(176) + hashlib.sha256(wrong).digest(), wrong)

    def test_duplex_error_cancels_pending_readers(self):
        devices = [Mock(), Mock()]
        devices[0].write.side_effect = OSError("disconnected")
        with duplex.ThreadPoolExecutor(4) as pool:
            with self.assertRaisesRegex(OSError, "disconnected"):
                duplex.exercise(pool, devices, 16384, None, 2)
        for device in devices:
            device.read.assert_not_called()

    def test_windows_paths_check_hardware_id(self):
        good = r"\\?\USB#VID_03F0&PID_52B1#1234#{guid}"
        paths = [good.replace("03F0", "0001"), good.replace("52B1", "52B10"), good]
        listing = "\0".join(paths) + "\0\0"

        def size(count, *_):
            count._obj.value = len(listing)
            return 0

        def fill(guid, device, buf, *_):
            buf[:] = listing
            return 0

        with patch.object(ctypes, "WinDLL", create=True), patch.object(bridge, "api", side_effect=[size, fill]):
            self.assertEqual(bridge.windows_paths(), [good])

    def test_linux_bulk_lengths(self):
        dev = object.__new__(bridge.Device)
        dev.fd, dev.bulk_ioc = 1, 2
        payload = bytes(range(251)) * 80
        wire = io.BytesIO()
        def ioctl(fd, op, raw):
            bulk = bridge.Bulk.from_buffer(raw)
            if bulk.ep == 1:
                return wire.write(ctypes.string_at(bulk.data, min(4096, bulk.length)))
            self.assertEqual(bulk.length % 64, 0)
            block = wire.read(min(63, bulk.length))
            ctypes.memmove(bulk.data, block, len(block))
            return len(block)
        with patch.object(bridge, "fcntl", Mock(ioctl=ioctl), create=True):
            dev.write(bridge.frame(payload))
            self.assertEqual(wire.getvalue(), bridge.frame(payload))
            wire.seek(0)
            self.assertEqual(bridge.receive(dev), payload)

    def test_round_trip(self):
        data = [bytes(i % 256 for i in range(n)) for n in
                (0, 1, 23, 24, 25, 63, 64, 65, 4096, 65536, 1048576)]
        stream = io.BytesIO(b"".join(map(bridge.frame, data)))
        for msg in data:
            self.assertEqual(bridge.receive(stream), msg)
        self.assertEqual(stream.read(), b"")

    def test_integrity(self):
        packet = bridge.frame(b"hello")
        for bad in (packet[:15], packet[:-1], packet[:-1]+b"X", b"oops"+packet[4:],
                    packet[:4]+struct.pack("<I", 0xffffffff)+packet[8:]):
            with self.assertRaises(ValueError):
                bridge.receive(io.BytesIO(bad))

    def test_short_transfers(self):
        dev = object.__new__(bridge.Device)
        dev.usb = None
        wire = io.BytesIO()

        def short_write(handle, ep, data, size, done, overlap):
            self.assertEqual(ep, 1)
            done._obj.value = wire.write(data[:min(size, 301)])
            return 1

        def short_read(handle, ep, buf, size, done, overlap):
            self.assertEqual(ep, 0x81)
            block = wire.read(min(31, size))
            buf[:len(block)] = block
            done._obj.value = len(block)
            return 1

        dev.write_pipe, dev.read_pipe = short_write, short_read
        message = bytes(range(256))*257
        dev.write(bridge.frame(message))
        wire.seek(0)
        self.assertEqual(bridge.receive(dev), message)

    def test_performance(self):
        dev = Mock()
        dev.request.return_value = struct.pack("<4s9Ii5I", b"PF03", 0, 2100, 435, 240,
            70000, 46000, 30000, 2097152, 11, -42, 1664, 100, 41, 8192, 2048)
        line = bridge.performance(dev)
        dev.request.assert_called_once_with(0xc1, 0x39, length=64)
        for item in ("idle=43.5%", "rssi=-42", "tcp_wait_ms=41", "batch=2048"):
            self.assertIn(item, line)
        dev.request.return_value = b"PF03" + bytes(60)
        self.assertIn("No session", bridge.performance(dev))
        for bad in (bytes(64), b"PF03", b"PF03" + bytes([255])*60):
            dev.request.return_value = bad
            with self.assertRaises(ValueError):
                bridge.performance(dev)

    def test_maintenance_checks_serial_idle_and_protocol_without_diag(self):
        mac = bytes.fromhex("00112233ABCD")
        for cmd, op, suffix in [("reboot", 0x3b, b"RB"), ("bootloader", 0x3c, b"DL")]:
            dev = Mock()
            dev.request.side_effect = [bytes([3, 0, 0, 0]) + mac + bytes(16), b""]
            bridge.maintain(dev, cmd, mac.hex())
            self.assertEqual(dev.request.call_count, 2)
            dev.request.assert_called_with(0x41, op, length=8, payload=mac + suffix)
            for head, serial in [(bytes([3, 0, 1, 1]), mac.hex()),
                                 (bytes([3, 0, 0, 0]), "000000000000"),
                                 (bytes([4, 1, 1, 0]), mac.hex())]:
                dev.reset_mock()
                dev.request.side_effect = [head + mac + bytes(16)]
                with self.assertRaises(ValueError):
                    bridge.maintain(dev, cmd, serial)
                dev.request.assert_called_once_with(0xc1, 0x30, length=26)

    @patch.object(bridge, "paths", return_value=["ap", "station"])
    @patch.object(bridge, "Device")
    def test_upgrade_only_compares_to_package_after_flashing(self, device, _paths):
        targets = {"ap": "112233445566", "station": "665544332211"}
        boards = {role: Mock() for role in targets}
        device.side_effect = boards.__getitem__
        for role, dev in boards.items():
            status = bytes([3, int(role == "ap"), 1, 0]) + bytes.fromhex(targets[role]) + bytes(16)
            dev.request.side_effect = [status, status, b"", status, b"7.1.0".ljust(64, b"\0"),
                                       status, b"8.0.0".ljust(64, b"\0")]
        flash_pair.enter_download(targets)
        for dev in boards.values():
            self.assertEqual([args[1] for args, _ in dev.request.call_args_list], [0x30, 0x30, 0x3c])
        with patch.object(flash_pair.time, "sleep"):
            flash_pair.verify(targets, b"7.1.0")
            with patch.object(flash_pair.time, "monotonic", side_effect=[0, 0, 36]):
                with self.assertRaisesRegex(TimeoutError, "did not boot"):
                    flash_pair.verify(targets, b"7.1.0")

    def test_reset_record(self):
        dev = Mock()
        for i in range(12, 17):
            dev.request.return_value = struct.pack("<4s15I", b"UF03", 2, i, *([0]*12), 1)
            self.assertIn("reset=", bridge.fault(dev))
        dev.request.return_value = struct.pack("<4s15I", b"UF03", 2, 12, 1, *([0]*11), 1)
        with self.assertRaises(ValueError):
            bridge.fault(dev)

    def test_fault_snapshot(self):
        dev = Mock()
        dev.request.return_value = b"UF03" + bytes(60)
        self.assertEqual(bridge.fault(dev), "No fault recorded")
        dev.request.assert_called_once_with(0xc1, 0x3a, length=64)
        dev.request.return_value = b"UF03" + bytes(56) + struct.pack("<I", 4)
        self.assertIn("read failed", bridge.fault(dev))
        fields = [7, 3, 99, 55, 50, 4950, 11, 987, 654, 262144, 123, 700000, 82000, 1, 1]
        for storage, label in enumerate(("saved", "write_error", "throttled"), 1):
            dev.request.return_value = b"UF03" + struct.pack("<15I", *fields[:14], storage)
            msg = bridge.fault(dev)
            for part in (label, "reason=3", "setup=0x37", "ack=0x32", "pending_tcp=262144",
                         "pending_usb=123", "in_done=700000", "reenumeration_requested=1"):
                self.assertIn(part, msg)
        for index, bad in ((1, 5), (1, 9), (3, 256), (4, 256), (9, 262145),
                           (10, 262145), (13, 2), (14, 4), (14, 0)):
            values = fields.copy()
            values[index] = bad
            dev.request.return_value = b"UF03" + struct.pack("<15I", *values)
            with self.assertRaises(ValueError):
                bridge.fault(dev)
        for bad in (bytes(64), b"UF03", b"UF03" + bytes(61)):
            dev.request.return_value = bad
            with self.assertRaises(ValueError):
                bridge.fault(dev)

    def test_network_status_is_read_only_and_omits_the_network_name(self):
        dev = Mock()
        status = bytearray(64)
        status[:10] = bytes([4, 215, 1, 6]) + b"sample"
        status[40:46] = bytes([0, 7, 1, 0, 1, 2])
        dev.request.return_value = bytes(status)
        self.assertEqual(bridge.network_status(dev),
                         "state=wss saved=1 aps=7 error=0 streaming=1 busy=0 holding=1")
        dev.request.assert_called_once_with(0xc1, 0x40, length=64)
        for i, value in [(0, 7), (2, 2), (3, 33), (40, 1), (41, 17), (42, 2),
                         (43, 2), (44, 0), (45, 0), (45, 1), (46, 1)]:
            bad = status.copy()
            bad[i] = value
            dev.request.return_value = bytes(bad)
            with self.assertRaises(ValueError):
                bridge.network_status(dev)
        dev.request.return_value = bytes(63)
        with self.assertRaises(ValueError):
            bridge.network_status(dev)

    def test_read_only_diagnostics(self):
        dev = Mock()
        dev.request.return_value = struct.pack("<16s12I", b"0.4.3", 257, 3, 9, 4, *range(8))
        self.assertEqual(bridge.diagnostics(dev),
                         "firmware=0.4.3 links=257 expired=3 usb_full=9 tcp_wait=4 peak=0 in_done=1 tx=2 rx=3 wifi_lost=4 reason=5 rssi=6 sessions=7")
        dev.request.assert_called_once_with(0xc1, 0x34, length=64)
        for bad in (bytes(31), bytes(32), b"x" * 32):
            dev.request.return_value = bad
            with self.assertRaises(ValueError):
                bridge.diagnostics(dev)

    def test_failed_session_reports_last_reason(self):
        dev = object.__new__(bridge.Device)
        dev._owner = bytes(32)
        dev.request = Mock(return_value=dev._owner + bytes([6, 11]))
        with self.assertRaisesRegex(OSError, "phase=6 last_reason=11"):
            dev.state()
        dev.request.return_value = bytes(33)
        with self.assertRaisesRegex(OSError, "Short session status"):
            dev.state()
        for status in (bytes([8, 0]), bytes([5, 12])):
            dev.request.return_value = dev._owner + status
            with self.assertRaisesRegex(OSError, "Invalid session status"):
                dev.state()

    def test_firmware_label_is_display_only(self):
        dev = Mock()
        for raw, label in [(b"9.9.9", "9.9.9"), (b"dev\0rest", "dev"),
                           (b"", "unknown"), (b"x\n\xff", "x??")]:
            dev.request.return_value = raw.ljust(64, b"\0")
            self.assertTrue(bridge.diagnostics(dev).startswith("firmware=" + label + " "))

    def test_initiator_requires_matching_done_even_if_tcp_ended(self):
        dev = object.__new__(bridge.Device)
        dev.write = Mock()
        dev.request = Mock(return_value=bytes(32) + bytes([0, 5]))
        nonce = bytes(range(16))
        with patch.object(bridge.secrets, "token_bytes", return_value=nonce):
            dev.read = io.BytesIO(bridge.frame(b"DONE" + nonce)).read
            dev.confirm_response()
            dev.write.assert_called_once_with(bridge.frame(b"ACK" + nonce))
            for data in (b"", bridge.frame(b"DONE" + nonce[::-1])):
                dev.read = io.BytesIO(data).read
                with self.assertRaises((OSError, ValueError)):
                    dev.confirm_response()
        dev.request.assert_not_called()

    def test_close_requires_receipt_and_observed_peer_close(self):
        dev = object.__new__(bridge.Device)
        dev._owner = bytes(range(32))
        dev.write = Mock()
        nonce = bytes(range(16))
        dev.read = io.BytesIO(bridge.frame(b"ACK" + nonce)).read
        dev.request = Mock(side_effect=[dev._owner + bytes([5, 5]), bytes(32) + bytes([0, 5])])
        dev.reply(b"ok")
        dev.write.assert_called_with(bridge.frame(b"DONE" + nonce))
        for state in (dev._owner + bytes([0, 3]), bytes(33), bytes(32) + bytes([5, 5]),
                      bytes(32) + bytes([0, 11])):
            dev.request = Mock(return_value=state)
            with self.assertRaises(OSError):
                dev.wait_peer_close()
        dev.request = Mock(return_value=dev._owner + bytes([5, 5]))
        with self.assertRaises(TimeoutError):
            dev.wait_peer_close(0.01)
        dev.request = Mock(side_effect=OSError("detached"))
        with self.assertRaisesRegex(OSError, "detached"):
            dev.wait_peer_close()
        dev.read = io.BytesIO(bridge.frame(b"wrong")).read
        with self.assertRaises(OSError):
            dev.reply(b"ok")

    def test_result_is_printed_after_release(self):
        for cmd in (["recv"], ["bench", "1"]):
            dev = Mock()
            dev.request.return_value = bytes([3, 1, 1, 0]) + bytes(22)
            dev.read = io.BytesIO(bridge.frame(b"x")).read
            with patch.object(bridge, "paths", return_value=["mock"]), patch.object(
                    bridge, "Device", return_value=dev), patch("sys.argv", ["bridge", *cmd]), \
                    patch("os.urandom", return_value=b"x"), patch("builtins.print") as output:
                output.side_effect = lambda _: dev.close.assert_called_once()
                bridge.main()
                output.assert_called_once()

    def test_open_busy_and_invalid_status(self):
        sharing = OSError()
        sharing.winerror = 32
        with patch.object(bridge, "paths", return_value=["mock"]), patch(
                "sys.argv", ["bridge", "recv"]):
            for error in (OSError(bridge.errno.EBUSY, "busy"), sharing):
                with patch.object(bridge, "Device", side_effect=error):
                    with self.assertRaisesRegex(OSError, "USB interface is busy"):
                        bridge.main()
            with patch.object(bridge, "Device", side_effect=PermissionError()):
                with self.assertRaises(PermissionError):
                    bridge.main()
            for flags in ((2, 1, 0), (0, 2, 0), (0, 1, 2), (0, 0, 1)):
                status = bytes([3, *flags]) + bytes(22)
                dev = Mock()
                dev.request.return_value = bytes(status)
                with patch.object(bridge, "Device", return_value=dev):
                    with self.assertRaisesRegex(ValueError, "Invalid wireless bridge status"):
                        bridge.main()
                dev.claim.assert_not_called()
                dev.close.assert_called_once()

    def test_status_length_before_claim(self):
        for n in (0, 3, 4, 25, 27):
            dev = Mock()
            dev.request.return_value = (bytes([3, 1, 1, 0]) + bytes(23))[:n]
            with self.subTest(length=n), patch.object(bridge, "paths", return_value=["mock"]), patch.object(
                    bridge, "Device", return_value=dev), patch("sys.argv", ["bridge", "recv"]):
                with self.assertRaisesRegex(OSError, "status length"):
                    bridge.main()
            dev.claim.assert_not_called()
            dev.close.assert_called_once()

    def test_busy_bridge_does_not_assume_owner(self):
        dev = Mock()
        dev.request.return_value = bytes([3, 0, 1, 1]) + bytes(22)
        with patch.object(bridge, "paths", return_value=["mock"]), patch.object(
                bridge, "Device", return_value=dev), patch("sys.argv", ["bridge", "recv"]):
            with self.assertRaisesRegex(OSError, "Wireless bridge is busy"):
                bridge.main()
        dev.claim.assert_not_called()
        dev.close.assert_called_once()

    def test_echo_timeout_aborts_claim(self):
        dev = Mock()
        dev.request.return_value = bytes([3, 1, 1, 0]) + bytes(22)
        dev.read = io.BytesIO(bridge.frame(b"echo")).read
        dev.reply.side_effect = TimeoutError()
        with patch.object(bridge, "paths", return_value=["mock"]), patch.object(
                bridge, "Device", return_value=dev), patch("sys.argv", ["bridge", "echo"]):
            with self.assertRaises(TimeoutError):
                bridge.main()
        dev.release.assert_called_once_with(abort=True)
        dev.close.assert_called_once()

    def test_keep_failure_owns_transfer_outcome(self):
        for op in ("write", "read"):
            dev = object.__new__(bridge.Device)
            dev.fd, dev.usb, dev._owner = 1, None, bytes(32)
            stop = Mock()
            stop.wait.return_value = False
            dev.command = Mock(side_effect=[OSError("control timeout"), None])

            def interrupted(*args):
                dev._renew(stop)
                raise TimeoutError("bulk timeout")

            dev._linux_bulk = Mock(side_effect=interrupted)
            with self.assertRaisesRegex(OSError, "KEEP failed: control timeout"):
                getattr(dev, op)(b"x" if op == "write" else 1)
            with self.assertRaisesRegex(OSError, "KEEP failed"):
                dev.write(b"next")
            dev._linux_bulk.assert_called_once()
            dev.release()
            self.assertEqual([call[0][0] for call in dev.command.call_args_list], [0x32, 0x38])

    def test_sync_window_boundary(self):
        gen, nonce = bytes(range(16)), b"n" * 16
        marker = b"S3RX" + gen + nonce
        for prefix in (0, 2048, 8192, 8193, None):
            with self.subTest(prefix=prefix):
                dev = object.__new__(bridge.Device)
                dev.fd = dev.usb = None
                dev.command = Mock()
                dev.request = Mock(side_effect=AssertionError("Unexpected control request"))
                dev.state = Mock(side_effect=[2, 5])
                dev.write = Mock()
                data = bytes(8228) if prefix is None else bytes(prefix) + marker + b"tail"
                stream = io.BytesIO(data)

                def read_exact(n):
                    chunk = stream.read(n)
                    self.assertEqual(len(chunk), n, "read beyond sync window")
                    return chunk

                dev.read = read_exact
                with patch.object(bridge.secrets, "token_bytes", return_value=nonce):
                    if prefix is None or prefix > 8192:
                        with self.assertRaisesRegex(OSError, "Stale USB stream"):
                            dev.claim(gen)
                        self.assertEqual(stream.tell(), 8228)
                    else:
                        dev.claim(gen)
                        dev.release()
                        self.assertEqual(stream.read(), b"tail")

    def test_session_claim_and_release(self):
        dev = object.__new__(bridge.Device)
        dev.fd = 1
        dev.usb = None
        seen = []
        gen = bytes(range(16))
        dev.write = Mock()
        dev.read = lambda n: b"S3RX" + dev._owner

        def fake_request(kind, op, value=0, length=0, payload=None):
            self.assertIsNone(payload)
            seen.append((kind, op, value, length))
            if op == 0x37:
                return gen + dev._owner[16:] + bytes([5 if seen[-2][1]==0x35 else 2, 0])
            return b""

        dev._request_unlocked = fake_request
        dev.claim(gen)
        dev.write.assert_called_once_with(b"S3TX" + dev._owner)
        dev.release()
        self.assertEqual(seen[0], (0x41, 0x31, 3, 32))
        self.assertNotIn(0x34, [op for _, op, _, _ in seen])
        self.assertEqual(seen[-1], (0x41, 0x33, 0, 32))
        with self.assertRaises(OSError):
            dev.claim(b"\xff" * 16)
        self.assertEqual(seen[-1][1], 0x38)


if __name__ == "__main__":
    print("Offline tests using mock USB devices and simulated maintenance only", flush=True)
    unittest.main()
