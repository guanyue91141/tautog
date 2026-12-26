"""Exercise the adapter against a local WSL PTY with no radio or paired device."""
import asyncio
import sys
import unittest
from unittest.mock import patch

import anyio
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

    async def test_background_output_belongs_to_its_command(self):
        await adapter.kali_connect()
        result = await adapter.kali_run(
            "(sleep 0.15; printf ' late' >&2) & printf first; exit 17"
        )
        self.assertEqual(result, {"output": "first late", "exit_code": 17})
        self.assertEqual((await adapter.kali_run("printf next"))["output"], "next")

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


class CancellationTests(unittest.IsolatedAsyncioTestCase):
    async def test_exit_without_pipe_eof_does_not_hold_lock(self):
        terminal = adapter.Terminal()
        p = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", "pass", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        await p.wait()
        # Simulate a writer inherited by a descendant after the worker exits.
        p.stdout = asyncio.StreamReader()
        terminal.worker = p
        with patch.object(adapter, "CLOSE_TIMEOUT", 0.1):
            await asyncio.wait_for(terminal.close(), 1)
        self.assertFalse(terminal.connected())

    async def test_bad_startup_output_closes_the_worker(self):
        original = asyncio.create_subprocess_exec
        cases = [
            ("print('[SESSION3] {bad',file=sys.stderr)", "会话状态"),
            ("print('x'*70000,file=sys.stderr)", "会话状态"),
            ("""print('[SESSION3] {"phase":"Active","end":null}',file=sys.stderr)
print('x'*70000)""", "登录输出"),
        ]
        for code, reason in cases:
            async def spawn(*args, **kwargs):
                return await original(sys.executable, "-I", "-u", "-c",
                                      "import sys,time\n" + code + "\nsys.stdin.read()", **kwargs)

            with patch("asyncio.create_subprocess_exec", spawn), patch.object(
                    adapter, "terminal", adapter.Terminal()):
                with self.assertRaisesRegex(ConnectionError, reason):
                    await adapter.kali_connect()
                self.assertFalse(adapter.terminal.connected())

    async def test_cancel_connect_reaps_worker_that_ignores_eof(self):
        terminal = adapter.Terminal()
        original = asyncio.create_subprocess_exec
        started = asyncio.Event()
        workers = []

        async def unresponsive(*args, **kwargs):
            p = await original(sys.executable, "-I", "-c", "import time; time.sleep(12)", **kwargs)
            workers.append(p)
            started.set()
            return p

        async def stop_when_ready(scope):
            await started.wait()
            scope.cancel()

        with patch("asyncio.create_subprocess_exec", unresponsive), patch.object(
                adapter, "CLOSE_TIMEOUT", 0.15):
            try:
                with anyio.CancelScope() as scope:
                    stop = asyncio.create_task(stop_when_ready(scope))
                    await terminal.connect("")
                await stop
                self.assertTrue(scope.cancelled_caught)
                self.assertFalse(terminal.connected())
                self.assertIsNotNone(workers[0].returncode)
            finally:
                for p in workers:
                    if p.returncode is None:
                        p.kill()
                        await p.wait()


if __name__ == "__main__":
    unittest.main()
