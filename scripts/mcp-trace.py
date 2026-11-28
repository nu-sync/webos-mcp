#!/usr/bin/env python3
"""Proxy MCP stdio and retain a bounded TV-side TCP trace on connect timeout."""

import argparse
import asyncio
from collections import deque
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import sys
import tempfile
import time

spec = importlib.util.spec_from_file_location("trace_connect", Path(__file__).with_name("trace-connect.py"))
trace = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trace)


async def capture_packets(args, packets, state):
    command = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "StrictHostKeyChecking=yes"]
    for option in args.ssh_option:
        command += ["-o", option]
    if args.identity:
        command += ["-o", "IdentitiesOnly=yes", "-i", args.identity]
    remote = trace.REMOTE.replace("+ 30", "+ 300").replace(
        "        continue\n    packet = s.recv", "        print('PING', flush=True)\n        continue\n    packet = s.recv", 1
    )
    command += [args.ssh, "python3 -u -c " + shlex.quote(remote) + " " + shlex.quote(args.interface)]
    while True:
        proc = None
        try:
            proc = await asyncio.create_subprocess_exec(*command, stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
            ready = await asyncio.wait_for(proc.stdout.readline(), timeout=15)
            state["capture"] = "active" if ready.strip() == b"READY" else "unavailable"
            if state["capture"] == "active":
                async for line in proc.stdout:
                    if len(line) <= 4096 and line.startswith(b"{"):
                        packets.append(line)
            await proc.wait()
        except (OSError, asyncio.TimeoutError):
            state["capture"] = "unavailable"
        finally:
            state["capture"] = "unavailable"
            if proc and proc.returncode is None:
                proc.terminate()
                try:
                    await asyncio.wait_for(proc.wait(), 3)
                except asyncio.TimeoutError:
                    proc.kill()
                    await proc.wait()
        await asyncio.sleep(1)


def save_timeout(root, packets, state):
    try:
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        run = Path(tempfile.mkdtemp(prefix="mcp-timeout-", dir=root))
        (run / "tv-tcp.jsonl").write_bytes(b"".join(packets))
        (run / "event.json").write_text(json.dumps({"event": "tls_handshake_timeout", "time_ns": time.time_ns(), "capture": state["capture"], "buffer_limit_packets": packets.maxlen}) + "\n")
        print(f"webos-mcp: TLS timeout evidence saved to {run}", file=sys.stderr, flush=True)
    except OSError:
        print("webos-mcp: could not save TLS timeout evidence", file=sys.stderr, flush=True)


async def main(args):
    os.umask(0o077)
    packets = deque(maxlen=2048)
    state = {"capture": "starting"}
    capture = asyncio.create_task(capture_packets(args, packets, state))
    server = await asyncio.create_subprocess_exec(args.binary, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=32 * 1024 * 1024)
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, lambda sig=sig: server.send_signal(sig) if server.returncode is None else None)
    requests = set()
    async def forward_input():
        reader = asyncio.StreamReader(limit=32 * 1024 * 1024)
        await asyncio.get_running_loop().connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer)
        try:
            while line := await reader.readline():
                try:
                    message = json.loads(line)
                    if message.get("method") == "tools/call" and message.get("params", {}).get("name") == "tv_connect" and "id" in message:
                        requests.add(message["id"])
                except (ValueError, AttributeError, TypeError):
                    pass
                server.stdin.write(line)
                await server.stdin.drain()
        finally:
            server.stdin.close()
    async def forward_output():
        while line := await server.stdout.readline():
            try:
                message = json.loads(line)
                request_id = message.get("id")
                if request_id in requests:
                    requests.remove(request_id)
                    result = message.get("result", {})
                    if result.get("isError") and any("timed out during the TLS handshake" in item.get("text", "") for item in result.get("content", []) if isinstance(item, dict)):
                        save_timeout(args.evidence_dir, packets, state)
            except (ValueError, AttributeError, TypeError):
                pass
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
    incoming = asyncio.create_task(forward_input())
    try:
        await forward_output()
        return await server.wait()
    finally:
        incoming.cancel()
        capture.cancel()
        await asyncio.gather(incoming, capture, return_exceptions=True)
        if server.returncode is None:
            server.terminate()
            await server.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence-dir", type=Path, required=True)
    parser.add_argument("--ssh", required=True)
    parser.add_argument("--ssh-option", action="append", default=[])
    parser.add_argument("--identity")
    parser.add_argument("--interface", default="tailscale0")
    parser.add_argument("--binary", required=True)
    args = parser.parse_args()
    args.evidence_dir = args.evidence_dir.resolve()
    repo = Path(__file__).resolve().parents[1]
    if args.evidence_dir == repo or repo in args.evidence_dir.parents:
        parser.error("evidence directory must be outside the repository")
    sys.exit(asyncio.run(main(args)))
