#!/usr/bin/env python3
"""Run a command inside the guest as root via qemu-guest-agent.

The domain defaults to ``debian_sid``; override with ``SYSXINIT_DOMAIN``.
"""
import base64, json, os, subprocess, sys, time

VIRSH = "/home/h/.cache/virsh"
DOMAIN = os.environ.get("SYSXINIT_DOMAIN", "debian_sid")

def agent(payload, timeout=120):
    p = subprocess.run(
        [VIRSH, "qemu-agent-command", DOMAIN, json.dumps(payload)],
        capture_output=True, text=True, timeout=timeout,
    )
    out = p.stdout.strip()
    if not out:
        raise RuntimeError(p.stderr.strip() or "empty agent reply")
    data = json.loads(out)
    if "error" in data:
        raise RuntimeError(data["error"].get("desc", str(data["error"])))
    return data.get("return", {})

def run(cmd, timeout=300):
    """Run /bin/sh -c cmd in the guest, return (rc, stdout, stderr)."""
    r = agent({"execute": "guest-exec", "arguments": {
        "path": "/bin/sh", "arg": ["-c", cmd], "capture-output": True}})
    pid = r["pid"]
    deadline = time.time() + timeout
    while time.time() < deadline:
        st = agent({"execute": "guest-exec-status", "arguments": {"pid": pid}})
        if st.get("exited"):
            out = base64.b64decode(st.get("out-data", "")).decode(errors="replace")
            err = base64.b64decode(st.get("err-data", "")).decode(errors="replace")
            return st.get("exitcode", -1), out, err
        time.sleep(0.3)
    raise RuntimeError("guest-exec timed out")

if __name__ == "__main__":
    rc, out, err = run(" ".join(sys.argv[1:]))
    sys.stdout.write(out)
    if err:
        sys.stderr.write(err)
    sys.exit(rc)
