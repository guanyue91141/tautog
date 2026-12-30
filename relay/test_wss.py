"""Run the real Rust relay and desktop transport behind a disposable loopback TLS proxy."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
TEST = "public::loopback::wss_with_local_tls_proxy"


def build_relay():
    result = subprocess.run(
        ["cargo", "build", "--release", "--locked", "--manifest-path", "relay/Cargo.toml",
         "--bin", "tautog-relay", "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, encoding="utf8", check=True,
    )
    return next(event["executable"] for event in map(json.loads, result.stdout.splitlines())
                if event.get("executable") and event["target"]["name"] == "tautog-relay")


def certificates(directory):
    def openssl(*args):
        subprocess.run(["openssl", *args], check=True, cwd=directory, stderr=subprocess.PIPE)

    options = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    openssl("req", "-x509", *options, "-subj", "/CN=Tautog loopback test CA", "-days", "1",
            "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-new", *options, "-subj", "/CN=localhost", "-keyout", "host.key", "-out", "host.csr")
    (directory / "ext.cnf").write_text(
        "basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
        encoding="ascii")
    openssl("x509", "-req", "-in", "host.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "ext.cnf", "-out", "host.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(directory / "host.pem", directory / "host.key")
    return context


async def copy_stream(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()


async def check_proxy(port, directory, headless):
    tls = certificates(directory)
    empty_roots = directory / "empty"
    empty_roots.mkdir()
    connections = 0

    async def proxy(reader, writer):
        nonlocal connections
        upstream, back = await asyncio.open_connection(HOST, port)
        connections += 1
        tasks = [asyncio.create_task(copy_stream(reader, back)),
                 asyncio.create_task(copy_stream(upstream, writer))]
        try:
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            back.close()
            writer.close()

    async with await asyncio.start_server(proxy, HOST, 0, ssl=tls) as server:
        env = dict(os.environ, TAUTOG_TEST_WSS_PORT=str(server.sockets[0].getsockname()[1]),
                   SSL_CERT_FILE=str(directory / "ca.pem"), SSL_CERT_DIR=str(empty_roots))
        flags = ["--no-default-features"] if headless else []
        tests = await asyncio.create_subprocess_exec(
            "cargo", "test", "--release", "--locked", *flags, TEST, "--", "--ignored", "--exact",
            cwd=ROOT, env=env)
        if await tests.wait() or connections != 4:
            raise RuntimeError(f"WSS round trip failed with {connections} TLS connections")
        print("WSS local TLS proxy verified two hosts, discovery, binding and full duplex")


async def check(directory, headless, port):
    if port is not None:
        return await check_proxy(port, directory, headless)
    executable = build_relay()
    relay = await asyncio.create_subprocess_exec(
        executable, env=dict(os.environ, TAUTOG_PATH="/test", TAUTOG_LISTEN=f"{HOST}:0"),
        stderr=asyncio.subprocess.PIPE)
    try:
        line = await asyncio.wait_for(relay.stderr.readline(), timeout=10)
        if not line.startswith(b"tautog-relay listening on 127.0.0.1:"):
            raise RuntimeError(line.decode(errors="replace"))
        port = int(line.rsplit(b":", 1)[1])
        await check_proxy(port, directory, headless)
    finally:
        if relay.returncode is None:
            relay.terminate()
        await relay.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--no-default-features", action="store_true")
    parser.add_argument("--relay-port", type=int, help="existing loopback test relay with TAUTOG_PATH=/test")
    options = parser.parse_args()
    if options.relay_port is not None and not 1 <= options.relay_port <= 65535:
        parser.error("--relay-port must be between 1 and 65535")
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(check(Path(tmp), options.no_default_features, options.relay_port))
