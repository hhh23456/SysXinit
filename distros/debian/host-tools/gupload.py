#!/usr/bin/env python3
"""Upload a file into the guest via qemu-guest-agent."""
import base64, os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from gexec import agent, run

def upload(local, remote, mode=0o755):
    data = open(local, "rb").read()
    tmp = remote + ".part"
    opened = agent({"execute": "guest-file-open", "arguments": {"path": tmp, "mode": "wb"}})
    h = opened["handle"] if isinstance(opened, dict) else opened
    step = 48 * 1024
    sent = 0
    for i in range(0, len(data), step):
        raw = data[i:i + step]
        chunk = base64.b64encode(raw).decode()
        # `count` is the number of *decoded* bytes.
        agent({"execute": "guest-file-write",
               "arguments": {"handle": h, "buf-b64": chunk, "count": len(raw)}})
        sent += len(raw)
    agent({"execute": "guest-file-close", "arguments": {"handle": h}})
    rc, out, err = run(f"mv -f {tmp} {remote} && chmod {mode:o} {remote} && echo ok")
    return sent, rc, out.strip(), err.strip()

if __name__ == "__main__":
    local, remote = sys.argv[1], sys.argv[2]
    mode = int(sys.argv[3], 8) if len(sys.argv) > 3 else 0o755
    print(upload(local, remote, mode))
