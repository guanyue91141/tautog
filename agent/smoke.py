"""Exercise the installed stdio service. Only --live contacts the saved device."""
import argparse
import asyncio
import getpass
import json
import os
from pathlib import Path
import tempfile

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


async def check(live=False, ask_pin=False):
    root = Path(os.environ["LOCALAPPDATA"]) / "tautog-mcp"
    with tempfile.TemporaryDirectory() as tmp:
        local = os.environ["LOCALAPPDATA"] if live else tmp
        env = {"LOCALAPPDATA": local, "PYTHONUTF8": "1"}
        if live and "TAUTOG_AGENT_TOKEN" in os.environ:
            env["TAUTOG_AGENT_TOKEN"] = os.environ["TAUTOG_AGENT_TOKEN"]
        params = StdioServerParameters(
            command=str(root / "venv/Scripts/python.exe"),
            args=["-I", str(root / "terminal_mcp.py")],
            env=env,
        )
        async with stdio_client(params) as streams, ClientSession(*streams) as client:
            info = await client.initialize()
            assert info.serverInfo.name == "tautog", info.serverInfo.name
            tools = {t.name: t for t in (await client.list_tools()).tools}
            assert set(tools) == {"terminal_connect", "terminal_status", "terminal_run", "terminal_disconnect"}
            schema = tools["terminal_connect"].inputSchema
            assert list(schema["properties"]) == ["pin"] and not schema.get("required")

            async def call(name, error=None, **args):
                reply = await client.call_tool("terminal_" + name, args)
                text = reply.content[0].text
                if error:
                    assert reply.isError and error in text, text
                    return
                assert not reply.isError, text
                return json.loads(text)

            assert not (await call("status"))["connected"]
            if not live:
                for name, tool in tools.items():
                    assert tool.inputSchema["additionalProperties"] is False
                    args = {"command": "pwd", "timeout_sec": 1} if name == "terminal_run" else {"device": "missing"}
                    await call(name.removeprefix("terminal_"), error="未知参数", **args)
                await call("connect", pin="abcdef", error="六位配对码")
                await call("run", command="true", error="未连接")
            else:
                args = {"pin": getpass.getpass("六位固定码 ")} if ask_pin else {}
                await call("connect", **args)
                try:
                    assert (await call("status"))["connected"]
                    result = await call("run", command="printf '终端 MCP'; (exit 7)")
                    assert result == {"output": "终端 MCP", "exit_code": 7}, result
                finally:
                    await call("disconnect")
                # Same adapter and live PTY: rejoins without a second dialog.
                async with asyncio.timeout(10):
                    await call("connect")
                    assert (await call("status"))["connected"]
            await call("disconnect")
            assert not (await call("status"))["connected"]
    print("PASS", "live" if live else "offline", "MCP stdio")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--ask-pin", action="store_true")
    opts = parser.parse_args()
    if opts.ask_pin and not opts.live:
        parser.error("--ask-pin requires --live")
    asyncio.run(check(opts.live, opts.ask_pin))
