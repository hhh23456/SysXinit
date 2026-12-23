#!/bin/sh
# Run sysXinit as a *real* PID 1 inside a throw-away user+PID namespace.
#
# This exercises the parts of the init that cannot be tested as an ordinary
# process: the `pid == 1` branch, orphan reaping, and the shutdown path. The
# namespace is unprivileged, so no mount is attempted (`--no-mount`) and the
# machine is never powered off (`--no-reboot`).
#
# Usage: scripts/pidns-smoke.sh [path-to-sysxinit]

set -eu

BIN=${1:-target/debug/sysxinit}
if [ ! -x "$BIN" ]; then
    echo "error: $BIN is not executable (run cargo build first)" >&2
    exit 1
fi
BIN=$(readlink -f "$BIN")

command -v unshare >/dev/null || { echo "skip: unshare not available"; exit 0; }
unshare -Urpf --mount-proc true 2>/dev/null || {
    echo "skip: unprivileged user/pid namespaces are not available here"
    exit 0
}

ROOT=$(mktemp -d /tmp/sysxinit-pidns-XXXXXX)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT/services" "$ROOT/log" "$ROOT/run"

# A service that records who PID 1 is from inside the namespace, then idles.
cat >"$ROOT/services/10-probe" <<EOF
#!/bin/sh
cat /proc/1/comm > "$ROOT/init-comm"
echo "\$\$ > $ROOT/service-pid"
trap 'echo stopped > "$ROOT/service-stopped"; exit 0' TERM
while true; do sleep 1; done
EOF
chmod +x "$ROOT/services/10-probe"

# A daemonising service: its child is reparented to PID 1 and must be reaped
# without leaving a zombie behind.
cat >"$ROOT/services/20-daemonises" <<EOF
#!/bin/sh
sleep 30 &
echo "\$!" > "$ROOT/orphan-pid"
exit 0
EOF
chmod +x "$ROOT/services/20-daemonises"

# Find the out-of-namespace pid of a process whose command line mentions $1.
find_pid() {
    for cmdline in /proc/[0-9]*/cmdline; do
        [ -r "$cmdline" ] || continue
        text=$(tr '\0' ' ' <"$cmdline" 2>/dev/null) || continue
        case $text in
            *unshare*) continue ;;   # the wrapper, not the daemon itself
        esac
        case $text in
            *"$1"*) echo "${cmdline#/proc/}" | cut -d/ -f1; return 0 ;;
        esac
    done
    return 1
}

echo "== running $BIN as PID 1 in a namespace =="
unshare -Urpf --mount-proc --kill-child \
    "$BIN" --no-mount --no-reboot --no-control-socket \
    --services-dir "$ROOT/services" \
    --log-dir "$ROOT/log" \
    --run-dir "$ROOT/run" \
    --stop-timeout 2s --hook-timeout 1s >"$ROOT/init.log" 2>&1 &
UNSHARE_PID=$!

# `unshare` forks, so PID 1 of the namespace is not $! — locate the daemon by
# its unique run directory.
INIT_PID=""
i=0
while [ -z "$INIT_PID" ] && [ "$i" -lt 100 ]; do
    INIT_PID=$(find_pid "$ROOT/run" || true)
    [ -n "$INIT_PID" ] || sleep 0.1
    i=$((i + 1))
done
[ -n "$INIT_PID" ] || { echo "FAIL: could not find the daemon process"; kill "$UNSHARE_PID" 2>/dev/null; exit 1; }

# Wait for the probe service to come up.
i=0
while [ ! -s "$ROOT/init-comm" ] && [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
done

status=0
if [ ! -s "$ROOT/init-comm" ]; then
    echo "FAIL: the service never started"; status=1
else
    comm=$(cat "$ROOT/init-comm")
    echo "service sees /proc/1/comm = $comm"
    [ "$comm" = "sysXinit" ] || [ "$comm" = "sysxinit" ] || { echo "FAIL: PID 1 is not sysXinit"; status=1; }
fi

grep -q "starting as PID 1" "$ROOT/init.log" || { echo "FAIL: init did not detect PID 1"; status=1; }

if [ -s "$ROOT/orphan-pid" ]; then
    orphan=$(cat "$ROOT/orphan-pid")
    sleep 0.5
    # The orphan is reparented to PID 1 and reaped by it, so nothing may be
    # left as a zombie inside the namespace.
    if [ -r "/proc/$orphan/stat" ] && [ "$(awk '{print $3}' "/proc/$orphan/stat" 2>/dev/null)" = "Z" ]; then
        echo "FAIL: orphan $orphan left as a zombie under PID 1"
        status=1
    else
        echo "orphan $orphan handled"
    fi
fi

echo "== SIGTERM to PID 1 (pid $INIT_PID) =="
kill -TERM "$INIT_PID" 2>/dev/null || true
i=0
while [ "$i" -lt 100 ] && kill -0 "$INIT_PID" 2>/dev/null; do
    sleep 0.1
    i=$((i + 1))
done
if kill -0 "$INIT_PID" 2>/dev/null; then
    echo "FAIL: init did not exit after SIGTERM"
    kill -KILL "$INIT_PID" 2>/dev/null || true
    status=1
else
    echo "init exited cleanly"
fi
wait "$UNSHARE_PID" 2>/dev/null || true

grep -q "Shutdown completed" "$ROOT/init.log" || { echo "FAIL: no shutdown sequence in the log"; status=1; }
[ -s "$ROOT/service-stopped" ] || { echo "WARN: service trap did not run"; }

echo "---- init log ----"
cat "$ROOT/init.log"
[ "$status" -eq 0 ] && echo "PID-NAMESPACE SMOKE TEST: OK"
exit "$status"
