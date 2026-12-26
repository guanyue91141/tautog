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
        params = StdioServerParameters(
            command=str(root / "venv/Scripts/python.exe"),
            args=["-I", str(root / "terminal_mcp.py")],
            env={"LOCALAPPDATA": local, "PYTHONUTF8": "1"},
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
                # Invalid targets ensure offline tests never open a radio or USB device.
                cfg = Path(tmp) / "tautog" / "settings.json"
                cfg.parent.mkdir()
                settings = dict(wireless=False, board="", server=False, mac="", shell=0,
                                channel=23, chunk=8, timeout=15, connect=18, font=15,
                                proxy_enabled=False, allow_proxy=False, proxy_port=1080,
                                fixed_code="", remembered={})
                for config, expected in [
                    ({"wireless": False}, "settings.json"),
                    (dict(settings, extra=True), "settings.json"),
                    (list(settings.values()), "settings.json"),
                    (settings, "蓝牙设备"),
                    (dict(settings, mac="01:23:45:67:89:AB"), "六位固定码"),
                    (dict(settings, wireless=True, board="invalid"), "settings.json"),
                ]:
                    cfg.write_text(json.dumps(config), encoding="utf-8")
                    await call("connect", error=expected)
                    assert not (await call("status"))["connected"]
                await call("connect", pin="abcdef", error="六位配对码")
                await call("run", command="true", error="未连接")
            else:
                args = {"pin": getpass.getpass("六位固定码 ")} if ask_pin else {}
                await call("connect", **args)
                try:
                    assert (await call("status"))["connected"]
                    result = await call("run", command="printf '终端 MCP'; exit 7")
                    assert result == {"output": "终端 MCP", "exit_code": 7}, result
                finally:
                    await call("disconnect")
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
