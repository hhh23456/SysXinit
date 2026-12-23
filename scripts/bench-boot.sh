#!/bin/sh
# Measure boot time for a service set that mirrors the real /etc/rc.d.
#
#   legacy  : `--serial --serial-delay 1s` reproduces the C++ SystemTuxD exactly
#             (it slept one second after every fork)
#   staged  : the default — parallel inside one numeric-prefix stage
#   parallel: every unit at once, only TUX-Requires/After/Before are honoured
#
# Usage: scripts/bench-boot.sh [services] [path-to-sysxinit]

set -eu

COUNT=${1:-9}
BIN=${2:-target/release/sysxinit}
[ -x "$BIN" ] || BIN=target/debug/sysxinit
[ -x "$BIN" ] || { echo "build first (make)" >&2; exit 1; }
BIN=$(readlink -f "$BIN")

# Names taken from a typical TuxLinux installation.
NAMES="00-udev 01-hostname 02-getty-tty1 03-systemd-logind 08-dbus
       10-NetworkManager 11-iwd 12-dhcpcd 13-systemd-resolved 20-shell
       30-greeter 40-user-session"

make_sandbox() {
    root=$(mktemp -d /tmp/sysxinit-bench-XXXXXX)
    mkdir -p "$root/services" "$root/log" "$root/run" "$root/markers"
    i=0
    for name in $NAMES; do
        [ "$i" -lt "$COUNT" ] || break
        cat >"$root/services/$name" <<EOF
#!/bin/sh
echo \$\$ > "$root/markers/$name"
sleep 60
EOF
        chmod +x "$root/services/$name"
        i=$((i + 1))
    done
    echo "$root"
}

run_one() {
    mode=$1
    shift
    root=$(make_sandbox)
    start=$(date +%s.%N)
    "$BIN" --no-mount --no-reboot --no-stop-hooks "$@" \
        --services-dir "$root/services" --log-dir "$root/log" --run-dir "$root/run" \
        >"$root/out" 2>&1 &
    pid=$!
    i=0
    while [ "$i" -lt 2000 ]; do
        started=$(ls "$root/markers" 2>/dev/null | wc -l)
        [ "$started" -ge "$COUNT" ] && break
        sleep 0.005
        i=$((i + 1))
    done
    end=$(date +%s.%N)
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    rm -rf "$root"
    awk -v s="$start" -v e="$end" -v m="$mode" 'BEGIN { printf "%-9s %6.0f ms\n", m, (e - s) * 1000 }'
}

echo "services: $COUNT   binary: $BIN"
echo "-------------------------------"
run_one legacy   --serial --serial-delay 1s
run_one staged   --staged
run_one parallel --parallel
echo "-------------------------------"
echo "the C++ init always paid >= 1s per service (its start loop was: fork; sleep 1;)"
