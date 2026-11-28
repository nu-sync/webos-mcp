import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class TraceProxyTest(unittest.TestCase):
    def test_timeout_is_forwarded_and_saves_bounded_capture(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            ssh = root / "ssh"
            ssh.write_text("#!/bin/sh\nif read line; then exit 2; fi\necho READY\necho '{\"direction\":\"to_tv\",\"payload_bytes\":243}'\nsleep 10\n")
            ssh.chmod(0o755)
            server = root / "server"
            server.write_text("""#!/usr/bin/env python3
import json, sys, time
time.sleep(.2)
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({'jsonrpc':'2.0', 'id':request['id'], 'result':{'isError':True, 'content':[{'type':'text', 'text':'TV connection timed out during the TLS handshake; nothing was sent'}]}}), flush=True)
""")
            server.chmod(0o755)
            environment = dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"])
            request = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "tv_connect", "arguments": {}}}
            wrapper = Path(__file__).resolve().parents[1] / "scripts" / "mcp-trace.py"
            result = subprocess.run(["python3", str(wrapper), "--evidence-dir", str(root / "evidence"), "--ssh", "example", "--binary", str(server)], input=json.dumps(request) + "\n", text=True, capture_output=True, env=environment, timeout=10, check=True)
            self.assertEqual(json.loads(result.stdout)["id"], 1)
            runs = list((root / "evidence").iterdir())
            self.assertEqual(len(runs), 1)
            self.assertEqual(json.loads((runs[0] / "event.json").read_text())["capture"], "active")
            self.assertEqual(json.loads((runs[0] / "tv-tcp.jsonl").read_text())["payload_bytes"], 243)


if __name__ == "__main__":
    unittest.main()
