"""Exercise the adapter against a local WSL PTY with no radio or paired device."""
import asyncio
import unittest
from unittest.mock import patch

import kali_bt as adapter


# Only the transport boundary is replaced. A real Bash owns the PTY. It has
# no prompt, and Active can arrive before the shell prints its first byte.
PTY = r"""
import os, pty, select, sys

if sys.argv[1] == 'pin':
    assert sys.stdin.buffer.read(6) == b'001234'
child, master = pty.fork()
if child == 0:
    os.environ.update(PS1='', HISTFILE='/dev/null', TERM='xterm')
    os.execv('/bin/bash', ['bash', '--noprofile', '--norc', '-i'])
print('[SESSION3] {"phase":"Connecting","end":null}', file=sys.stderr)
print('[SESSION3] {"phase":"Active","end":null}', file=sys.stderr)
while True:
    for fd in select.select([0, master], [], [])[0]:
        try:
            data = os.read(fd, 4096)
        except OSError:
            sys.exit(0)
        if not data:
            sys.exit(0)
        os.write(1 if fd == master else master, data)
"""


class TerminalTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        original = asyncio.create_subprocess_exec
        self.calls = []

        async def spawn(client, *args, **kwargs):
            self.assertEqual(client, str(adapter.CLIENT))
            self.assertIn(args, [("--terminal",), ("--terminal", "--pin-stdin")])
            self.calls.append(args)
            return await original("wsl.exe", "-d", "Ubuntu", "--", "python3",
                                  "-u", "-c", PTY, "pin" if len(args) == 2 else "auto", **kwargs)

        self.enterContext(patch("asyncio.create_subprocess_exec", spawn))
        self.enterContext(patch.object(adapter, "terminal", adapter.Terminal()))
        self.addAsyncCleanup(adapter.terminal.close)

    async def test_terminal_roundtrip(self):
        for pin in ("", "001234"):
            self.assertTrue((await adapter.kali_connect(pin))["connected"])
            with self.assertRaises(ValueError):
                await adapter.kali_connect()
            result = await adapter.kali_run("printf '中文 '; printf 'stderr' >&2; exit 7")
            self.assertEqual(result, {"output": "中文 stderr", "exit_code": 7})
            self.assertEqual((await adapter.kali_run("printf ok"))["output"], "ok")
            with self.assertRaises(ValueError):
                await adapter.kali_run("first\nsecond")
            worker = adapter.terminal.worker
            self.assertFalse((await adapter.kali_disconnect())["connected"])
            self.assertEqual(worker.returncode, 0)
        self.assertEqual(self.calls, [("--terminal",), ("--terminal", "--pin-stdin")])

    async def test_command_limits_and_reconnect(self):
        await adapter.kali_connect()
        result = await adapter.kali_run("printf '%065536d' 0")
        self.assertEqual(result["output"], "0" * 65536)
        with self.assertRaisesRegex(ConnectionError, "64 KiB"):
            await adapter.kali_run("printf '%065537d' 0")
        self.assertFalse((await adapter.kali_status())["connected"])
        await adapter.kali_connect()
        with self.assertRaisesRegex(ConnectionError, "超时"):
            await adapter.kali_run("sleep 2; printf late", timeout=1)
        self.assertFalse((await adapter.kali_status())["connected"])
        await adapter.kali_connect()
        self.assertEqual((await adapter.kali_run("printf clean"))["output"], "clean")


if __name__ == "__main__":
    unittest.main()
