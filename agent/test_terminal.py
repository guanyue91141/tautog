"""Local desktop protocol, lifecycle and strict tool tests. No hardware."""
import asyncio
import hmac
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import terminal_mcp as m


class TestIdentity(unittest.TestCase):
    def test_restarted_stdio_identity_is_scoped_by_host(self):
        def launch(token):
            return subprocess.check_output(
                [sys.executable, "-B", "-c",
                 "import os, hashlib, terminal_mcp as m; "
                 "assert 'TAUTOG_AGENT_TOKEN' not in os.environ; "
                 "print(hashlib.sha256(m.terminal._agent).hexdigest())"],
                cwd=Path(__file__).parent, env=dict(os.environ, TAUTOG_AGENT_TOKEN=token),
            )
        first = launch("ab" * 32)
        self.assertEqual(first, launch("ab" * 32))
        self.assertNotEqual(first, launch("cd" * 32))

    def test_invalid_token_is_rejected(self):
        for bad in ("", "0" * 64, "agent-name"):
            with patch.dict(os.environ, TAUTOG_AGENT_TOKEN=bad), self.assertRaises(ValueError):
                m.agent_identity()


class TestDesktop(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.path = Path(self.temp.name) / "endpoint.json"
        self.key = bytes(range(32))
        self.messages = []
        self.run = asyncio.Event()
        self.done = asyncio.Event()
        self.half_closed = asyncio.Event()
        self.release = asyncio.Event()
        self.mode = "ok"
        self.host = await asyncio.start_server(self.peer, "127.0.0.1", 0)
        self.path.write_text(json.dumps(dict(version=3, key=list(self.key),
                                            port=self.host.sockets[0].getsockname()[1])))
        self.term = m.Terminal()
        for mock in [patch.object(m, "terminal", self.term),
                     patch.object(m, "endpoint", return_value=self.path),
                     patch.object(m.subprocess, "Popen", side_effect=AssertionError("unexpected launch"))]:
            mock.start()
            self.addCleanup(mock.stop)

    async def asyncTearDown(self):
        await self.term.disconnect()
        self.host.close()
        await self.host.wait_closed()
        self.temp.cleanup()

    async def peer(self, r, w):
        try:
            challenge = await r.readexactly(32) + bytes(range(32))
            w.write(challenge[32:] + hmac.digest(self.key, b"\1" + challenge, "sha256"))
            code = await r.read(32)
            if not code:
                return
            self.assertEqual(code, hmac.digest(self.key, b"\2" + challenge, "sha256"))
            while line := await r.readline():
                obj = json.loads(line)
                self.messages.append(obj)
                if obj["op"] == "Status":
                    self.messages.pop()
                    if self.mode == "stale":
                        w.write(b'{"error":"expired"}\n')
                        await w.drain()
                        await r.read()
                        self.half_closed.set()
                        await self.release.wait()
                        return
                    reply = {"ok": {"connected": True}}
                elif obj["op"] == "Join":
                    reply = {"error": "拒绝"} if self.mode == "deny" else {"ok": {"connected": True}}
                else:
                    self.run.set()
                    if self.mode == "hold":
                        await r.read()
                        self.half_closed.set()
                        await self.release.wait()
                        return
                    if self.mode == "wait":
                        await r.read()
                        await asyncio.sleep(.08)
                        return
                    result = {"exit_code": 7, "output": "中文"}
                    if self.mode == "bad":
                        result["exit_code"] = True
                    if self.mode == "huge":
                        result["output"] = "x" * 65537
                    reply = {"ok": result}
                w.write(json.dumps(reply).encode() + b"\n")
                await w.drain()
        finally:
            w.close()
            self.done.set()

    async def test_identity_survives_reconnect_but_is_private_to_adapter(self):
        for _ in range(2):
            self.assertEqual(await m.terminal_connect(), {"connected": True})
            await m.terminal_disconnect()
        first, second = [msg["agent"] for msg in self.messages]
        self.assertEqual(first, second)
        self.assertEqual(len(first), 32)
        self.assertNotEqual(first, list(m.Terminal()._agent))
        with self.assertRaises(m.ToolError):
            await m.app.call_tool("terminal_connect", {"agent": first})

    async def test_join_run_leave(self):
        await m.terminal_connect("012345")
        await m.terminal_connect()
        self.assertTrue((await m.terminal_status())["connected"])
        self.assertEqual(await m.terminal_run("pwd"), {"output": "中文", "exit_code": 7})
        self.assertIs(type(self.messages[1].pop("deadline_ms")), int)
        self.assertEqual(self.messages, [{"op": "Join", "pin": "012345", "agent": list(self.term._agent)},
                                        {"op": "Run", "command": "pwd"}])
        await m.terminal_disconnect()
        await asyncio.wait_for(self.done.wait(), 2)
        self.assertFalse(self.term.connected())

    async def test_disconnect_during_stale_status_never_rejoins(self):
        await m.terminal_connect()
        self.mode = "stale"
        retry = asyncio.create_task(m.terminal_connect())
        await asyncio.wait_for(self.half_closed.wait(), 2)
        leave = asyncio.create_task(m.terminal_disconnect())
        await asyncio.sleep(0)
        self.release.set()
        await asyncio.wait_for(leave, 2)
        with self.assertRaisesRegex(ConnectionError, "取消"):
            await retry
        self.assertEqual(self.messages, [{"op": "Join", "pin": "", "agent": list(self.term._agent)}])
        self.assertFalse(self.term.connected())
        self.mode = ""
        await m.terminal_connect()
        self.assertTrue(self.term.connected())

    async def test_invalid_before_contact(self):
        for pin in ("１２３４５６", "123", "abcdef"):
            with self.assertRaises(ValueError):
                await m.terminal_connect(pin)
        self.assertFalse(self.messages)

    async def test_schema(self):
        for args in ({"command": "pwd", "timeout": True}, {"command": "pwd", "timeout": 46},
                     {"command": "pwd", "timeout": "3"}, {"command": "pwd", "legacy": True}):
            with self.assertRaises(m.ToolError):
                await m.app.call_tool("terminal_run", args)

    async def test_refused(self):
        self.mode = "deny"
        with self.assertRaisesRegex(ConnectionError, "拒绝"):
            await m.terminal_connect()
        self.assertFalse(self.term.connected())

    async def test_wrong_peer(self):
        self.key = b"?" * 32
        with self.assertRaisesRegex(ConnectionError, "身份"):
            await m.terminal_connect("012345")
        self.assertFalse(self.messages)

    async def test_validation(self):
        await m.terminal_connect()
        for line in ("x\nx", "x\x1b", "x\r", " ", "a" * 4001):
            with self.assertRaises(ValueError):
                await m.terminal_run(line)
        self.assertEqual(len(self.messages), 1)

    async def test_result_errors(self):
        for mode in ("bad", "huge"):
            self.mode = mode
            await m.terminal_connect()
            with self.assertRaises(ConnectionError):
                await m.terminal_run("pwd")
            self.assertFalse(self.term.connected())

    async def test_cancel_invalidates_queued_work(self):
        self.mode = "wait"
        await m.terminal_connect()
        first = asyncio.create_task(m.terminal_run("pwd"))
        await asyncio.wait_for(self.run.wait(), 2)
        second = asyncio.create_task(m.terminal_run("date"))
        await asyncio.sleep(0)
        await m.terminal_disconnect()
        self.assertTrue(self.done.is_set())
        for task in (first, second):
            with self.assertRaises(ConnectionError):
                await task
        self.assertEqual(len(self.messages), 2)
        self.assertFalse(self.term.connected())

    async def test_missing_ack_reaches_disconnect_and_join_can_retry(self):
        self.mode = "wait"
        await m.terminal_connect()
        active = asyncio.create_task(m.terminal_run("pwd"))
        await asyncio.wait_for(self.run.wait(), 2)
        with patch.object(m, "REVOKE_TIMEOUT", .01):
            with self.assertRaisesRegex(ConnectionError, "未收到桌面撤销确认"):
                await m.terminal_disconnect()
            with self.assertRaisesRegex(ConnectionError, "未收到桌面撤销确认"):
                await active
        await asyncio.wait_for(self.done.wait(), 2)
        self.mode = "ok"
        await m.terminal_connect()
        self.assertTrue(self.term.connected())

    async def check_overlapping_revoke(self, outer_timeout):
        self.mode = "hold"
        await m.terminal_connect()
        run = asyncio.create_task(m.terminal_run("pwd", timeout=1 if outer_timeout else 10))
        await asyncio.wait_for(self.run.wait(), 2)
        with patch.object(m, "REVOKE_TIMEOUT", 1.4 if outer_timeout else .3):
            callers = [run, asyncio.create_task(m.terminal_disconnect())]
            await asyncio.wait_for(self.half_closed.wait(), 2)
            if not outer_timeout:
                callers.append(asyncio.create_task(m.terminal_disconnect()))
            try:
                results = await asyncio.gather(*callers, return_exceptions=True)
                for result in results:
                    self.assertIsInstance(result, ConnectionError)
                    self.assertIn("未收到桌面撤销确认", str(result))
            finally:
                self.release.set()
        await asyncio.wait_for(self.done.wait(), 2)
        self.mode = "ok"
        await m.terminal_connect()

    async def test_two_disconnects_during_revoke(self):
        await self.check_overlapping_revoke(False)

    async def test_outer_deadline_during_revoke(self):
        await self.check_overlapping_revoke(True)

    async def test_reset_reaches_both_callers(self):
        self.mode = "wait"
        await m.terminal_connect()
        active = asyncio.create_task(m.terminal_run("pwd"))
        await asyncio.wait_for(self.run.wait(), 2)
        with patch.object(self.term.writer, "write_eof", side_effect=ConnectionResetError()):
            with self.assertRaisesRegex(ConnectionError, "未收到桌面撤销确认"):
                await m.terminal_disconnect()
            with self.assertRaisesRegex(ConnectionError, "未收到桌面撤销确认"):
                await active
        await asyncio.wait_for(self.done.wait(), 2)
        self.mode = "ok"
        await m.terminal_connect()
        self.assertTrue(self.term.connected())

    async def test_deadline_expired_at_dispatch(self):
        await m.terminal_connect()
        with self.assertRaisesRegex(ConnectionError, "命令未发送"):
            await self.term.execute("pwd", 1)
        self.assertTrue(self.term.connected())
        self.assertEqual(len(self.messages), 1)

    async def test_running_timeout_waits_for_detach(self):
        self.mode = "wait"
        await m.terminal_connect()
        with self.assertRaisesRegex(ConnectionError, "可能仍在运行"):
            await m.terminal_run("sleep 10", timeout=1)
        self.assertTrue(self.done.is_set())
        self.assertFalse(self.term.connected())

    async def test_timeout_in_adapter_queue(self):
        self.mode = "wait"
        await m.terminal_connect()
        first = asyncio.create_task(m.terminal_run("pwd"))
        await asyncio.wait_for(self.run.wait(), 2)
        with self.assertRaisesRegex(ConnectionError, "超时"):
            await m.terminal_run("date", timeout=1)
        self.assertEqual(len(self.messages), 2)
        self.assertFalse(first.done())
        await m.terminal_disconnect()
        with self.assertRaises(ConnectionError):
            await first

    async def test_outdated_descriptor(self):
        self.path.write_text('{"version":1}')
        with self.assertRaisesRegex(ConnectionError, "格式"):
            await m.terminal_connect()


if __name__ == "__main__":
    unittest.main()
