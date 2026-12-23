# sysxinit on Debian

Installed as the **default init**. systemd has been removed and replaced by
`elogind`; `sysvinit-core` is still installed as a GRUB fallback entry.

## Files

| Path | What |
|------|------|
| `/usr/local/sbin/sysxinit` | the init (Rust, PID 1) |
| `/usr/local/bin/initctl` | status / start / stop / restart / logs |
| `/usr/local/bin/sysxinit-shutdown` | poweroff / reboot / halt |
| `/etc/rc.d/` | the services (32), converted from systemd units / init.d |
| `/etc/grub.d/45_sysxinit` | GRUB entry generator |
| `/var/log/sysxinit.log` | boot log of the sysxinit path |

## Booting it

The VM is configured with `GRUB_DEFAULT=sysxinit`, so a normal reboot starts
sysxinit. The original Debian entry (`sysvinit-core`) is still in the menu.

One-shot switching:

```sh
grub-reboot sysxinit && reboot   # next boot: sysxinit
grub-reboot 0 && reboot          # next boot: Debian sysvinit fallback
```

If sysxinit ever fails to boot, reboot and pick `Debian GNU/Linux` in the GRUB
menu (or use `grub-reboot 0` from a rescue boot).

`systemd` is not installed: `/sbin/init` points at sysvinit-core, but the kernel
command line for the sysxinit entry overrides it with
`init=/usr/local/sbin/sysxinit`.

## Using it

```sh
initctl status                 # every service, with pid/process count
initctl logs 10-udev 50        # last lines of a service log
initctl restart 25-elogind
sysxinit-shutdown -r           # reboot
sysxinit-shutdown              # power off
```

`systemctl` does **not** exist here. Use `initctl` for services, `loginctl` /
`busctl` for logind/elogind, and `sysxinit-shutdown` for power actions.

## What works

Ported: fstab mounts + swap, tmpfiles, sysctl (`/etc/sysctl.d` and
`/usr/lib/sysctl.d`), hostname, keyboard/console setup, apparmor, wtmpdb, udev
(+ device trigger), dbus, **elogind**, qemu-guest-agent, NetworkManager,
polkit, ssh, avahi, bluetooth, cups (+ cups-browsed), ModemManager,
accounts-daemon, udisks2, power-profiles-daemon, switcheroo-control,
low-memory-monitor, tty1 getty, cron, anacron, and **SDDM** (graphical login,
which starts Plasma/Wayland as a normal user).

The desktop stack is what makes `graphical.target` work: `55-sddm` starts last,
after elogind and dbus, and gives you the usual SDDM greeter:

```sh
initctl status 55-sddm
initctl restart 55-sddm      # e.g. after editing /etc/sddm.conf.d/
loginctl list-sessions       # greeter session (sddm, tty2) + user session (h, tty3)
```

`elogind` provides the logind D-Bus API (`org.freedesktop.login1`) on a
non-systemd PID 1. Verified on this VM:

```sh
busctl --system status org.freedesktop.login1   # elogind-daemon
loginctl list-sessions
su - h -c 'echo $XDG_RUNTIME_DIR'               # /run/user/1000
su - h -c 'ping -c1 1.1.1.1'                    # uses ping_group_range
```

`libpam-elogind` is in `/etc/pam.d/common-session` via `pam-auth-update`.
Console sessions are tracked, and `/run/user/$UID` is created and removed
automatically. A graphical session would additionally need a display manager
(gdm3 is installed but not started by the current `rc.d` set).

`03-sysctl` replaces `systemd-sysctl.service` and runs `sysctl -e --system`
during boot. Without it the kernel keeps its defaults, notably
`net.ipv4.ping_group_range = 1 0`, which makes `ping` fail for normal users
with `missing cap_net_raw+p capability or setuid`. Check with:

```sh
sysctl net.ipv4.ping_group_range
```

## What is not portable

* `systemd-journald` — nothing collects the journal; each service's
  stdout/stderr goes to `/var/log/sysxinit/<service>.log`, and the init mirrors
  its console output to `/var/log/sysxinit.log`. busybox syslogd writes
  `/var/log/syslog`.
* timers (`apt-daily.timer`, `fstrim.timer`, …) have no scheduler any more —
  periodic jobs go through `cron` (`/etc/cron.daily|weekly|monthly`), and
  `52-anacron` catches up on ones missed while the machine was off. Add your own
  `/etc/cron.d/` entry for anything that used to be a timer with no cron script.
* socket units (`cups.socket`, `avahi-daemon.socket`) do not exist: the daemons
  are started directly and stay resident (`35-cups`, `28-avahi`).
* `systemd-userdbd`, `systemd-pstore`, user-session systemd units.
* `systemd-timesyncd` was removed with systemd; install `chrony`/`openntpd`
  if you need time synchronization.
* systemd-specific activation (`LISTEN_FDS`, `sd_notify` peers).
* cgroup v2 resource limits (`MemoryMax=`, …); cgroups are used for process
  tracking only.
* `systemd-logind` itself must not run — it needs systemd as PID 1 and would
  fight elogind for `org.freedesktop.login1`.

## Adding a systemd service

Write `/etc/rc.d/NN-name` (executable). Numbers order the boot; identical
numbers run in parallel. Directives go in comments:

```sh
#!/bin/sh
# TUX-Restart: on-failure      # always | on-failure | never
# TUX-Type: simple             # simple | forking | oneshot | notify
# TUX-Requires: 20-dbus        # start after this unit is ready
# TUX-After: 11-udev-trigger
# TUX-Exec: some-daemon        # how to recognise a daemonised child
case "$1" in
    stop) pkill -x some-daemon; exit 0 ;;
esac
exec /usr/sbin/some-daemon --no-daemon
```

Mapping from the usual unit keys:

| systemd | rc.d |
|---------|------|
| `ExecStart=` | `exec ...` (or the commands in the script) |
| `ExecStop=` | the `stop)` branch |
| `Type=simple` / `forking` / `oneshot` / `notify` | `TUX-Type:` (`notify` → `simple`) |
| `Restart=always` / `on-failure` | `TUX-Restart:` |
| `Environment=` | `TUX-Environment: K=V` |
| `User=` / `Group=` | `exec setpriv --reuid=... --regid=... --clear-groups ...` |
| `After=` / `Requires=` / `Wants=` | `TUX-After:` / `TUX-Requires:` |

Drop `--systemd-*` flags from `ExecStart` (dbus, NM): those ask for systemd
socket activation, which does not exist here.

For a daemon that moves itself out of the service cgroup/session (elogind does
this), declare `TUX-Exec:`; the supervisor falls back to it when both cgroup and
session are empty.

## Console login

tty1 has a normal getty; log in with your usual user. If the password prompt
ever behaves strangely (submits after one character), the console was left in
raw mode — that is what `05-plymouth-quit` prevents:

```sh
plymouth --quit; pkill plymouthd; stty -F /dev/tty1 sane
```

`40-getty-tty1` sets `TUX-Daemonise: no`: when agetty exits the getty is over,
so leftovers from the pam session are cleaned up and a fresh agetty is started.

Daemon logs (including pam/login errors) go to `/var/log/syslog` (busybox
syslogd, service `15-syslog`); each service's own stdout/stderr goes to
`/var/log/sysxinit/<service>.log`.

## Debugging a boot that went wrong

Kernel and sysxinit output are also on `ttyS0`; from the host:

```sh
virsh console <domain>
```

Inside the guest:

```sh
cat /var/log/sysxinit.log
initctl status
/usr/local/sbin/sysxinit --dry-run --services-dir /etc/rc.d   # show the plan
```

If the machine does not come up, reboot and choose the `Debian GNU/Linux`
(sysvinit) entry in GRUB; from there you can reinstall/repair sysxinit.
