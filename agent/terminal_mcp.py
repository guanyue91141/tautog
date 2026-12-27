"""Local stdio MCP adapter for the desktop terminal client."""
import json
import asyncio
import re
import secrets
import shlex
import subprocess
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Annotated

import anyio
from mcp.server.fastmcp import FastMCP
from mcp.server.fastmcp.exceptions import ToolError
from pydantic import Field

CLIENT = Path(__file__).with_name("bt-ssh.exe")
MAX_OUTPUT = 65536
CLOSE_TIMEOUT = 3.5
# Rust enforces the saved limit separately for transport, authentication
# and PTY confirmation. Leave extra time for USB discovery and sync.
CONNECT_WATCHDOG = 3 * 90 + 30
SHELL_TIMEOUT = 45
END_REASONS = (
    "Stopped", "Peer", "Shell", "Missing", "Transport", "Timeout", "Authentication",
    "Permission", "Protocol", "ShellFailed", "Configuration", "Worker",
)


def event_object(pairs):
    event = dict(pairs)
    if len(event) != len(pairs) or event.keys() != {"id", "phase", "end", "proxy", "message"}:
        raise ValueError("会话事件字段无效")
    return event


async def discard(stream):
    while await stream.read(8192):
        pass


class Terminal:
    def __init__(self):
        self.worker = None
        self.lock = asyncio.Lock()
        self.generation = 0
        # None -> starting -> None must never resurrect a queued request.
        self.epoch = object()
        self.operation = None
        self.stderr_task = None

    @asynccontextmanager
    async def transaction(self):
        # Linearize data operations, but let disconnect invalidate the entire
        # queue synchronously. Never dispatch old work on a reopened client.
        ticket = self.generation
        epoch = self.epoch
        async with self.lock:
            if ticket != self.generation or epoch is not self.epoch:
                raise ConnectionError("终端请求已取消")
            self.operation = asyncio.current_task()
            try:
                yield
            except asyncio.CancelledError as exc:
                if ticket != self.generation:
                    raise ConnectionError("终端请求已取消") from exc
                raise
            finally:
                self.operation = None

    async def disconnect(self):
        self.generation += 1
        if self.operation is not None:
            self.operation.cancel()
        async with self.lock:
            await self.close()

    def connected(self):
        return self.worker is not None and self.worker.returncode is None

    async def close(self):
        try:
            await self._close_worker()
        finally:
            # Also invalidate requests queued during spawn or teardown when
            # no worker was published. Explicit disconnect cancels immediately.
            self.epoch = object()

    async def _close_worker(self):
        p, self.worker = self.worker, None
        if p is None:
            return
        # MCP uses level-triggered cancellation. Complete teardown under the
        # session lock before propagating cancellation or allowing a new open.
        with anyio.CancelScope(shield=True):
            task = asyncio.create_task(self._reap(p))
            cancelled = None
            while not task.done():
                try:
                    await asyncio.shield(task)
                except asyncio.CancelledError as exc:
                    # Native asyncio cancellations can arrive more than once.
                    cancelled = exc
            task.result()
            if cancelled is not None:
                raise cancelled

    async def _reap(self, p):
        # EOF requests the same bounded shutdown used by a terminal client.
        # Drain both pipes even after a command timeout or output overflow.
        p.stdin.close()
        stderr, self.stderr_task = self.stderr_task, None
        readers = asyncio.gather(discard(p.stdout), stderr or discard(p.stderr),
                                 return_exceptions=True)
        try:
            # Process exit and pipe EOF can arrive in either order. A child
            # inheriting an output handle must not hold the MCP lock forever.
            await asyncio.wait_for(asyncio.gather(p.wait(), readers), CLOSE_TIMEOUT)
        except TimeoutError:
            if p.returncode is None:
                try:
                    p.kill()
                except ProcessLookupError:
                    pass
            # CPython's high-level Process exposes no public pipe close API.
            # Release our read handles even if another process owns a writer.
            transport = getattr(p, "_transport", None)
            if transport is not None:
                for fd in (1, 2):
                    pipe = transport.get_pipe_transport(fd)
                    if pipe is not None:
                        pipe.close()
            await asyncio.wait_for(p.wait(), 1)

    async def send(self, data):
        self.worker.stdin.write(data)
        await self.worker.stdin.drain()

    async def connect(self, pin):
        if self.connected():
            raise ValueError("已有连接，请先断开")
        if pin and not re.fullmatch(r"[0-9]{6}", pin):
            raise ValueError("需要六位配对码，保留前导零")
        await self.close()
        # Process creation may already have acquired OS resources when
        # cancellation arrives. Take ownership before delivering cancellation.
        try:
            with anyio.CancelScope(shield=True):
                spawn = asyncio.create_task(asyncio.create_subprocess_exec(
                    str(CLIENT), "--terminal", *(["--pin-stdin"] if pin else []),
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    creationflags=subprocess.CREATE_NO_WINDOW, limit=MAX_OUTPUT,
                ))
                cancelled = None
                while not spawn.done():
                    try:
                        await asyncio.shield(spawn)
                    except asyncio.CancelledError as exc:
                        cancelled = exc
                self.worker = spawn.result()
                self.epoch = object()
                if cancelled is not None:
                    raise cancelled
            try:
                async with asyncio.timeout(CONNECT_WATCHDOG):
                    if pin:
                        await self.send(pin.encode("ascii"))
                    await self.wait_active()
            except TimeoutError as exc:
                raise ConnectionError("客户端连接超时，请检查设备与服务端状态") from exc
            async with asyncio.timeout(SHELL_TIMEOUT):
                # SESSION3 Active is emitted after the encrypted PTY confirmation.
                # A shell may have an empty prompt, so do not wait for a banner.
                self.stderr_task = asyncio.create_task(discard(self.worker.stderr))
                await self.send(
                    b"stty -echo -onlcr && printf '\\036ready\\037' && "
                    b"exec env HISTFILE=/dev/null PS1= "
                    b"/bin/bash --noprofile --norc --noediting\r"
                )
                await self.worker.stdout.readuntil(b"\x1eready\x1f")
                # Confirm the replacement shell is actually accepting commands.
                probe = await self.execute(":", 10)
                if probe["exit_code"] != 0:
                    raise ConnectionError("远端 Bash 初始化失败")
        except BaseException:
            await self.close()
            raise

    async def wait_active(self):
        try:
            while True:
                message = await self.worker.stderr.readline()
                if not message:
                    raise ConnectionError("连接已结束")
                if message.startswith("错误：".encode()):
                    raise ConnectionError(message.decode(errors="replace").strip())
                if message.startswith(b"[SESSION3] "):
                    event = json.loads(message.split(b" ", 1)[1], object_pairs_hook=event_object)
                    if (not isinstance(event, dict)
                            or type(event["id"]) is not int or not 0 <= event["id"] < 2**64
                            or event["phase"] not in ("Connecting", "Authenticating", "Active", "Closing")
                            or not isinstance(event["message"], str)
                            or (event["proxy"] is not None and type(event["proxy"]) is not bool)):
                        raise ValueError
                    if event["phase"] == "Closing":
                        if event["end"] not in END_REASONS:
                            raise ValueError
                        raise ConnectionError(event["message"] or "终端已断开")
                    if event["end"] is not None:
                        raise ValueError
                    if event["phase"] == "Active":
                        return
        except ValueError as exc:
            raise ConnectionError("客户端会话状态无效或过长，请检查客户端版本") from exc

    async def execute(self, command, timeout):
        if not self.connected():
            raise ConnectionError("未连接，请先调用 terminal_connect")
        if type(timeout) is not int or not 1 <= timeout <= 45:
            raise ValueError("超时范围为 1 到 45 秒")
        if not command.strip() or any(ord(c) < 32 or ord(c) == 127 for c in command):
            raise ValueError("请输入单行命令")
        token = secrets.token_hex(12)
        # Background children can outlive bash -c. Keep this command's pipe
        # open until every writer finishes, within the same command timeout.
        line = (
            f"printf '\\036{token}\\037'; /bin/bash -c {shlex.quote(command)} </dev/null 2>&1 | /bin/cat; "
            f"printf '\\036{token}:%d\\037' \"${{PIPESTATUS[0]}}\"\r"
        ).encode()
        if len(line) > 4000:
            raise ValueError("命令超出终端单行长度限制")
        try:
            async with asyncio.timeout(timeout):
                await self.send(line)
                await self.worker.stdout.readuntil(b"\x1e" + token.encode() + b"\x1f")
                data = await self.worker.stdout.readuntil(b"\x1e" + token.encode() + b":")
                status = await self.worker.stdout.readuntil(b"\x1f")
                return {"output": data[:-(len(token) + 2)].decode(errors="replace"),
                        "exit_code": int(status[:-1])}
        except BaseException:
            # Never let late output from an interrupted command reach the next call.
            await self.close()
            raise


terminal = Terminal()


@asynccontextmanager
async def lifespan(_):
    try:
        yield {}
    finally:
        await terminal.disconnect()


class TerminalServer(FastMCP):
    async def list_tools(self):
        tools = await super().list_tools()
        for tool in tools:
            tool.inputSchema["additionalProperties"] = False
        return tools

    async def call_tool(self, name, arguments):
        # FastMCP disables protocol-side JSON Schema validation. Enforce the
        # advertised keys here, before argument conversion or session changes.
        if not isinstance(arguments, dict):
            raise ToolError("工具参数必须是对象")
        for tool in await self.list_tools():
            if tool.name == name:
                if arguments.keys() - tool.inputSchema["properties"].keys():
                    raise ToolError("未知参数，请按当前工具定义调用")
                return await super().call_tool(name, arguments)
        raise ToolError("未知工具")


app = TerminalServer("tautog", lifespan=lifespan, log_level="WARNING")


@app.tool()
async def terminal_status() -> dict:
    """查看当前 MCP 终端会话是否已连接。"""
    async with terminal.lock:
        return {"connected": terminal.connected()}


@app.tool()
async def terminal_connect(pin: str = "") -> dict:
    """按上位机已保存的设备设置连接远端 Bash。通常无需参数。仅未记住固定码时传入六位 pin，保留前导零。"""
    async with terminal.transaction():
        try:
            await terminal.connect(pin)
        except asyncio.LimitOverrunError as e:
            raise ConnectionError("远端登录输出超过 64 KiB，连接已关闭") from e
        except (TimeoutError, asyncio.IncompleteReadError) as e:
            raise ConnectionError("终端未就绪，请检查服务端是否选择 Bash 并开启监听") from e
        return {"connected": True}


@app.tool()
async def terminal_run(
    command: str, timeout: Annotated[int, Field(strict=True, ge=1, le=45)] = 20,
) -> dict:
    """在远端终端以当前账户运行单行非交互 Bash 命令。每次独立，返回合并输出和退出码。超时或输出超过 64 KiB 时断开。"""
    async with terminal.transaction():
        try:
            return await terminal.execute(command, timeout)
        except TimeoutError as e:
            raise ConnectionError("命令超时，连接已关闭") from e
        except asyncio.LimitOverrunError as e:
            raise ConnectionError("输出超过 64 KiB，连接已关闭") from e
        except asyncio.IncompleteReadError as e:
            raise ConnectionError("远端终端已断开") from e


@app.tool()
async def terminal_disconnect() -> dict:
    """取消正在执行及排队的终端请求，关闭当前会话。下次连接时重新读取上位机的设置。"""
    await terminal.disconnect()
    return {"connected": False}


if __name__ == "__main__":
    app.run(transport="stdio")
