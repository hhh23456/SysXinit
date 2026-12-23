# Debian 移植（sysXinit + elogind）

把 sysxinit 装进一台 Debian 13（trixie，UEFI + GRUB）虚拟机，作为 **PID 1**。
systemd 包已被移除，`elogind` 接管 `org.freedesktop.login1`；
`sysvinit-core` 保留为 GRUB 里的回退项，但正常启动不再经过它。

## 组成

| 路径 | 说明 |
|------|------|
| `rc.d/` | 从 systemd unit / init.d 转换来的服务脚本（32 个，含 `25-elogind`、`55-sddm`） |
| `grub.d/45_sysxinit` | 生成 sysXinit 菜单项（同一个内核，`init=/usr/local/sbin/sysxinit`，带串口控制台） |
| `install.sh` | 在 guest 里以 root 执行：装二进制、服务、GRUB 条目、跑 `update-grub` |
| `GUEST-README.md` | 装到 guest `/root/` 的说明（用法、回滚、指令映射） |
| `host-tools/` | 通过 qemu-guest-agent 操作虚机的辅助脚本（本机沙箱用） |

## 启动方式

本机已把 sysXinit 设为默认：

```sh
# /etc/default/grub
GRUB_DEFAULT=sysxinit
```

一次性启动 / 回退：

```sh
grub-reboot sysxinit && reboot   # 下次启动进 sysXinit（一次性）
grub-reboot 0 && reboot          # 下次启动进 Debian 的 sysvinit 条目
```

GRUB 菜单里也保留了两个条目：

- `Debian GNU/Linux (sysxinit — Rust init)`
- `Debian GNU/Linux`（sysvinit-core，救援用）

systemd 包已经卸掉，`/sbin/init` 现在指向 sysvinit-core；正常启动由内核参数
`init=/usr/local/sbin/sysxinit` 直接覆盖，不经过 `/sbin/init`。

## systemd → rc.d 映射

| systemd | rc.d |
|---------|-------|
| `ExecStart=` | 脚本里的 `exec`（去掉 `--systemd-*` 这类 systemd 专有参数） |
| `ExecStop=` | `stop)` 分支 |
| `Type=simple/forking/oneshot/notify` | `TUX-Type:`（`notify` 按 `simple` 处理，因为没有 sd_notify 对端） |
| `Restart=always/on-failure` | `TUX-Restart:` |
| `User=/Group=` | `setpriv`（但 `dbus-daemon --system` 会自己降权，**不能**再套 setpriv） |
| `After=/Requires=` | `TUX-After:` / `TUX-Requires:` |
| 守护化的进程（`--daemon`、`setsid`） | `TUX-Exec:` 让 init 认出它 |
| `systemd-logind` | `25-elogind`（elogind 提供同一套 logind D-Bus API） |
| `systemd-sysctl` | `03-sysctl`（`sysctl -e --system`，按 sysctl.d(5) 顺序应用） |
| `display-manager.service`（→ `sddm.service`） | `55-sddm` |
| `polkit.service`（`Type=dbus`） | `22-polkit`（原本靠 D-Bus 激活，这里显式常驻） |
| `cups.socket` / `cups.path` | `35-cups`（没有 socket 激活，直接 `cupsd -l -f` 常驻） |
| `bluetooth.service` | `28-bluetooth`（保留原 unit 的 `/sys/class/bluetooth` 条件） |
| `.timer` 单元 | 交给 `50-cron` 跑 `/etc/cron.daily` 等目录（见"没能移植的部分"） |

## 桌面栈：SDDM + Plasma (Wayland)

systemd 被替换后，**图形登录**是最后一块拼图：之前只能手工 `sudo sddm` 才进得去桌面。
现在 `55-sddm` 排在启动计划最后，冷启动直接出登录界面：

| rc.d | 对应 unit | 作用 |
|------|-----------|------|
| `22-polkit` | `polkit.service` | 权限代理；SDDM/Plasma 的关机重启、改时间都要它 |
| `45-accounts-daemon` | `accounts-daemon.service` | 用户账户面板、头像 |
| `45-udisks2` | `udisks2.service` | U 盘/磁盘挂载 |
| `45-power-profiles-daemon` | `power-profiles-daemon.service` | 电源模式（节能/平衡/性能） |
| `45-switcheroo-control` | `switcheroo-control.service` | 独显/核显切换 |
| `47-low-memory-monitor` | `low-memory-monitor.service` | 内存压力降级信号 |
| `55-sddm` | `sddm.service` | 显示管理器 |

`55-sddm` 的三个前提，缺一个就会失败：

1. `TUX-Requires: 25-elogind` —— sddm 要通过 `org.freedesktop.login1` 抢 seat、切 VT；
2. 系统总线必须就绪 —— greeter 与 pam 会话都走 D-Bus；
3. `/var/lib/sddm`、`/run/sddm` 的属主是 `sddm` —— systemd 下由 unit 的
   `StateDirectory=`/`RuntimeDirectory=` 建，这里脚本自己 `mkdir` + `chown`。

systemd 下还有 `systemd-user-sessions.service`（解锁 user session）；没有 systemd 时
`pam_elogind` 直接建会话，不需要这个开关。`getty@tty1` 照常起在 tty1，sddm 自己
找空闲 VT（本机 Xorg 落在 vt2，Wayland 会话落在 vt3）。

验证（`loginctl` 来自 elogind）：

```
$ loginctl list-sessions
   1  111 sddm seat0 tty2 closing no -
   2 1000 h    seat0 tty3 active  no -
$ pgrep -a kwin_wayland
869 /usr/bin/kwin_wayland_wrapper --xwayland
```

## 这台机器上实测（2026-12-06）

Debian 13.7，systemd 257.13 被替换为 elogind 255.17：


```
[FF] Startup finished in 2.46s (22 service(s) launched)
[II] Boot phase done in 2.53s (27 batch(es), up to 4 services in parallel)
● 10-udev is running (PID: 461, daemonised)
● 15-syslog is running (PID: 644)
● 20-dbus is running (PID: 645, 2 processes)
● 22-polkit is running (PID: 646)
● 25-elogind is running (PID: 717, daemonised)
● 25-qemu-guest-agent is running (PID: 648)
● 26-ssh is running (PID: 650)
● 28-avahi is running (PID: 653, 2 processes)
● 30-NetworkManager is running (PID: 662)
● 32-ModemManager is running (PID: 764, daemonised)
● 35-cups is running (PID: 665, 2 processes)
● 36-cups-browsed is running (PID: 666)
● 40-getty-tty1 is running (PID: 669)
● 45-accounts-daemon is running (PID: 670)
● 45-power-profiles-daemon is running (PID: 673)
● 45-switcheroo-control is running (PID: 674)
● 45-udisks2 is running (PID: 675)
● 47-low-memory-monitor is running (PID: 1563)
● 50-cron is running (PID: 679)
● 52-anacron is running (PID: 681)
● 55-sddm is running (PID: 682, 2 processes)
```

冷启动后 7 秒内 SDDM 就把 Plasma (Wayland) 会话拉起来了，
`loginctl` 里能看到 `seat0` 上的 `sddm` greeter 会话（closing）和用户会话（active）。

D-Bus 名逐个核对过（`busctl --system status`），全部在：

```
org.freedesktop.PolicyKit1     polkitd
org.freedesktop.UDisks2        udisksd
org.freedesktop.Accounts       accounts-daemon
org.freedesktop.ModemManager1  ModemManager
org.freedesktop.Avahi          avahi-daemon
org.freedesktop.login1         elogind-daemon
org.freedesktop.NetworkManager NetworkManager
org.freedesktop.UPower         （D-Bus 激活，未移植 unit）
```

cupsd 不注册 well-known name（只在总线上有一个 `:1.x` 连接），所以别拿
`busctl status org.cups.cupsd` 判断它死活，用 `lpstat -r` 才是对的。

验证结果：


- `/proc/1/comm` = `sysxinit`，系统中没有 systemd 进程（`systemd-udevd` 仍来自 udev 包）；
- `busctl --system status org.freedesktop.login1` → `elogind-daemon`；
- `loginctl list-sessions` 正常，`su - h` 得到 `XDG_RUNTIME_DIR=/run/user/1000`，
  会话退出后目录自动清理；
- `dbus`、`udev`、`NetworkManager` + DHCP、`qemu-guest-agent`、tty1 getty、cron 均正常；
- 桌面栈全部由 rc.d 拉起，**不再需要手工 `sudo sddm`**；登录后 plasmashell /
  kwin_wayland 正常，面板、壁纸、浏览器都在；
- 重新登录一次后 `/run/user/1000` 与 `XDG_RUNTIME_DIR` 由 pam_elogind 建立；
- cgroup2 挂在 `/sys/fs/cgroup`，sysXinit 用它跟踪服务进程树；
- `03-sysctl` 应用了 `/usr/lib/sysctl.d/50-default.conf`；
  `net.ipv4.ping_group_range = 0 2147483647`，普通用户 `ping` 不需要
  `cap_net_raw` 也能工作；
- `sysxinit-shutdown -r` 能正常重启。

## 从 systemd 切到 elogind（Debian 13）

### 1. 先评估依赖

```sh
apt-get -s --allow-remove-essential install \
    elogind libpam-elogind sysvinit-core sysv-rc \
    systemd-standalone-sysusers systemd-standalone-tmpfiles \
    systemd-sysv- libpam-systemd-
```

在 trixie 上，`elogind` 与 `systemd` 包直接冲突（`Conflicts: systemd`）。
同时安装 `libpam-elogind` 时，GNOME 可以保留：它依赖的 `logind` 由
`libpam-elogind` 提供。实际会移除的 systemd 相关包：

```
dbus-user-session  gnome-remote-desktop  libnss-systemd  libpam-systemd
systemd            systemd-sysv          systemd-timesyncd
```

同时会安装 `dbus-x11`、`systemd-standalone-sysusers`、
`systemd-standalone-tmpfiles`、`sysvinit-core`、`sysv-rc`、`initscripts` 等。
`udev` 仍保留，它需要 `systemd | systemd-standalone-sysusers`，所以
`systemd-standalone-sysusers` 是必须的；`01-tmpfiles` 调用
`systemd-tmpfiles`，所以 `systemd-standalone-tmpfiles` 也要装。

### 2. systemd-sysv 是 Protected

apt 默认拒绝移除 `systemd-sysv`，需要显式写 `systemd-sysv-` 并加
`--allow-remove-essential`：

```sh
apt-get -y --allow-remove-essential install \
    elogind libpam-elogind sysvinit-core sysv-rc \
    systemd-standalone-sysusers systemd-standalone-tmpfiles \
    systemd-sysv- libpam-systemd-
```

另外，systemd 包的 `prerm` 会在“systemd 仍是活动 init”时拒绝删除：

```sh
systemd is the active init system, please switch to another before removing systemd.
```

在已经建好快照、确认要替换 PID 1 的前提下，可以临时把
`/var/lib/dpkg/info/systemd.prerm` 里的检查改成 `if false; then`，删完后再重启。
本机就是这么做的（原始 prerm 备份在 `/root/pre-sysxinit-backup/`）。

### 3. 避免 elogind 在 systemd 下抢跑

包安装期间先放一个临时的 `policy-rc.d`：

```sh
printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d
chmod +x /usr/sbin/policy-rc.d
```

否则 `libpam-elogind`/`elogind` 的 postinst 可能尝试启动 elogind，而
`systemd-logind` 还占着 `org.freedesktop.login1`。装完、重启前删除：

```sh
rm -f /usr/sbin/policy-rc.d
```

### 4. PAM 与 NSS

`libpam-systemd` 移除、`libpam-elogind` 安装后，`pam-auth-update` 会自动把
`pam_elogind.so` 写进 `/etc/pam.d/common-session`，并从 `nsswitch.conf`
清掉 `systemd` 的 NSS 项。检查：

```sh
grep pam_elogind /etc/pam.d/common-session
grep -E '^(passwd|group|shadow|gshadow):' /etc/nsswitch.conf
```

### 5. 不要同时运行 systemd-logind 和 elogind

两者提供同一个 D-Bus 名 `org.freedesktop.login1`，只能有一个。切到 sysXinit
并重启后，systemd-logind 不会存在；`25-elogind` 在 `20-dbus` 之后启动。

## elogind 服务脚本要点

`distros/debian/rc.d/25-elogind`：

- `TUX-Requires: 20-dbus`，并且脚本里显式等待 `/run/dbus/system_bus_socket`：
  20-dbus 是 simple 服务，fork 返回不代表 socket 已就绪，elogind 抢跑会直接退出；
- `TUX-Exec: elogind`：elogind 的进程名是 `elogind-daemon`，但 `/proc/<pid>/exe`
  是 `/usr/libexec/elogind`，`TUX-Exec` 用可执行文件路径匹配；
- elogind 会把自己移到根 cgroup（`CGroup=/`），所以 supervisor 在
  cgroup/session 都为空时必须回退到 `TUX-Exec` 查找（已修，见下）；
- `stop)` 用 `pkill -x elogind-daemon`。

## 没能移植的部分

* `systemd-journald` → 日志改为 `/var/log/sysxinit.log` + `/var/log/sysxinit/<服务>.log`，
  再配 busybox syslogd 写 `/var/log/syslog`。
* **`.timer` 单元**不再有调度器，交给 `50-cron`：`/etc/cron.daily|weekly|monthly`
  由 cron 负责（logrotate、man-db、apt-compat 都在里面），`52-anacron` 补跑错过的周期。
  `apt-daily.timer`、`fstrim.timer`、`fwupd-refresh.timer` 这类没有对应 cron 脚本的，
  需要时自己往 `/etc/cron.d/` 写一条。
* **`.socket` 单元**（`cups.socket`、`avahi-daemon.socket`）：没有 socket 激活，
  对应守护进程直接常驻（`35-cups`、`28-avahi`）。
* user session 的 systemd 部分、`systemd-userdbd`、`systemd-pstore`。
* `systemd-timesyncd` 已随 systemd 移除；需要时间同步时装 `chrony` 或 `openntpd`。
* 依赖 systemd 专有激活方式（`LISTEN_FDS`、`sd_notify` 对端）的服务。
* cgroup v2 资源限制（`MemoryMax=` 等）尚未实现；目前只用 cgroup 做进程跟踪。

以下 unit 是**故意没移植**的（不是漏了）：

| unit | 原因 |
|------|------|
| `smartmontools.service` | 原 unit 有 `ConditionVirtualization=no`，在虚机里本来就不会跑 |
| `e2scrub_reap.service` / `e2scrub_all.timer` | 面向 LVM 快照，本机根分区不是 LVM |
| `grub-common.service` | 只在 suspend/hibernate 前后 unset `recordfail`，本机不挂起 |
| `networking.service` / `wpa_supplicant.service` | 网络由 `30-NetworkManager` 全权接管，再启会打架 |
| `systemd-pstore.service` | 需要 systemd 自己的 pstore 解析器 |


**已经不需要“没法移植”的项**：`systemd-logind` 由 elogind 接管，seat/session、
`/run/user/$UID`、`pam_elogind` 都正常。图形界面本身仍需要显示管理器；
本机的 `rc.d` 只启动了 tty1 getty，没有启动 gdm3。

## 移植踩到的坑（全是真机启动才暴露的）

| # | 现象 | 根因 | 修法 |
|---|------|------|------|
| 1 | 起不来，`Kernel panic - Attempted to kill init!` | 内核用 `ro` 启动根分区，systemd 会自己 remount rw，我们不会 → 建日志目录失败 → init 返回 1 → PID 1 退出 | init 里加 `remount_root_rw()`（挂载前后各试一次） |
| 2 | 任何致命错误都会把机器变 panic | PID 1 退出 = 内核 panic | 致命错误改走**应急 shell**，`exit` 会 re-exec init 重试 |
| 3 | **控制台登录永远失败，密码敲一个字符就提交** | initramfs 起的 `plymouthd` 一直活着，把控制台留在 raw 模式 | 新增 `05-plymouth-quit`：`plymouth --quit` → `pkill plymouthd` → `chvt 1` → `stty sane` |
| 4 | 守护进程会跟 getty 抢键盘 | 服务继承了 init 的 `stdin=/dev/console` | `process::spawn` 默认把 stdin 指向 `/dev/null` |
| 5 | 登录提示被日志冲得七零八落，pam 报错看不到 | 没有 syslog 守护进程时 glibc 的 `syslog()` 会回退写 `/dev/console` | 新增 `15-syslog`（busybox syslogd，落 `/var/log/syslog`） |
| 6 | `--dry-run` 会把启动日志清空 | 它读到了内核参数 `sysxinit.log=`，于是打开了同一个文件并 truncate | dry-run 不再碰任何文件 |
| 7 | dbus 起不来：`Failed to bind socket ... Permission denied` | `dbus-daemon --system` 会按 `system.conf` 自己降权，再套 `setpriv` 反而没权限 | 直接以 root 启动，让 dbus 自己降权 |
| 8 | qemu-guest-agent 反复重启直到放弃 | virtio 端口节点还没被 udev 建出来 | 脚本里等 `/dev/virtio-ports/...` 出现再 exec |
| 9 | 注销一次之后 tty1 再也没有登录提示 | 会话残留被“守护化”启发式误认为 agetty 还在 | `TUX-Daemonise: no`：主进程退出即结束，先清残留再重启 |
| 10 | 改了 `TUX-*` 指令 `initctl reload` 不生效 | reload 原先只加载**新增**服务 | reload 现在也会重新解析已有服务（保留运行时状态） |
| 11 | elogind 首次启动 `Failed to connect to system bus` | `20-dbus` fork 后 socket 尚未就绪 | `25-elogind` 等待 `/run/dbus/system_bus_socket` |
| 12 | elogind 明明在跑，`initctl status` 却显示 `exited` | elogind 把自己移到根 cgroup，cgroup 为空时旧逻辑直接判定死亡 | cgroup/session 都为空时回退到 `TUX-Exec` 查找 |
| 13 | 普通用户 `ping` 报 `missing cap_net_raw+p capability or setuid`，root 正常 | systemd 被移除后 `systemd-sysctl.service` 也没了，`net.ipv4.ping_group_range` 停在默认 `1 0`；`iputils-ping` 的 .deb 不带 file capability | 新增 `03-sysctl` 执行 `sysctl -e --system`，让 `50-default.conf` 生效 |
| 14 | `22-polkit` 状态是"重试 5 次后放弃"，可 `polkitd` 明明在跑 | polkitd/ModemManager 抢不到 D-Bus 名就**退出 0**，init 以为服务正常结束 | 两个脚本都加 `TUX-Exec:`，让 init 按可执行文件名认出守护进程（同 `10-udev`） |
| 15 | 开机后 `35-cups` 在跑但 `lpstat` 连不上，`47-low-memory-monitor` 直接退出 0 | 两个都是 `Type=dbus`，起来时系统总线 socket 还没建好；`/proc/pressure` 也是早期才出现 | 脚本里等 `/run/dbus/system_bus_socket` 和 `/proc/pressure/memory` 各最多 15–20 秒 |
| 16 | 移植完发现系统里有两个 sddm、两个 Xorg | 之前手工 `sudo sddm` 起的那个和 rc.d 拉起的同时存在 | 先 `pkill sddm` 清掉手工实例，再由 init 统一托管（`TUX-Restart: always`） |
