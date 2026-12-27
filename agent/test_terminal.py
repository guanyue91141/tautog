"""Exercise the adapter against a local WSL PTY with no radio or paired device."""
import asyncio
import sys
import time
import unittest
from unittest.mock import patch

import anyio
from mcp.server.fastmcp.exceptions import ToolError
import terminal_mcp as adapter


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
print('[SESSION3] {"id":0,"phase":"Connecting","end":null,"proxy":null,"message":""}', file=sys.stderr)
print('[SESSION3] {"id":0,"phase":"Active","end":null,"proxy":null,"message":""}', file=sys.stderr)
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

    async def test_disconnect_preempts_running_and_queued_requests(self):
        await adapter.terminal_connect()
        worker = adapter.terminal.worker
        started = asyncio.Event()
        send = adapter.terminal.send

        async def observed(data):
            await send(data)
            started.set()

        with patch.object(adapter.terminal, "send", observed):
            active = asyncio.create_task(adapter.terminal_run("sleep 10", 30))
            await asyncio.wait_for(started.wait(), 2)
            queued = asyncio.create_task(adapter.terminal_run("printf old"))
            await asyncio.sleep(0)
            await asyncio.wait_for(adapter.terminal_disconnect(), 6)
            for task in (active, queued):
                with self.assertRaisesRegex(ConnectionError, "取消"):
                    await task
        self.assertIsNotNone(worker.returncode)
        await adapter.terminal_connect()
        self.assertEqual((await adapter.terminal_run("printf new"))["output"], "new")

    async def test_timeout_invalidates_old_worker_queue(self):
        await adapter.terminal_connect()
        started = asyncio.Event()
        send = adapter.terminal.send

        async def observed(data):
            await send(data)
            started.set()

        with patch.object(adapter.terminal, "send", observed):
            active = asyncio.create_task(adapter.terminal_run("sleep 3", 1))
            await asyncio.wait_for(started.wait(), 2)
            reconnect = asyncio.create_task(adapter.terminal_connect())
            queued = asyncio.create_task(adapter.terminal_run("printf old_command"))
            with self.assertRaisesRegex(ConnectionError, "超时"):
                await active
            for task in (reconnect, queued):
                with self.assertRaisesRegex(ConnectionError, "取消"):
                    await task
        self.assertEqual(self.calls, [("--terminal",)])
        await adapter.terminal_connect()
        self.assertEqual((await adapter.terminal_run("printf new"))["output"], "new")

    async def test_failed_attempt_invalidates_early_and_late_connect(self):
        for before_spawn in (True, False):
            with self.subTest(before_spawn=before_spawn):
                started, fail = asyncio.Event(), asyncio.Event()
                spawn = asyncio.create_subprocess_exec

                async def delayed(*args, **kwargs):
                    if before_spawn:
                        started.set()
                        await fail.wait()
                    return await spawn(*args, **kwargs)

                async def fail_setup():
                    started.set()
                    await fail.wait()
                    raise ConnectionError("setup failed")

                self.calls.clear()
                with patch("asyncio.create_subprocess_exec", delayed), patch.object(
                        adapter.terminal, "wait_active", fail_setup):
                    first = asyncio.create_task(adapter.terminal_connect())
                    await asyncio.wait_for(started.wait(), 20)
                    queued = asyncio.create_task(adapter.terminal_connect())
                    await asyncio.sleep(0)
                    fail.set()
                    errors = await asyncio.gather(first, queued, return_exceptions=True)
                self.assertEqual(self.calls, [("--terminal",)])
                self.assertIn("setup failed", str(errors[0]))
                self.assertIn("取消", str(errors[1]))
                self.assertFalse(adapter.terminal.connected())

    async def test_spawn_error_cancels_queued_connect(self):
        started, fail = asyncio.Event(), asyncio.Event()

        async def missing(*args, **kwargs):
            started.set()
            await fail.wait()
            raise FileNotFoundError("missing client")

        with patch("asyncio.create_subprocess_exec", side_effect=missing) as spawn:
            first = asyncio.create_task(adapter.terminal_connect())
            await asyncio.wait_for(started.wait(), 5)
            queued = asyncio.create_task(adapter.terminal_connect())
            await asyncio.sleep(0)
            fail.set()
            errors = await asyncio.gather(first, queued, return_exceptions=True)
        spawn.assert_awaited_once()
        self.assertIsInstance(errors[0], FileNotFoundError)
        self.assertIn("取消", str(errors[1]))
        self.assertFalse(adapter.terminal.connected())

    async def test_disconnect_during_process_creation(self):
        started = asyncio.Event()
        created = []
        original = asyncio.create_subprocess_exec

        async def delayed(*args, **kwargs):
            worker = await original(*args, **kwargs)
            created.append(worker)
            started.set()
            await asyncio.sleep(.1)
            return worker

        with patch("asyncio.create_subprocess_exec", delayed):
            connecting = asyncio.create_task(adapter.terminal_connect())
            await asyncio.wait_for(started.wait(), 20)
            await adapter.terminal_disconnect()
            with self.assertRaisesRegex(ConnectionError, "取消"):
                await connecting
        self.assertIsNotNone(created[0].returncode)

    async def test_terminal_roundtrip(self):
        for pin in ("", "001234"):
            self.assertTrue((await adapter.terminal_connect(pin))["connected"])
            with self.assertRaises(ValueError):
                await adapter.terminal_connect()
            result = await adapter.terminal_run("printf '中文 '; printf 'stderr' >&2; exit 7")
            self.assertEqual(result, {"output": "中文 stderr", "exit_code": 7})
            self.assertEqual((await adapter.terminal_run("printf ok"))["output"], "ok")
            with self.assertRaises(ValueError):
                await adapter.terminal_run("first\nsecond")
            for invalid in ("x" * 4001, "a\tb", "a\rb", "a\x7fb"):
                with self.assertRaises(ValueError):
                    await adapter.terminal_run(invalid)
            worker = adapter.terminal.worker
            self.assertFalse((await adapter.terminal_disconnect())["connected"])
            self.assertEqual(worker.returncode, 0)
        self.assertEqual(self.calls, [("--terminal",), ("--terminal", "--pin-stdin")])

    async def test_background_output_belongs_to_its_command(self):
        await adapter.terminal_connect()
        result = await adapter.terminal_run(
            "(sleep 0.15; printf ' late' >&2) & printf first; exit 17"
        )
        self.assertEqual(result, {"output": "first late", "exit_code": 17})
        self.assertEqual((await adapter.terminal_run("printf next"))["output"], "next")

    async def test_tool_rejects_non_integer_timeout_before_execution(self):
        await adapter.terminal_connect()
        for invalid in (True, False, "1", 1.0, 0, 46):
            with self.subTest(value=invalid), self.assertRaisesRegex(ToolError, "timeout"):
                await adapter.app.call_tool("terminal_run", {"command": "printf bad", "timeout": invalid})
        self.assertEqual((await adapter.terminal_run("printf ok", 1))["output"], "ok")

    async def test_unknown_fields_rejected_before_dispatch(self):
        tools = {tool.name: tool.inputSchema for tool in await adapter.app.list_tools()}
        self.assertEqual(len(tools), 4)
        for name, schema in tools.items():
            self.assertIs(schema["additionalProperties"], False)
            args = {"command": "pwd", "timeout_sec": 1} if name == "terminal_run" else {"device": "missing"}
            with self.subTest(name=name), self.assertRaisesRegex(ToolError, "未知参数"):
                await adapter.app.call_tool(name, args)
        self.assertEqual(self.calls, [])

    async def test_connection_and_shell_have_separate_deadlines(self):
        terminal = adapter.terminal
        original = terminal.wait_active
        async def delayed():
            await original()
            await asyncio.sleep(0.15)
        with patch("asyncio.timeout", wraps=asyncio.timeout) as deadlines:
            await adapter.terminal_connect()
            self.assertGreater(adapter.CONNECT_WATCHDOG, 3 * 90)
            self.assertEqual([c.args[0] for c in deadlines.call_args_list[:2]],
                             [adapter.CONNECT_WATCHDOG, adapter.SHELL_TIMEOUT])
        await terminal.close()
        with patch.object(terminal, "wait_active", delayed), patch.object(adapter, "CONNECT_WATCHDOG", 0.05):
            with self.assertRaisesRegex(ConnectionError, "客户端连接超时"):
                await adapter.terminal_connect()
            self.assertFalse(terminal.connected())

    async def test_command_limits_and_reconnect(self):
        await adapter.terminal_connect()
        result = await adapter.terminal_run("printf '%065536d' 0")
        self.assertEqual(result["output"], "0" * 65536)
        with self.assertRaisesRegex(ConnectionError, "64 KiB"):
            await adapter.terminal_run("printf '%065537d' 0")
        self.assertFalse((await adapter.terminal_status())["connected"])
        await adapter.terminal_connect()
        with self.assertRaisesRegex(ConnectionError, "超时"):
            await adapter.terminal_run("sleep 2; printf late", timeout=1)
        self.assertFalse((await adapter.terminal_status())["connected"])
        await adapter.terminal_connect()
        self.assertEqual((await adapter.terminal_run("printf clean"))["output"], "clean")


class CancellationTests(unittest.IsolatedAsyncioTestCase):
    async def test_repeated_disconnect_cancellation_does_not_release_lock_early(self):
        p = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", "import time; time.sleep(2)",
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE)
        terminal = adapter.Terminal()
        terminal.worker = p
        try:
            with patch.object(adapter, "terminal", terminal), patch.object(
                    adapter, "CLOSE_TIMEOUT", 0.20):
                request = asyncio.create_task(adapter.terminal_disconnect())
                while terminal.worker is p:
                    await asyncio.sleep(0)
                for _ in range(3):
                    request.cancel()
                    await asyncio.sleep(0.01)
                    self.assertTrue(terminal.lock.locked())
                with self.assertRaises(asyncio.CancelledError):
                    await request
                self.assertIsNotNone(p.returncode)
                self.assertFalse(terminal.lock.locked())
        finally:
            if p.returncode is None:
                p.kill()
                await p.wait()

    async def test_exit_without_pipe_eof_does_not_hold_lock(self):
        terminal = adapter.Terminal()
        # The worker exits first. Its short-lived child keeps both pipe
        # writers open, without depending on real hardware or other services.
        script = """
import subprocess, sys
child = subprocess.Popen(
    [sys.executable, "-I", "-c", "import time; time.sleep(1.5)"],
    stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=sys.stderr)
print("ready", flush=True)
"""
        p = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", script, stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        self.assertEqual((await p.stdout.readline()).strip(), b"ready")
        async with asyncio.timeout(1):
            while p.returncode is None:
                await asyncio.sleep(0.01)
        self.assertFalse(p.stdout.at_eof() or p.stderr.at_eof())
        terminal.worker = p
        start = time.monotonic()
        with patch.object(adapter, "CLOSE_TIMEOUT", 0.1):
            await asyncio.wait_for(terminal.close(), 1)
        self.assertLess(time.monotonic() - start, 1)
        self.assertEqual(p.returncode, 0)
        self.assertFalse(terminal.connected())

    async def test_bad_startup_output_closes_the_worker(self):
        original = asyncio.create_subprocess_exec
        cases = [
            ("""print('[SESSION3] {"phase":"Active","end":null}',file=sys.stderr)""", "会话状态"),
            ("""print('[SESSION3] {"id":0,"phase":"Closing","end":"Transport","proxy":null,"message":"连接中断"}',file=sys.stderr)""",
             "连接中断"),
            ("""print('[SESSION3] {"id":0,"phase":"Closing","end":"Transport","proxy":null,"message":123}',file=sys.stderr)""",
             "会话状态"),
            ("""print('[SESSION3] {"id":0,"phase":"Closing","phase":"Active","end":null,"proxy":null,"message":""}',file=sys.stderr)""",
             "会话状态"),
            ("""print('[SESSION3] {"id":0,"phase":"Active","end":null,"proxy":null,"message":"","extra":0}',file=sys.stderr)""",
             "会话状态"),
            ("""print('[SESSION3] {"id":0,"phase":"Closing","end":"Unknown","proxy":null,"message":""}',file=sys.stderr)""",
             "会话状态"),
            ("print('[SESSION3] {bad',file=sys.stderr)", "会话状态"),
            ("print('x'*70000,file=sys.stderr)", "会话状态"),
            ("""print('[SESSION3] {"id":0,"phase":"Active","end":null,"proxy":null,"message":""}',file=sys.stderr)
print('x'*70000)""", "登录输出"),
        ]
        for code, reason in cases:
            async def spawn(*args, **kwargs):
                return await original(sys.executable, "-I", "-X", "utf8", "-u", "-c",
                                      "import sys,time\n" + code + "\nsys.stdin.read()", **kwargs)

            with patch("asyncio.create_subprocess_exec", spawn), patch.object(
                    adapter, "terminal", adapter.Terminal()):
                with self.assertRaisesRegex(ConnectionError, reason):
                    await adapter.terminal_connect()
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
