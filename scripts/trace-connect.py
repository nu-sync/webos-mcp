#!/usr/bin/env python3
"""Record TV-side TCP headers and a read-only connection's stage metrics."""

import argparse
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading


REMOTE = r'''import json, select, socket, struct, sys, time
interface = sys.argv[1]
s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
s.bind((interface, 0))
print("READY", flush=True)
deadline = time.monotonic() + 30
while time.monotonic() < deadline:
    if not select.select([s], [], [], min(1, deadline - time.monotonic()))[0]:
        continue
    packet = s.recv(65535)
    # AF_PACKET on TUN devices may expose a bare IP packet or an Ethernet header.
    ip = packet if packet[0] >> 4 == 4 else packet[14:] if len(packet) >= 14 and packet[12:14] == b'\x08\x00' else b''
    if len(ip) < 40 or ip[0] >> 4 != 4 or ip[9] != 6:
        continue
    ihl = (ip[0] & 15) * 4
    if ihl < 20 or len(ip) < ihl + 20:
        continue
    tcp = ip[ihl:]
    src, dst, seq, ack = struct.unpack('!HHII', tcp[:12])
    if src != 3001 and dst != 3001:
        continue
    header = (tcp[12] >> 4) * 4
    length = max(0, struct.unpack('!H', ip[2:4])[0] - ihl - header)
    print(json.dumps({'time_ns': time.time_ns(), 'direction': 'from_tv' if src == 3001 else 'to_tv',
        'src_port': src, 'dst_port': dst, 'seq': seq, 'ack': ack,
        'flags': tcp[13], 'payload_bytes': length}), flush=True)
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence-dir", type=Path, required=True, help="existing private directory outside this repository")
    parser.add_argument("--ssh", required=True, help="SSH target, for example root@tv")
    parser.add_argument("--ssh-option", action="append", default=[], help="SSH -o option; repeat as needed")
    parser.add_argument("--identity", help="SSH public identity file")
    parser.add_argument("--interface", default="tailscale0")
    parser.add_argument("--binary", default="webos-mcp")
    args = parser.parse_args()
    root = args.evidence_dir.resolve(strict=True)
    repo = Path(__file__).resolve().parents[1]
    if not root.is_dir() or root == repo or repo in root.parents:
        parser.error("evidence directory must be an existing directory outside the repository")
    os.umask(0o077)
    run = Path(tempfile.mkdtemp(prefix="webos-connect-", dir=root))
    command = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "StrictHostKeyChecking=yes"]
    for option in args.ssh_option:
        command += ["-o", option]
    if args.identity:
        command += ["-o", "IdentitiesOnly=yes", "-i", args.identity]
    command += [args.ssh, "python3 -u -c " + shlex.quote(REMOTE) + " " + shlex.quote(args.interface)]
    with (run / "tv-capture-errors.txt").open("w") as errors, (run / "tv-tcp.jsonl").open("w") as packets:
        capture = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=errors, text=True, bufsize=1)
        try:
            ready = capture.stdout.readline().strip()
            if ready != "READY":
                raise RuntimeError("TV capture did not start; see tv-capture-errors.txt")
            def save_packets():
                for line in capture.stdout:
                    packets.write(line)
                    packets.flush()
            reader = threading.Thread(target=save_packets, daemon=True)
            reader.start()
            with (run / "session.jsonl").open("w") as out, (run / "session-errors.txt").open("w") as err:
                result = subprocess.run([args.binary, "session", "--keep-going", "-c", "tv_connect", "-c", "tv_metrics", "-c", "tv_disconnect"], stdout=out, stderr=err, timeout=90)
            if capture.poll() is not None:
                raise RuntimeError("TV capture stopped before the session ended; evidence is incomplete")
            return result.returncode
        finally:
            capture.terminate()
            try:
                capture.wait(timeout=5)
            except subprocess.TimeoutExpired:
                capture.kill()
                capture.wait()
            if ready == "READY":
                reader.join(timeout=5)
            print(f"Private evidence: {run}", file=sys.stderr)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"Trace failed: {error}", file=sys.stderr)
        sys.exit(1)
