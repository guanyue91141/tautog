"""Local stdio MCP adapter for the desktop terminal client."""
import json
import asyncio
import re
import secrets
import ctypes
import hmac
import os
import subprocess
import time
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Annotated

from mcp.server.fastmcp import FastMCP
from mcp.server.fastmcp.exceptions import ToolError
from pydantic import Field

CLIENT = Path(__file__).with_name("bt-ssh.exe")
REVOKE_TIMEOUT = 5


def endpoint():
    if os.name == "nt":
        session = ctypes.c_ulong()
        if not ctypes.windll.kernel32.ProcessIdToSessionId(os.getpid(), ctypes.byref(session)):
            raise ctypes.WinError()
        root = Path(os.environ["LOCALAPPDATA"])
        number = session.value
    else:
        root = Path(os.getenv("XDG_CONFIG_HOME", ""))
        if not root.is_absolute():
            root = Path.home() / ".config"
        number = 0
    return root / "tautog" / "ipc" / f"desktop-{number}.json"


def unique(items):
    obj = dict(items)
    if len(obj) != len(items):
        raise ValueError("重复的接口字段")
    return obj


async def attach(path):
    info = json.loads(path.read_bytes(), object_pairs_hook=unique)
    if (type(info) is not dict or info.keys() != {"version", "port", "key"}
            or type(info["version"]) is not int or info["version"] != 3
            or type(info["port"]) is not int or not 0 < info["port"] <= 65535
            or type(info["key"]) is not list or len(info["key"]) != 32
            or not all(type(n) is int and 0 <= n < 256 for n in info["key"])):
        raise ConnectionError("桌面接口格式错误")
    key = bytes(info["key"])
    reader, writer = await asyncio.open_connection("127.0.0.1", info["port"], limit=512 * 1024)
    try:
        nonce = secrets.token_bytes(32)
        writer.write(nonce)
        await writer.drain()
        reply = await asyncio.wait_for(reader.readexactly(64), 4)
        challenge = nonce + reply[:32]
        if not hmac.compare_digest(hmac.digest(key, bytes([1]) + challenge, "sha256"), reply[32:]):
            raise ConnectionError("无法确认本机桌面终端身份，请检查桌面版本和本机端点是否有效")
        writer.write(hmac.digest(key, bytes([2]) + challenge, "sha256"))
        await writer.drain()
        return reader, writer
    except BaseException:
        writer.close()
        raise


def agent_identity():
    # A host that restarts stdio can supply one independent random value
    # per logical agent. Never inherit it in a desktop or terminal child.
    value = os.environ.pop("TAUTOG_AGENT_TOKEN", None)
    if value is None:
        return secrets.token_bytes(32)
    if not re.fullmatch(r"[0-9a-fA-F]{64}", value) or not int(value, 16):
        raise ValueError("TAUTOG_AGENT_TOKEN 需要 32 字节随机数的十六进制编码")
    return hmac.digest(bytes.fromhex(value), b"tautog/desktop/v3/agent", "sha256")


class Terminal:
    def __init__(self):
        # Same adapter, even across disconnect/reconnect. Kept out of tool
        # arguments, results, logs and the desktop endpoint file.
        self._agent = agent_identity()
        self.reader = self.writer = None
        self.joined = False
        self.revocation = None
        self.lock = asyncio.Lock()
        self.generation = 0
        # None -> starting -> None must never resurrect a queued request.
        self.epoch = object()
        self.operation = None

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
                if ticket != self.generation:
                    raise ConnectionError("终端请求已取消")
            except asyncio.CancelledError as exc:
                if ticket != self.generation:
                    raise ConnectionError("终端请求已取消") from exc
                raise
            finally:
                self.operation = None

    async def disconnect(self):
        self.generation += 1
        # close() shields the desktop acknowledgement and defers cancellation.
        if self.operation is not None and not self.operation.cancelling():
            self.operation.cancel()
        async with self.lock:
            await self.close()

    def connected(self):
        return self.joined and not self.reader.at_eof() and self.reader.exception() is None

    async def current(self):
        if not self.connected():
            return False
        try:
            result = await self.request(2, op="Status")
            if result.keys() == {"connected"} and result["connected"] is True:
                return True
        except asyncio.CancelledError:
            await self.close()
            raise
        except (OSError, ValueError):
            pass
        await self.close()
        return False

    @staticmethod
    async def revoke(reader, writer):
        try:
            # A half-close is cancellation, even with an outstanding Run.
            # Only server EOF confirms the desktop dispatch gate has closed.
            if reader.at_eof():
                return
            writer.write_eof()
            async with asyncio.timeout(REVOKE_TIMEOUT):
                while await reader.read(8192):
                    pass
        finally:
            writer.close()

    async def close(self):
        self.epoch = object()
        self.joined = False
        if self.writer is not None:
            self.revocation = asyncio.create_task(self.revoke(self.reader, self.writer))
            self.reader = self.writer = None
        if self.revocation is not None:
            task = self.revocation
            # A second disconnect or the caller's own deadline may race
            # cleanup. Finish observing the same fence before propagating
            # cancellation. Missing confirmation takes precedence.
            deferred = None
            while True:
                try:
                    await asyncio.shield(task)
                    break
                except asyncio.CancelledError as exc:
                    if task.cancelled():
                        raise ConnectionError("未收到桌面撤销确认，请检查共享状态") from exc
                    deferred = exc
                except (OSError, RuntimeError) as exc:
                    raise ConnectionError("未收到桌面撤销确认，请检查共享状态") from exc
            self.revocation = None
            if deferred is not None:
                raise deferred

    async def request(self, seconds, **packet):
        async with asyncio.timeout(seconds + 2):
            self.writer.write(json.dumps(packet, ensure_ascii=False).encode() + b"\n")
            await self.writer.drain()
            raw = await self.reader.readline()
        if not raw or not raw.endswith(b"\n"):
            raise ConnectionError("桌面共享已关闭")
        response = json.loads(raw, object_pairs_hook=unique)
        if type(response) is dict:
            if response.keys() == {"error"} and type(response["error"]) is str:
                raise ConnectionError(response["error"])
            if response.keys() == {"ok"} and type(response["ok"]) is dict:
                return response["ok"]
        raise ConnectionError("桌面响应格式错误")

    async def connect(self, pin):
        if pin and not re.fullmatch("[0-9]{6}", pin):
            raise ValueError("请输入六位配对码")
        ticket = self.generation
        if await self.current():
            if pin:
                raise ValueError("已共享，请勿重复传入配对码")
            return
        if self.revocation is not None and self.revocation.done():
            if not self.revocation.cancelled():
                self.revocation.exception()
            self.revocation = None
        if self.writer is not None or self.revocation is not None:
            await self.close()
        # A stale Status can require a full revoke before reattaching.
        if ticket != self.generation:
            raise ConnectionError("终端请求已取消")
        try:
            path = endpoint()
            try:
                self.reader, self.writer = await attach(path)
            except (FileNotFoundError, ConnectionRefusedError):
                subprocess.Popen([str(CLIENT)], stdin=subprocess.DEVNULL,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 close_fds=True, creationflags=0x208 if os.name == "nt" else 0)
                async with asyncio.timeout(20):
                    while True:
                        await asyncio.sleep(.2)
                        try:
                            self.reader, self.writer = await attach(path)
                            break
                        except (FileNotFoundError, ConnectionRefusedError):
                            continue
            result = await self.request(360, op="Join", pin=pin, agent=list(self._agent))
            if result.keys() != {"connected"} or result["connected"] is not True:
                raise ConnectionError("桌面未确认共享")
            self.joined = True
        except BaseException:
            await self.close()
            raise

    async def execute(self, command, deadline_ms):
        if not self.connected():
            raise ConnectionError("未连接，请先申请桌面共享")
        if (not command.strip() or len(command.encode()) > 4000
                or re.search(r"[\x00-\x1f\x7f-\x9f]", command)):
            raise ValueError("仅接受 1 至 4000 字节的单行命令")
        remaining = (deadline_ms - time.time_ns() // 1_000_000) / 1000
        if remaining <= 0:
            raise ConnectionError("排队超时，命令未发送")
        try:
            result = await self.request(remaining, op="Run", command=command, deadline_ms=deadline_ms)
            if (result.keys() != {"output", "exit_code"} or type(result["output"]) is not str
                    or len(result["output"].encode()) > 65536 or type(result["exit_code"]) is not int
                    or not 0 <= result["exit_code"] <= 255):
                raise ConnectionError("桌面命令结果格式错误")
            return result
        except BaseException:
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
    if terminal.lock.locked():
        return {"connected": terminal.connected()}
    async with terminal.transaction():
        return {"connected": await terminal.current()}


@app.tool()
async def terminal_connect(pin: str = "") -> dict:
    """共享桌面 Bash。同一 Agent 在本次终端内首次申请需确认，撤销后重新申请。公网先在客户端选好已授权主机。仅新建蓝牙连接可传六位固定码。"""
    async with terminal.transaction():
        try:
            await terminal.connect(pin)
        except (TimeoutError, asyncio.IncompleteReadError) as e:
            raise ConnectionError("请检查桌面授权和远端 Bash 是否就绪") from e
        return {"connected": True}


@app.tool()
async def terminal_run(
    command: str, timeout: Annotated[int, Field(strict=True, ge=1, le=45)] = 20,
) -> dict:
    """提交共享 Bash 单行非交互命令，保留目录及环境。请勿改提示符。排队计入超时，超时离开共享，运行中命令可继续。"""
    acquired = False
    deadline_ms = time.time_ns() // 1_000_000 + timeout * 1000
    try:
        async with asyncio.timeout(timeout):
            async with terminal.transaction():
                acquired = True
                return await terminal.execute(command, deadline_ms)
    except TimeoutError as e:
        if acquired:
            raise ConnectionError("请求超时，已退出共享，已发送的命令可能仍在运行") from e
        raise ConnectionError("排队超时，命令未发送") from e


@app.tool()
async def terminal_disconnect() -> dict:
    """取消排队的 Agent 请求并退出共享，保留人工终端、运行中的命令和代理。"""
    await terminal.disconnect()
    return {"connected": False}


if __name__ == "__main__":
    app.run(transport="stdio")
