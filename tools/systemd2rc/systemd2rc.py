#!/usr/bin/env python3
"""systemd2rc — 把 systemd 单元批量转换成 sysXinit 的 /etc/rc.d 服务脚本。

设计取向：
  * 纯文本处理，不要求（也绝不接触）一个正在运行的 systemd；
  * 默认只转「这台机器上启用过」的单元，读 */systemd/system/*.target.wants/；
  * 生成的脚本带 * 指令，直接丢进 /etc/rc.d 即可；
  * 拿不准的东西进报告，不悄悄生成一个起不来的脚本。

    systemd2rc.py --dry-run                 # 看计划
    sudo systemd2rc.py --install            # 生成并装进 /etc/rc.d
    systemd2rc.py --root /tmp/snap --out ./rc.d   # 对着离线快照转

细节见同目录 README.md。
"""

from __future__ import annotations

import argparse
import datetime
import fnmatch
import os
import re
import shlex
import stat
import sys

# --------------------------------------------------------------------------
# 表：这些是工具的知识库，改这里比改代码逻辑更常见
# --------------------------------------------------------------------------

#: 单元搜索顺序（与 systemd 一致，越靠前优先级越高）
DEFAULT_UNIT_DIRS = [
    "/etc/systemd/system",
    "/run/systemd/system",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
]

#: 配置目录（启用关系、Alias 都在这里）
DEFAULT_CONFIG_DIRS = ["/etc/systemd/system", "/run/systemd/system"]

#: 一律不转换：要么已被手写服务取代，要么没有对应物
SKIP_UNITS = {
    "systemd-journald.service": "journald 不存在：日志由 init 落到 /var/log/sysxinit/",
    "systemd-journald-audit.socket": "socket 单元不适配",
    "systemd-journald-dev-log.socket": "socket 单元不适配",
    "systemd-logind.service": "由 elogind 取代（同一个 org.freedesktop.login1）",
    "systemd-userdbd.service": "systemd 专有 NSS 服务",
    "systemd-pstore.service": "systemd 专有的 pstore 解析器",
    "systemd-timesyncd.service": "随 systemd 废除；要时间同步请装 chrony/openntpd",
    "systemd-machine-id-commit.service": "systemd 专有",
    "systemd-firstboot.service": "systemd 专有",
    "systemd-ask-password-console.service": "systemd 专有",
    "systemd-ask-password-wall.service": "systemd 专有",
    "systemd-update-utmp.service": "没有 utmp 消费者；wtmpdb 另见 09-wtmpdb",
    "systemd-update-utmp-runlevel.service": "没有 runlevel 概念",
    "systemd-update-done.service": "仅记账，无实际动作",
    "systemd-boot-system-token.service": "systemd-boot 专有",
    "systemd-udevd-control.socket": "socket 单元：udevd 由 10-udev 常驻",
    "systemd-udevd-kernel.socket": "socket 单元：udevd 由 10-udev 常驻",
    "dbus.socket": "socket 单元：20-dbus 常驻，不需要激活",
    "sshd-keygen.service": "主机密钥生成已内联进 ssh 服务脚本",
    "packagekit-offline-update.service": "要靠 systemd 的 offline-update 机制；需要时用 pkcon 手动跑",
    "ssh.socket": "socket 单元：sshd 常驻监听，不需要激活",
    "cups.path": "path 单元：没有 systemd 的 path 监视，cupsd 常驻即可",
    "cups.socket": "socket 单元：cupsd 常驻监听",
}

#: 仓库里已有的手写服务。被依赖时直接引用它的文件名（本工具不再生成一份）
EXTERNAL_SERVICES = {
    "elogind.service": "25-elogind",
    "plymouth-quit.service": "05-plymouth-quit",
}

#: 这些单元被别的东西取代了：依赖它们的地方要重定向到替代者
ALIAS_REDIRECT = {
    "systemd-logind.service": "elogind.service",
    "dbus.socket": "dbus.service",
    "systemd-udevd-kernel.socket": "systemd-udevd.service",
    "systemd-udevd-control.socket": "systemd-udevd.service",
}

#: glob 形式的跳过规则
SKIP_GLOBS = [
    "*-wait-online.service",          # 依赖 network-online.target，rc.d 没有这个里程碑
    "dbus-org.*.service",             # D-Bus 激活别名
    "dbus-fi.*.service",
    "systemd-fsck*",
    "systemd-remount-fs.service",
    "systemd-modules-load.service",   # 内核模块在 init 的挂载阶段处理
    "e2scrub_reap.service",           # 面向 LVM 快照，非 LVM 根分区无意义
    "e2scrub_all.timer",
    "plymouth-*.service",             # 05-plymouth-quit 手写取代
    "drkonqi-coredump-processor@*.service",
    "*-coredump-processor@*.service",  # 没有 systemd-coredump 就没有上游
]

#: 目标 → 分带（band）。分带决定「粗粒度先后」，同带内按依赖拓扑排序后逐个编号。
TARGET_BAND = {
    "sysinit.target": "sysinit",
    "basic.target": "basic",
    "multi-user.target": "multi-user",
    "network.target": "multi-user",
    "network-online.target": "multi-user",
    "printer.target": "multi-user",
    "bluetooth.target": "multi-user",
    "default.target": "multi-user",
    "graphical.target": "graphical",
    "display-manager.service": "display-manager",
    "timers.target": "timers",
}
DEFAULT_BAND = "multi-user"

#: 分带顺序（编号区间按每带实际服务数动态分配，见 assign_numbers）
BAND_ORDER = ["sysinit", "basic", "multi-user", "graphical", "display-manager", "timers"]

#: 每个带至少留这么多槽，方便事后手工插服务
BAND_MIN_WIDTH = {
    "sysinit": 19,
    "basic": 10,
    "multi-user": 20,
    "graphical": 10,
    "display-manager": 5,
    "timers": 10,
}

#: quirks 是这个工具真正的价值：把「照抄 ExecStart 会翻车」的地方固化下来。
#:
#:   exec / exec_args / drop_args   覆盖或修正命令行
#:   rename     生成文件名（默认取单元名去掉 .service）
#:   exec_match   声明 Exec，让 init 认得守护化后的进程
#:   type/restart/daemonise/start_timeout   覆盖同名指令
#:   pre        exec 之前要跑的 shell 片段（建目录、等设备、自检）
#:   wait_dbus  自动等 /run/dbus/system_bus_socket
#:   self_drop  进程自己降权，不能套 setpriv
#:   stop_name  stop 分支 pkill -x 用的名字（默认按可执行文件名猜）
#:   stage      覆盖阶段
#:   notes      写进脚本头部
QUIRKS = {
    "systemd-udevd.service": dict(
        rename="udev", band="sysinit", restart="always",
        exec=["/usr/lib/systemd/systemd-udevd", "--daemon", "--resolve-names=early"],
        exec_match="systemd-udevd", stop_name="systemd-udevd",
        pre=["mkdir -p /run/udev /dev/.udev"],
        notes=["udevd 用 --daemon 自己 setsid，靠 Exec 继续跟踪。"]),
    "systemd-udev-trigger.service": dict(
        rename="udev-trigger", band="sysinit",
        pre=['i=0',
             'while [ "$i" -lt 100 ]; do /usr/bin/udevadm settle --timeout=1 >/dev/null 2>&1 && break; sleep 0.1; i=$((i + 1)); done',
             'pgrep -x systemd-udevd >/dev/null 2>&1 || echo "warning: udevd is not running" >&2'],
        notes=["原本靠 systemd-udevd-kernel.socket 激活；这里先等 udevd 起来再重放设备事件。"]),
    "systemd-hwdb-update.service": dict(rename="hwdb-update", band="sysinit",
        notes=["udevd 之前更新硬件数据库；已有缓存时会很快返回。"]),
    "wtmpdb-update-boot.service": dict(rename="wtmpdb", band="basic",
        notes=["记一条 boot 到 /var/log/wtmp.db，否则 last reboot 里看不到这次启动。"]),
    "systemd-tmpfiles-setup.service": dict(
        rename="tmpfiles", band="sysinit", type="oneshot",
        exec=["/usr/bin/systemd-tmpfiles", "--create"],
        notes=["没有 systemd，/run 下的运行时目录得自己造。"]),
    "systemd-sysctl.service": dict(
        rename="sysctl", band="sysinit", type="oneshot",
        exec=["/usr/sbin/sysctl", "-e", "--system"],
        notes=["取代 systemd-sysctl；缺了它 net.ipv4.ping_group_range 会退回 1 0。"]),
    "dbus.service": dict(
        rename="dbus", band="multi-user",
        exec=["/usr/bin/dbus-daemon", "--system", "--nofork", "--nopidfile"],
        self_drop=True, stop_name="dbus-daemon",
        pre=["mkdir -p /run/dbus",
             "chown messagebus:messagebus /run/dbus 2>/dev/null",
             "rm -f /run/dbus/pid /run/dbus/system_bus_socket"],
        notes=["dbus-daemon --system 按 system.conf 自己降权，不要再套 setpriv；",
               "也不能带 --systemd-activation（那是 systemd 的 socket 激活）。"]),
    "elogind.service": dict(
        exec=["/usr/libexec/elogind", "-D"], exec_match="elogind",
        wait_dbus=True, stop_name="elogind-daemon",
        notes=["elogind 接管 org.freedesktop.login1；绝对不要同时起 systemd-logind。"]),
    "NetworkManager.service": dict(
        exec_args=["--no-daemon"], wait_dbus=True,
        stop_name="NetworkManager", restart="on-failure"),
    "ModemManager.service": dict(
        wait_dbus=True, exec_match="ModemManager", stop_name="ModemManager"),
    "polkit.service": dict(
        rename="polkit", wait_dbus=True, exec_match="polkitd", stop_name="polkitd",
        notes=["polkitd 自己从 root 降权，不要再套 setpriv。"]),
    "accounts-daemon.service": dict(wait_dbus=True),
    "power-profiles-daemon.service": dict(wait_dbus=True),
    "switcheroo-control.service": dict(wait_dbus=True),
    "udisks2.service": dict(wait_dbus=True, stop_name="udisksd"),
    "low-memory-monitor.service": dict(
        wait_dbus=True,
        pre=['i=0',
             'while [ ! -e /proc/pressure/memory ] && [ "$i" -lt 200 ]; do sleep 0.1; i=$((i + 1)); done',
             '[ -e /proc/pressure/memory ] || exit 0'],
        notes=["/proc/pressure 是内核早期才建好的，等它出现再起。"]),
    "cups.service": dict(
        exec_args=["-f"], wait_dbus=True, stop_name="cupsd",
        pre=["mkdir -p /run/cups /var/spool/cups/tmp"],
        notes=["原本是 cups.socket 激活 + Type=notify；这里 -f 前台常驻。"]),
    "cups-browsed.service": dict(stop_name="cups-browsed"),
    "avahi-daemon.service": dict(
        exec_args=["-s"], wait_dbus=True, stop_name="avahi-daemon",
        notes=["没有 avahi-daemon.socket，直接常驻；-s 把日志交给 syslog。"]),
    "bluetooth.service": dict(
        exec_args=["-n"], wait_dbus=True, stop_name="bluetoothd",
        notes=["-n 是 nodetach：bluetoothd 默认自己 fork，这里必须留在前台。"]),
    "ssh.service": dict(
        rename="ssh", stop_name="sshd",
        pre=['[ -e /etc/ssh/sshd_not_to_be_run ] && exit 0',
             'mkdir -p /run/sshd', 'chmod 0755 /run/sshd',
             '[ -x /usr/bin/ssh-keygen ] && /usr/bin/ssh-keygen -A >/dev/null 2>&1'],
        # sshd -t 由 unit 自带的 ExecStartPre 负责，这里不重复
        notes=["sshd-keygen.service 的活在这里补上；/run/sshd 原本由 RuntimeDirectory= 建。"]),
    "cron.service": dict(exec_args=["-f"], stop_name="cron"),
    "anacron.service": dict(exec_args=["-d", "-q"], stop_name="anacron"),
    "qemu-guest-agent.service": dict(
        stop_name="qemu-ga",
        pre=['i=0',
             'while [ ! -e /dev/virtio-ports/org.qemu.guest_agent.0 ] && [ "$i" -lt 150 ]; do sleep 0.1; i=$((i + 1)); done'],
        notes=["virtio 端口节点要先被 udev 建出来。"]),
    "sddm.service": dict(
        rename="sddm", band="display-manager", restart="always", stop_name="sddm",
        require=["elogind.service"],
        pre=["mkdir -p /var/lib/sddm /run/sddm",
             "chown sddm:sddm /var/lib/sddm /run/sddm 2>/dev/null"],
        notes=["display-manager.service 指向它；sddm 要通过 login1 抢 seat，所以硬依赖 elogind。"]),
    "getty@.service": dict(
        type="simple", daemonise="no", restart="always", stop_name="agetty",
        exec=["/sbin/agetty", "-L", "38400", "%I", "linux"],
        notes=["Daemonise: no —— agetty 退出就是这次登录结束，要 init 重新拉起。"]),
    "smartmontools.service": dict(
        notes=["原 unit 有 ConditionVirtualization=no：虚机里不跑，脚本里自行判断。"]),
}

#: 调用这些命令的单元在 sysxinit 下必然失败（它们要和一个 systemd 说话）
SYSTEMD_ONLY_BINS = {
    "systemctl": "调用 systemctl 拉别的服务，sysxinit 下没有服务管理器可谈",
    "systemd-run": "调用 systemd-run，sysxinit 下不存在",
    "journalctl": "调用 journalctl，本机没有 journald",
    "systemd-notify": "sd_notify 没有对端",
    "loginctl": "调用 loginctl，需要 systemd-logind（本机是 elogind，接口不同）",
}

#: 会自己 fork/降权，不能套 setpriv
SELF_DROPPING = {"dbus.service", "polkit.service", "avahi-daemon.service",
                 "bluetooth.service", "cups.service", "ModemManager.service",
                 "elogind.service"}

WEEKDAY = {"mon": 1, "tue": 2, "wed": 3, "thu": 4, "fri": 5, "sat": 6, "sun": 0}
WEEKDAY_REV = {v: k for k, v in WEEKDAY.items()}


# --------------------------------------------------------------------------
# unit 解析
# --------------------------------------------------------------------------

class UnitError(Exception):
    pass


def split_words(value: str) -> list[str]:
    """按 systemd 风格切词（引号 + 反斜杠）。"""
    try:
        return shlex.split(value, posix=True)
    except ValueError:
        return value.split()


def expand_specifiers(value: str, unit: str, instance: str = "") -> str:
    base = unit.rsplit(".", 1)[0]
    prefix = base.split("@", 1)[0]
    table = {
        "%n": unit, "%N": base, "%p": prefix, "%P": prefix,
        "%i": instance, "%I": instance,
        "%f": ("/" + instance.replace("-", "/")) if instance else "/",
        "%t": "/run", "%S": "/var/lib", "%C": "/var/cache", "%L": "/var/log",
        "%E": "/etc", "%T": "/tmp", "%V": "/var/tmp",
        "%h": "/root", "%u": "root", "%U": "0", "%s": "/bin/sh",
        "%H": "debian", "%m": "0123456789abcdef", "%b": "0123456789abcdef",
    }
    out = value.replace("%%", "\x00")
    for key in sorted(table, key=len, reverse=True):
        out = out.replace(key, table[key])
    return out.replace("\x00", "%")


def parse_exec(value: str, unit: Unit, instance: str = ""):
    """解析一条 Exec*=，返回 (argv, ignore_fail)。"""
    value = expand_specifiers(value.strip(), unit.name, instance)
    ignore = False
    flags = ""
    while value and value[0] in "@-+!:":
        c = value[0]
        if c == "-":
            ignore = True
        else:
            flags += c
        value = value[1:]
    argv = split_words(value)
    if "@" in flags and len(argv) >= 2:
        argv = argv[1:]          # 第一个词只是 argv[0]
    return argv, ignore


class Unit:
    """解析后的 unit 文件，保留重复键的顺序。"""

    def __init__(self, name: str, path: str):
        self.name = name
        self.path = path
        self.sections: dict[str, list[tuple[str, str]]] = {}
        self._parse()

    @classmethod
    def synthetic(cls, name: str, description: str = "") -> "Unit":
        """没有 unit 文件时凭空造一个（模板来自已卸载的 systemd 包，见 getty@）。"""
        unit = cls.__new__(cls)
        unit.name = name
        unit.path = "<synthetic>"
        unit.sections = {"Unit": [("Description", description)]} if description else {}
        return unit

    def _parse(self):
        try:
            with open(self.path, encoding="utf-8", errors="replace") as fh:
                raw = fh.read()
        except OSError as exc:
            raise UnitError("读不了 %s: %s" % (self.path, exc))

        lines, buf = [], ""
        for line in raw.splitlines():
            if buf:
                line = buf + line.strip()
                buf = ""
            if line.endswith("\\"):
                buf = line[:-1].rstrip() + " "
                continue
            lines.append(line)
        if buf:
            lines.append(buf)

        section = None
        for line in lines:
            s = line.strip()
            if not s or s[0] in "#;":
                continue
            if s.startswith("[") and s.endswith("]"):
                section = s[1:-1]
                self.sections.setdefault(section, [])
                continue
            if section is None or "=" not in s:
                continue
            key, _, val = s.partition("=")
            key, val = key.strip(), val.strip()
            if val == "":
                self.sections[section] = [(k, v) for k, v in self.sections[section] if k != key]
                continue
            self.sections[section].append((key, val))

    # -- 取值 -----------------------------------------------------------
    def get(self, section: str, key: str, default=None):
        for k, v in reversed(self.sections.get(section, [])):
            if k == key:
                return v
        return default

    def get_all(self, section: str, key: str) -> list[str]:
        return [v for k, v in self.sections.get(section, []) if k == key]

    def get_list(self, section: str, *keys: str) -> list[str]:
        out = []
        for key in keys:
            for value in self.get_all(section, key):
                out.extend(split_words(value))
        return out

    @property
    def description(self) -> str:
        return self.get("Unit", "Description", "") or ""

    @property
    def kind(self) -> str:
        return self.name.rsplit(".", 1)[-1]

    def __repr__(self):
        return "<Unit %s>" % self.name


# --------------------------------------------------------------------------
# 单元发现
# --------------------------------------------------------------------------

class UnitSet:
    def __init__(self, root: str = "/", unit_dirs=None, config_dirs=None):
        self.root = "" if root in ("", "/") else root.rstrip("/")
        self.unit_dirs = unit_dirs or DEFAULT_UNIT_DIRS
        self.config_dirs = config_dirs or DEFAULT_CONFIG_DIRS
        self._cache: dict[str, Unit | None] = {}

    def resolve(self, path: str) -> str:
        if not self.root:
            return path
        return os.path.join(self.root, path.lstrip("/"))

    @staticmethod
    def _is_mask_link(path: str) -> bool:
        cur, seen = path, 0
        while os.path.islink(cur) and seen < 10:
            target = os.readlink(cur)
            if os.path.normpath(target) == os.devnull:
                return True
            cur = target if os.path.isabs(target) else os.path.join(os.path.dirname(cur), target)
            seen += 1
        return False

    def _realpath(self, path: str) -> str:
        """解析符号链接；对绝对目标按 --root 重定位（快照里链接指向 /usr/lib/...）。"""
        seen = 0
        while os.path.islink(path) and seen < 10:
            target = os.readlink(path)
            if os.path.isabs(target):
                path = self.resolve(target)
            else:
                path = os.path.join(os.path.dirname(path), target)
            seen += 1
        return os.path.normpath(path)

    def find(self, name: str) -> Unit | None:
        if name in self._cache:
            return self._cache[name]
        unit = None
        for d in self.unit_dirs:
            candidate = os.path.join(self.resolve(d), name)
            if os.path.lexists(candidate):
                if self._is_mask_link(candidate):
                    unit = None
                else:
                    unit = Unit(name, self._realpath(candidate))
                break
        else:
            # 模板单元：getty@tty1.service 找不到时回退到 getty@.service
            if "@" in name:
                template = name.split("@", 1)[0] + "@." + name.rsplit(".", 1)[-1]
                if template != name:
                    found = self.find(template)
                    if found is not None:
                        unit = Unit(name, found.path)
                        unit.sections = found.sections
        self._cache[name] = unit
        return unit

    def canonical(self, name: str) -> str:
        """若是 Alias（指向别的单元的符号链接），返回真实单元名。"""
        for d in self.unit_dirs:
            candidate = os.path.join(self.resolve(d), name)
            if os.path.lexists(candidate):
                real = self._realpath(candidate)
                base = os.path.basename(real)
                if base != name and os.path.isfile(real):
                    return base
                return name
        return name

    def is_masked(self, name: str) -> bool:
        for d in self.unit_dirs:
            candidate = os.path.join(self.resolve(d), name)
            if os.path.lexists(candidate):
                return self._is_mask_link(candidate)
        return False

    def enabled_units(self) -> dict[str, str]:
        """扫描所有搜索目录下的 *.wants / *.requires，返回 {unit: target}。

        systemd 的启用状态本来就是「搜索路径里存在符号链接」，所以 /usr/lib、/lib
        下随包附带的 wants 也算数（dbus.service、systemd-tmpfiles-setup 就在那儿）。
        """
        found: dict[str, str] = {}
        seen_dirs = []
        for base in self.config_dirs + self.unit_dirs:
            if base not in seen_dirs:
                seen_dirs.append(base)
        for base in seen_dirs:
            bdir = self.resolve(base)
            if not os.path.isdir(bdir):
                continue
            for entry in sorted(os.listdir(bdir)):
                if not (entry.endswith(".wants") or entry.endswith(".requires")):
                    continue
                target = entry.rsplit(".", 1)[0]
                sub = os.path.join(bdir, entry)
                if not os.path.isdir(sub):
                    continue
                for link in sorted(os.listdir(sub)):
                    if link.endswith(".service"):
                        found.setdefault(link, target)
        return found

    def enabled_timers(self) -> dict[str, str]:
        """启用过的 *.timer（和 service 一样，看 *.wants 里的链接）。"""
        found: dict[str, str] = {}
        for base in self.config_dirs + self.unit_dirs:
            bdir = self.resolve(base)
            if not os.path.isdir(bdir):
                continue
            for entry in sorted(os.listdir(bdir)):
                if not (entry.endswith(".wants") or entry.endswith(".requires")):
                    continue
                sub = os.path.join(bdir, entry)
                if not os.path.isdir(sub):
                    continue
                for link in sorted(os.listdir(sub)):
                    if link.endswith(".timer"):
                        found.setdefault(link, entry.rsplit(".", 1)[0])
        return found

    def all_units(self, kind: str = ".service") -> list[str]:
        names = set()
        for d in self.unit_dirs:
            bdir = self.resolve(d)
            if not os.path.isdir(bdir):
                continue
            for entry in os.listdir(bdir):
                if entry.endswith(kind):
                    names.add(entry)
        return sorted(names)


# --------------------------------------------------------------------------
# 生成结果
# --------------------------------------------------------------------------

class Skip(Exception):
    def __init__(self, reason: str):
        self.reason = reason
        super().__init__(reason)


# 指令名（不带前缀）。注释行若以这些名字加 `:` / `=` 开头，会被 init 当成真指令解析，
# 所以生成注释时要改写成人话。
KNOWN_DIRECTIVES = (
    "Restart", "Type", "Requires", "After", "Before", "Environment", "Args",
    "Exec", "Start-Timeout", "Restart-Delay", "Max-Restarts", "Daemonise",
    "Daemonize", "Setsid", "Watchdog-Sec", "Pid-File", "Description",
    "Documentation",
)
DIRECTIVE_RE = re.compile(
    r"^(\s*#\s*)(%s)(\s*[:=])"
    % "|".join(sorted(KNOWN_DIRECTIVES, key=len, reverse=True)),
    re.IGNORECASE | re.MULTILINE,
)


def sanitize_comment(line: str) -> str:
    """把以指令名开头的注释行改写成人话，避免被 init 当成指令。"""
    return DIRECTIVE_RE.sub(lambda m: m.group(1) + m.group(2) + " 设为 ", line)


class RcScript:
    def warn(self, message: str):
        if message not in self.warnings:
            self.warnings.append(message)

    def __init__(self, unit: Unit, name: str):
        self.unit = unit
        self.name = name
        self.band = DEFAULT_BAND
        self.number = None
        self.svc_type = "simple"
        self.restart = None
        self.header: list[str] = []     # "# ..." 指令行
        self.leading: list[str] = []    # 头部普通注释
        self.body: list[str] = []       # stop 分支之后的正文
        self.stop_cmds: list[str] = []
        self.warnings: list[str] = []
        self.deps_after: list[str] = []     # 单元名
        self.deps_requires: list[str] = []

    @property
    def filename(self) -> str:
        return "%02d-%s" % (self.number, self.name) if self.number is not None else self.name

    def render(self) -> str:
        out = ["#!/bin/sh"]
        out.extend(self.header)
        if self.leading:
            out.append("#")
            seen = set()
            for line in (sanitize_comment(l) for l in self.leading):
                if line not in seen:          # 同一理由可能被 After/Requires 各触发一次
                    seen.add(line)
                    out.append(line)
        out.extend(["", 'case "$1" in', "    stop)"])
        if self.stop_cmds:
            out.extend("        " + c for c in self.stop_cmds)
        out.append("        exit 0")
        out.extend(["        ;;", "esac"])
        if self.body:
            out.append("")
            out.extend(self.body)
        out.append("")
        return "\n".join(out)


# --------------------------------------------------------------------------
# 转换器
# --------------------------------------------------------------------------

class Converter:
    def __init__(self, units: UnitSet, opts):
        self.units = units
        self.opts = opts
        self.instance = ""

    # -- 单一单元 --------------------------------------------------------
    def convert(self, name: str, target: str) -> RcScript:
        if name in SKIP_UNITS:
            raise Skip(SKIP_UNITS[name])
        for pattern in SKIP_GLOBS:
            if fnmatch.fnmatch(name, pattern):
                raise Skip("跳过规则 %s" % pattern)
        if self.units.is_masked(name):
            raise Skip("被 mask 了（指向 /dev/null）")
        if name.endswith("@.service"):
            raise Skip("模板单元，需要 --instantiate foo@实例")

        canonical = self.units.canonical(name)
        unit = self.units.find(canonical)
        if unit is None:
            # 启用链接悬空：unit 文件随包消失（典型是 systemd 自带的 getty@.service）
            template = canonical.split("@", 1)[0] + "@.service" if "@" in canonical else canonical
            quirk = QUIRKS.get(canonical) or QUIRKS.get(template) or {}
            if quirk.get("exec"):
                unit = Unit.synthetic(canonical, quirk.get("description", ""))
            else:
                raise Skip("unit 文件不存在（启用链接悬空，或所在包已卸载）")
        if unit.kind != "service":
            raise Skip("不是 .service 单元")

        if "@" in unit.name:
            self.instance = unit.name.split("@", 1)[1].rsplit(".", 1)[0]
        else:
            self.instance = ""
        template_name = unit.name.split("@", 1)[0] + "@.service" if "@" in unit.name else unit.name
        quirk = QUIRKS.get(unit.name) or QUIRKS.get(template_name) or {}
        if quirk.get("skip"):
            raise Skip(quirk["skip"])

        if unit.get("Service", "ExecStart") is None and "exec" not in quirk:
            raise Skip("没有 ExecStart，也没有已知特例")
        # 调用 systemd 运行时命令的单元，转换过来只会失败
        for directive in ("ExecStart", "ExecStartPre", "ExecStartPost"):
            for value in unit.get_all("Service", directive):
                argv, _ = parse_exec(value, unit, self.instance)
                if not argv:
                    continue
                prog = os.path.basename(argv[0])
                if prog in SYSTEMD_ONLY_BINS:
                    raise Skip("%s 用了 %s：%s" % (directive, prog, SYSTEMD_ONLY_BINS[prog]))

        # 只在 initramfs 里跑的东西（ConditionPathExists=/etc/initrd-release）没有意义
        for value in unit.get_all("Unit", "ConditionPathExists"):
            if value.strip() == "/etc/initrd-release":
                raise Skip("只在 initramfs 里运行")
        if unit.get("Unit", "DefaultDependencies") == "no" and unit.name.endswith("-initrd.service"):
            raise Skip("initrd 专用单元")

        name_ = quirk.get("rename") or unit.name.rsplit(".", 1)[0]
        if "@" in name_:
            # 实例单元：getty@tty1 → getty-tty1
            base, instance = name_.split("@", 1)
            name_ = base if not instance else "%s-%s" % (base, instance)
        script = RcScript(unit, name_)
        script.band = quirk.get("band") or TARGET_BAND.get(target, DEFAULT_BAND)

        # 对着 --root 操作时，顺手检查可执行文件在不在（debootstrap 出来的基座常常缺包）
        if self.units.root:
            for directive in ("ExecStart", "ExecStartPre"):
                for value in unit.get_all("Service", directive):
                    argv, _ = parse_exec(value, unit, self.instance)
                    if not argv or not argv[0].startswith("/"):
                        continue
                    if not os.path.exists(self.units.resolve(argv[0])):
                        script.warn("%s 的可执行文件 %s 在目标里不存在（包没装？）"
                                    % (directive, argv[0]))
        script.svc_type = quirk.get("type") or self._map_type(script, unit)
        script.restart = quirk.get("restart") or self._map_restart(script, unit)

        # ---- 头部注释 ----
        script.leading.append("# 由 systemd2rc 从 %s 生成（%s）"
                              % (unit.name, datetime.date.today().isoformat()))
        if unit.description:
            script.leading.append("# " + unit.description)
        for note in quirk.get("notes", []):
            script.leading.append("# " + note)
        if unit.path.startswith(self.units.resolve("/etc")):
            script.leading.append("# 注意：这是 /etc 下的覆盖版本，不是发行版原件")

        # ---- 指令 ----
        self._emit_directives(script, unit, quirk)
        self._emit_body(script, unit, quirk)
        self._emit_stop(script, unit, quirk)

        # ---- 依赖（名字回填在 finalize 里做）----
        script.deps_after = [d for d in unit.get_list("Unit", "After", "Wants")
                             if d.endswith(".service")]
        script.deps_requires = [d for d in unit.get_list("Unit", "Requires", "BindsTo")
                                if d.endswith(".service")]
        for extra in quirk.get("require", []):
            if extra not in script.deps_requires:
                script.deps_requires.append(extra)

        # socket 激活：没有对应物，提醒一句
        sockets = [d for d in unit.get_list("Unit", "Requires", "Wants")
                   if d.endswith(".socket") and d not in SKIP_UNITS]
        if sockets:
            script.warn("依赖 socket 单元 %s：已改为直接常驻"
                                   % " ".join(sockets))
        return script

    # -- 头部指令 --------------------------------------------------------
    def _emit_directives(self, script: RcScript, unit: Unit, quirk: dict):
        if script.restart:
            script.header.append("# Restart: %s" % script.restart)

        svc_type = script.svc_type
        if svc_type and svc_type != "simple":
            script.header.append("# Type: %s" % svc_type)
        if quirk.get("daemonise") == "no":
            script.header.append("# Daemonise: no")
        if quirk.get("exec_match"):
            script.header.append("# Exec: %s" % quirk["exec_match"])

        timeout = quirk.get("start_timeout") or self._map_timeout(unit)
        if timeout:
            script.header.append("# Start-Timeout: %s" % timeout)

        env = unit.get_all("Service", "Environment")
        if env:
            pairs = []
            for value in env:
                pairs.extend(split_words(value))
            if pairs:
                script.header.append("# Environment: %s" % " ".join(pairs))

    def _map_restart(self, script, unit) -> str | None:
        value = (unit.get("Service", "Restart") or "").strip().lower()
        if value in ("", "no"):
            return None
        if value == "always":
            return "always"
        if value == "on-failure":
            return "on-failure"
        if value in ("on-abort", "on-abnormal"):
            script.warn("Restart=%s 无对等物，按 on-failure" % value)
            return "on-failure"
        script.warn("Restart=%s 无法映射" % value)
        return None

    def _map_type(self, script, unit) -> str:
        value = (unit.get("Service", "Type") or "simple").strip().lower()
        if unit.get("Service", "RemainAfterExit") == "yes":
            value = "oneshot"
        if value in ("simple", "exec", "idle"):
            return "simple"
        if value in ("forking", "oneshot"):
            return value
        if value in ("notify", "notify-reload"):
            script.warn("Type=notify：没有 sd_notify 对端，按 simple（可能提前算就绪）")
            return "simple"
        if value == "dbus":
            script.warn("Type=dbus：按 simple 处理")
            return "simple"
        script.warn("未知 Type=%s，按 simple" % value)
        return "simple"

    @staticmethod
    def _map_timeout(unit) -> str | None:
        value = unit.get("Service", "TimeoutStartSec")
        if not value or value in ("infinity", "0"):
            return None
        return value

    # -- 正文 ------------------------------------------------------------
    def _emit_body(self, script: RcScript, unit: Unit, quirk: dict):
        body: list[str] = []
        svc_type = script.svc_type

        # 1) Condition* → 守卫
        for key, value in unit.sections.get("Unit", []):
            if key.startswith("Condition"):
                guard = self._condition_guard(script, key, value)
                if guard:
                    body.append(guard)

        # 2) EnvironmentFile（先 source，变量后面的命令行要用）
        for value in unit.get_all("Service", "EnvironmentFile"):
            path = value.lstrip("-")
            path = expand_specifiers(path, unit.name)
            optional = value.startswith("-")
            prefix = "[ -e %s ] && " % shlex.quote(path) if optional else ""
            body.append("%s. %s" % (prefix, shlex.quote(path)))

        # 3) 运行时目录
        user = unit.get("Service", "User")
        for directive, base in (("RuntimeDirectory", "/run"),
                                ("StateDirectory", "/var/lib"),
                                ("CacheDirectory", "/var/cache"),
                                ("LogsDirectory", "/var/log")):
            for value in unit.get_all("Service", directive):
                for d in split_words(value):
                    path = os.path.join(base, d)
                    body.append("mkdir -p %s" % path)
                    if user and user != "root":
                        body.append("chown %s:%s %s 2>/dev/null"
                                    % (user, unit.get("Service", "Group") or user, path))

        # 4) WorkingDirectory
        wd = unit.get("Service", "WorkingDirectory")
        if wd and wd not in ("~", "-~"):
            body.append("cd %s" % shlex.quote(expand_specifiers(wd.lstrip("-"), unit.name)))

        # 5) 打开文件数
        nofile = unit.get("Service", "LimitNOFILE")
        if nofile and nofile not in ("infinity",):
            body.append("ulimit -n %s 2>/dev/null" % nofile)

        # 6) quirks 的前置动作（和已经生成的守卫去重）
        for line in quirk.get("pre", []):
            if line not in body:
                body.append(line)

        # 7) 等 D-Bus
        if quirk.get("wait_dbus"):
            body.extend([
                "j=0",
                'while [ ! -S /run/dbus/system_bus_socket ] && [ "$j" -lt 150 ]; do',
                "    sleep 0.1",
                "    j=$((j + 1))",
                "done",
            ])

        # 8) ExecStartPre
        for value in unit.get_all("Service", "ExecStartPre"):
            argv, ignore = parse_exec(value, unit, self.instance)
            if argv:
                line = self._wrap(argv, unit, quirk, ignore)
                if line not in body:
                    body.append(line)

        # 9) ExecStart
        execs = unit.get_all("Service", "ExecStart")

        def with_extra(argv: list[str]) -> list[str]:
            out = list(argv)
            for extra in quirk.get("exec_args", []):
                if extra not in out:          # unit 已经带了就不重复加
                    out.append(extra)
            return out

        if "exec" in quirk:
            cmd = with_extra(list(quirk["exec"]))
            body.append(self._wrap(cmd, unit, quirk, False, final=(svc_type != "oneshot")))
        elif svc_type == "oneshot":
            for value in execs:
                argv, ignore = parse_exec(value, unit, self.instance)
                if not argv:
                    continue
                cmd = with_extra(argv)
                prefix = "" if ignore else ""
                body.append(self._wrap(cmd, unit, quirk, ignore))
        else:
            if len(execs) > 1:
                script.warn("Type=%s 却有多条 ExecStart，只用最后一条" % svc_type)
            value = execs[-1] if execs else ""
            argv, ignore = parse_exec(value, unit, self.instance)
            if not argv:
                raise Skip("ExecStart 解析为空")
            argv = with_extra(argv)
            body.append(self._wrap(argv, unit, quirk, ignore, final=True))
        script.body = body

    def _wrap(self, argv: list[str], unit: Unit, quirk: dict, ignore: bool,
              final: bool = False, exec_shell: bool = False) -> str:
        """把 argv 变成脚本里的一行（必要时套 setpriv / 加 exec）。"""
        argv = [expand_specifiers(a, unit.name, self.instance) for a in argv]
        if "exec" in quirk and quirk.get("exec_args"):
            pass
        user = unit.get("Service", "User")
        group = unit.get("Service", "Group")
        needs_setpriv = (user and user != "root"
                         and unit.name not in SELF_DROPPING
                         and not quirk.get("self_drop"))
        if needs_setpriv:
            cmd = ["setpriv", "--reuid=" + user]
            if group:
                cmd.append("--regid=" + group)
            cmd.append("--clear-groups")
            cmd.extend(argv)
        else:
            cmd = argv
        line = " ".join(shlex.quote(a) if not a.startswith("$") else a for a in cmd)
        if final:
            return "exec " + line
        if ignore:
            return line + " || true"
        return line

    def _condition_guard(self, script: RcScript, key: str, value: str) -> str | None:
        if key == "ConditionPathExists":
            path, negate = value, False
            if path.startswith("!"):
                path, negate = path[1:], True
            path = expand_specifiers(path, script.unit.name, self.instance)
            if negate:
                return "[ -e %s ] && exit 0" % shlex.quote(path)
            return "[ -e %s ] || exit 0" % shlex.quote(path)
        if key == "ConditionPathIsDirectory":
            path, negate = value, False
            if path.startswith("!"):
                path, negate = path[1:], True
            path = expand_specifiers(path, script.unit.name, self.instance)
            if negate:
                return "[ -d %s ] && exit 0" % shlex.quote(path)
            return "[ -d %s ] || exit 0" % shlex.quote(path)
        if key == "ConditionFileNotEmpty":
            path = expand_specifiers(value.lstrip("!"), script.unit.name, self.instance)
            if value.startswith("!"):
                return "[ -s %s ] && exit 0" % shlex.quote(path)
            return "[ -s %s ] || exit 0" % shlex.quote(path)
        if key == "ConditionPathIsReadWrite":
            path = expand_specifiers(value.lstrip("!"), script.unit.name, self.instance)
            if value.startswith("!"):
                return "[ -w %s ] && exit 0" % shlex.quote(path)
            return "[ -w %s ] || exit 0" % shlex.quote(path)
        if key == "ConditionPathIsSymbolicLink":
            path = expand_specifiers(value.lstrip("!"), script.unit.name, self.instance)
            if value.startswith("!"):
                return "[ -L %s ] && exit 0" % shlex.quote(path)
            return "[ -L %s ] || exit 0" % shlex.quote(path)
        if key == "ConditionPathExistsGlob":
            path = expand_specifiers(value.lstrip("!"), script.unit.name, self.instance)
            quoted = shlex.quote(path) if "*" not in path else path
            if value.startswith("!"):
                return "ls %s >/dev/null 2>&1 && exit 0" % quoted
            return "ls %s >/dev/null 2>&1 || exit 0" % quoted
        if key == "ConditionDirectoryNotEmpty":
            raw = value.lstrip("|!").lstrip("!")
            path = expand_specifiers(raw, script.unit.name, self.instance)
            if value.startswith("!"):
                return '[ -n "$(ls -A %s 2>/dev/null)" ] && exit 0' % shlex.quote(path)
            return '[ -z "$(ls -A %s 2>/dev/null)" ] || exit 0' % shlex.quote(path)
        if key == "ConditionSecurity":
            if value == "apparmor":
                return "[ -d /sys/kernel/security/apparmor ] || exit 0"
            script.warn("%s=%s 无法表达" % (key, value))
            return None
        if key == "ConditionVirtualization":
            if value == "no":
                return ('[ "$(systemd-detect-virt 2>/dev/null || echo none)" != "none" ] && exit 0')
            return ('[ "$(systemd-detect-virt 2>/dev/null)" = %s ] || exit 0'
                    % shlex.quote(value))
        if key in ("ConditionCapability", "ConditionACPower", "ConditionNeedsUpdate",
                   "ConditionFirstBoot", "ConditionKernelCommandLine", "ConditionHost"):
            script.warn("%s=%s 没有对应的 shell 判断，已忽略" % (key, value))
            return None
        script.warn("未知条件 %s=%s，已忽略" % (key, value))
        return None

    # -- stop 分支 -------------------------------------------------------
    def _emit_stop(self, script: RcScript, unit: Unit, quirk: dict):
        svc_type = script.svc_type
        cmds: list[str] = []

        stop_name = quirk.get("stop_name")
        if not stop_name:
            execs = unit.get_all("Service", "ExecStart")
            argv = []
            if execs:
                argv, _ = parse_exec(execs[-1], unit, self.instance)
            if argv:
                stop_name = os.path.basename(argv[0])[:15]
        if stop_name and svc_type != "oneshot":
            cmds.append("pkill -x %s 2>/dev/null" % stop_name)

        for value in unit.get_all("Service", "ExecStop"):
            if "$MAINPID" in value or "%p" in value:
                script.warn("ExecStop 用了 $MAINPID，已退化为 pkill")
                continue
            argv, ignore = parse_exec(value, unit, self.instance)
            if argv:
                cmds.append(" ".join(shlex.quote(a) for a in argv) + (" || true" if ignore else ""))

        if not cmds and svc_type == "oneshot":
            cmds.append(":")
        script.stop_cmds = cmds


# --------------------------------------------------------------------------
# 编号与依赖回填
# --------------------------------------------------------------------------

def compute_band_ranges(scripts: list[RcScript]) -> dict[str, tuple[int, int]]:
    """按每带实际服务数分配编号区间（至少 BAND_MIN_WIDTH 个槽）。"""
    counts: dict[str, int] = {}
    for s in scripts:
        counts[s.band] = counts.get(s.band, 0) + 1
    ranges: dict[str, tuple[int, int]] = {}
    cursor = 1
    for band in BAND_ORDER:
        if band not in counts:
            continue
        width = max(BAND_MIN_WIDTH.get(band, 10), counts[band])
        ranges[band] = (cursor, cursor + width - 1)
        cursor += width + 1          # 带之间空一号，方便手工插队
    return ranges


def assign_numbers(scripts: list[RcScript], reporter) -> list[RcScript]:
    """按分带分组 → 带内依赖拓扑排序 → 带内顺序编号。"""
    by_unit = {s.unit.name: s for s in scripts}
    groups: dict[str, list[RcScript]] = {}
    for s in scripts:
        groups.setdefault(s.band, []).append(s)

    band_ranges = compute_band_ranges(scripts)

    ordered: list[RcScript] = []
    for band in BAND_ORDER:
        group = groups.get(band)
        if not group:
            continue
        edges = {s: set() for s in group}
        indeg = {s: 0 for s in group}
        for s in group:
            for dep in s.deps_after + s.deps_requires:
                other = by_unit.get(dep)
                if other and other is not s and other.band == band:
                    if s not in edges[other]:
                        edges[other].add(s)
                        indeg[s] += 1

        ready = sorted([s for s in group if indeg[s] == 0], key=lambda s: s.name)
        result: list[RcScript] = []
        while ready:
            cur = ready.pop(0)
            result.append(cur)
            for nxt in edges[cur]:
                indeg[nxt] -= 1
                if indeg[nxt] == 0:
                    ready.append(nxt)
            ready.sort(key=lambda s: s.name)
        if len(result) != len(group):
            for s in sorted([s for s in group if s not in result], key=lambda x: x.name):
                s.warnings.append("依赖成环，按名字排到最后")
                result.append(s)

        first, last = band_ranges[band]
        for i, s_ in enumerate(result):
            s_.number = first + i
        ordered.extend(result)
    return ordered


def resolve_conflicts(scripts: list[RcScript]) -> tuple[list[RcScript], list[tuple[str, str]]]:
    """同一类工作只能有一个主人：NM 在就不要 networking/wpa_supplicant。"""
    names = {s.unit.name: s for s in scripts}
    drop: dict[str, str] = {}
    if "NetworkManager.service" in names:
        for victim, why in (
            ("networking.service", "网络由 NetworkManager 接管，ifupdown 再起会打架"),
            ("wpa_supplicant.service", "NetworkManager 自己管理 wpa_supplicant"),
            ("ifupdown-wait-online.service", "没有 network-online.target"),
        ):
            if victim in names:
                drop[victim] = why
    if "elogind.service" in names and "systemd-logind.service" in names:
        drop["systemd-logind.service"] = "与 elogind 抢 org.freedesktop.login1"

    kept = [s for s in scripts if s.unit.name not in drop]
    dropped = [(n, why) for n, why in drop.items()]
    return kept, dropped


def resolve_deps(scripts: list[RcScript], available: set[str]):
    by_unit = {s.unit.name: s for s in scripts}
    for s in scripts:
        for attr, directive in (("deps_requires", "Requires"),
                                ("deps_after", "After")):
            names = []
            for dep in getattr(s, attr):
                dep = ALIAS_REDIRECT.get(dep, dep)
                other = by_unit.get(dep)
                if other is None:
                    external = EXTERNAL_SERVICES.get(dep)
                    if external and external in available:
                        names.append(external)
                        s.leading.append("# 依赖 %s 由仓库里的手写服务 %s 提供" % (dep, external))
                    elif external:
                        s.warn("依赖 %s（对应 %s）：本机没有这个 rc.d 服务，需要你补上"
                               % (dep, external))
                    continue
                if other is s:
                    continue
                if other.number > s.number:
                    s.warnings.append("%s 实际更晚启动，已忽略该约束" % dep)
                    continue
                names.append(other.filename)
            if names:
                s.header.append("# %s: %s" % (directive, " ".join(dict.fromkeys(names))))


# --------------------------------------------------------------------------
# systemd timer → cron
# --------------------------------------------------------------------------

def oncalendar_to_cron(spec: str) -> str | None:
    """把常见的 OnCalendar 近似成 5 段 cron。返回 None 表示不会转。"""
    spec = spec.strip().strip('"')
    shortcuts = {
        "minutely": "* * * * *",
        "hourly": "0 * * * *",
        "daily": "0 0 * * *",
        "weekly": "0 0 * * 1",
        "monthly": "0 0 1 * *",
        "yearly": "0 0 1 1 *",
        "annually": "0 0 1 1 *",
        "quarterly": "0 0 1 1,4,7,10 *",
        "semi-annually": "0 0 1 1,7 *",
    }
    if spec.lower() in shortcuts:
        return shortcuts[spec.lower()]

    # [DayOfWeek] [Date] [Time]
    parts = spec.split()
    weekday = "*"
    rest = parts
    if parts and re.match(r"^[A-Za-z]{3}", parts[0]):
        weekday = _weekday_to_cron(parts[0])
        if weekday is None:
            return None
        rest = parts[1:]
    if len(rest) == 1:
        # 只有日期，没有时间
        date, time_ = rest[0], "00:00"
    elif len(rest) == 2:
        date, time_ = rest
    else:
        return None
    if date not in ("*-*-*", "*"):
        return None

    m = re.match(r"^(\d{1,2}|[0-9,*./-]+):(\d{2})(?::\d{2})?(?:/(\d+))?$", time_)
    if not m:
        return None
    hour, minute, step = m.group(1), m.group(2), m.group(3)
    if minute.isdigit():
        minute = str(int(minute))
    if step:
        return "%s/%s * * * *" % (minute, step)

    # "7..23" → "7-23"，"6,18" → "6,18"
    hour = hour.replace("..", "-")
    minute = minute.replace("..", "-")
    # 07-23 → 7-23（cron 不认前导零宽度，虽然多数实现容忍）
    hour = re.sub(r"(?<!\d)0(\d)(?!\d)", r"\1", hour)
    if not re.match(r"^[0-9,\-*]+$", hour) or not re.match(r"^[0-9,\-*]+$", minute):
        return None
    return "%s %s * * %s" % (minute, hour, weekday)


def _weekday_to_cron(token: str) -> str | None:
    token = token.strip()
    if ".." in token:
        a, b = token.split("..", 1)
        va, vb = WEEKDAY.get(a[:3].lower()), WEEKDAY.get(b[:3].lower())
        if va is None or vb is None:
            return None
        if va <= vb:
            return "%d-%d" % (va, vb)
        return "%d-%d,%d-%d" % (va, 6, 0, vb)
    out = []
    for piece in token.split(","):
        v = WEEKDAY.get(piece[:3].lower())
        if v is None:
            return None
        out.append(str(v))
    return ",".join(out)


# --------------------------------------------------------------------------
# 主流程
# --------------------------------------------------------------------------

def main(argv=None) -> int:
    args = parse_args(argv)
    units = UnitSet(args.root, args.unit_dir, args.config_dir)

    # ---- 收集待转换单元 ----
    if args.units:
        candidates = {}
        for name in args.units:
            if not name.endswith(".service"):
                name += ".service"
            candidates[name] = "multi-user.target"
    elif args.mode == "all":
        candidates = {u: "multi-user.target" for u in units.all_units(".service")}
    else:
        candidates = units.enabled_units()
        # display-manager.service 不在任何 *.wants 里，它自己就是 /etc 下的一个符号链接
        dm = units.resolve("/etc/systemd/system/display-manager.service")
        if os.path.lexists(dm):
            real = os.path.basename(units._realpath(dm))
            if real.endswith(".service"):
                candidates.setdefault(real, "display-manager.service")
        if not candidates:
            print("没有发现启用中的单元：%s" % args.config_dir, file=sys.stderr)
            return 2

    # 模板实例
    if args.instantiate:
        for spec in args.instantiate:
            if "@" not in spec:
                print("--instantiate 需要 foo@bar 形式：%s" % spec, file=sys.stderr)
                return 2
            template, instance = spec.split("@", 1)
            candidates[template + "@" + instance + ".service"] = "multi-user.target"

    # 依赖闭包（elogind 就是靠 sddm 的 Requires= 才进来的）
    candidates = expand_requirements(units, candidates)

    conv = Converter(units, args)
    scripts: list[RcScript] = []
    skipped: list[tuple[str, str]] = []

    for name, target in sorted(candidates.items()):
        try:
            script = conv.convert(name, target)
        except Skip as exc:
            skipped.append((name, exc.reason))
            continue
        except UnitError as exc:
            skipped.append((name, str(exc)))
            continue
        scripts.append(script)

    # ---- 去重（Alias）----
    seen: dict[str, RcScript] = {}
    deduped = []
    for s in scripts:
        if s.unit.name in seen:
            skipped.append((s.unit.name, "与 %s 是同一单元（Alias）" % seen[s.unit.name].unit.name))
            continue
        seen[s.unit.name] = s
        deduped.append(s)
    scripts = deduped

    # ---- 冲突收敛 ----
    scripts, conflict_dropped = resolve_conflicts(scripts)
    for name, reason in conflict_dropped:
        skipped.append((name, reason))

    # ---- 编号 + 依赖 ----
    scripts = assign_numbers(scripts, None)
    available = {s.filename for s in scripts}
    for d in (args.out, args.install):
        if d and os.path.isdir(d):
            available.update(os.listdir(d))
    resolve_deps(scripts, available)

    # ---- timers → cron ----
    cron_files: dict[str, str] = {}
    if args.timers == "cron":
        timers = units.enabled_timers() if args.mode == "enabled" else \
            {t: "timers.target" for t in units.all_units(".timer")}
        converted_units = {s.unit.name for s in scripts}
        for timer_name in sorted(timers):
            if timer_name in SKIP_UNITS:
                skipped.append((timer_name, SKIP_UNITS[timer_name]))
                continue
            if any(fnmatch.fnmatch(timer_name, pat) for pat in SKIP_GLOBS):
                skipped.append((timer_name, "命中跳过规则"))
                continue
            timer_unit = units.find(timer_name)
            if timer_unit is None:
                continue
            service_name = timer_name.rsplit(".", 1)[0] + ".service"
            if service_name in converted_units:
                skipped.append((timer_name,
                                "对应的 %s 已作为常驻服务转换，再加定时会重复执行" % service_name))
                continue
            if service_name in SKIP_UNITS:
                skipped.append((timer_name, SKIP_UNITS[service_name]))
                continue
            svc_unit = units.find(service_name)
            content = convert_timer(timer_unit, svc_unit)
            if content is None:
                skipped.append((timer_name, "OnCalendar 无法近似成 cron 表达式"))
                continue
            cron_files[timer_name.rsplit(".", 1)[0]] = content

    # ---- 输出 ----
    if args.out:
        os.makedirs(args.out, exist_ok=True)
    written = []
    for s in scripts:
        if args.out:
            path = os.path.join(args.out, s.filename)
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(s.render())
            os.chmod(path, 0o755)
            written.append(path)
        if args.install:
            dest = os.path.join(args.install, s.filename)
            os.makedirs(args.install, exist_ok=True)
            if os.path.exists(dest) and not args.force:
                s.warnings.append("目标已存在，未覆盖（--force 可覆盖）")
                continue
            with open(dest, "w", encoding="utf-8") as fh:
                fh.write(s.render())
            os.chmod(dest, 0o755)
            written.append(dest)
    for name, content in sorted(cron_files.items()):
        target_dir = args.out or args.install
        if not target_dir:
            continue
        path = os.path.join(target_dir, "cron.d-%s" % name)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(content)
        os.chmod(path, 0o644)
        written.append(path)

    # ---- 报告 ----
    if args.json:
        import json
        print(json.dumps({
            "scripts": [{"unit": s.unit.name, "file": s.filename,
                         "warnings": s.warnings} for s in scripts],
            "skipped": [{"unit": u, "reason": r} for u, r in skipped],
            "written": written,
        }, ensure_ascii=False, indent=2))
        return 0

    print("systemd2rc：%d 个单元 → %d 个 rc.d 服务%s"
          % (len(candidates), len(scripts),
             "（已写入 %d 个文件）" % len(written) if written else "（仅预览）"))
    if scripts:
        ranges = compute_band_ranges(scripts)
        shown = ["%s %02d–%02d" % (band, lo, hi) for band, (lo, hi) in ranges.items()]
        print("编号区间：" + " · ".join(shown))
    print()
    for s in scripts:
        print("  %-34s %-4s %s" % (s.filename, "→", s.unit.name))
        if args.explain and s.leading:
            for line in s.leading[1:]:
                print("        " + line)
        for w in s.warnings:
            print("        ! %s" % w)
    if skipped:
        print()
        print("跳过 %d 个：" % len(skipped))
        for name, reason in skipped:
            if args.explain or args.verbose:
                print("  %-34s %s" % (name, reason))
            else:
                print("  %s" % name)
    if args.dry_run:
        print()
        print("（--dry-run：没有写入任何文件）")
    if not written and not args.dry_run and (args.out or args.install):
        print("警告：没有写出任何文件", file=sys.stderr)
        return 1
    return 0


def convert_timer(timer: Unit, service: Unit | None) -> str | None:
    """把 .timer 近似成一行 /etc/cron.d 条目；转不了就返回 None。"""
    specs = timer.get_all("Timer", "OnCalendar")
    if not specs:
        return None
    crons = []
    for spec in specs:
        cron = oncalendar_to_cron(spec)
        if cron is None:
            return None
        crons.append(cron)

    cmd = ""
    if service is not None:
        execs = service.get_all("Service", "ExecStart")
        if execs:
            argv, _ = parse_exec(execs[0], service)
            # cron 里的 % 有特殊含义，要转义
            cmd = " ".join(shlex.quote(a) for a in argv).replace("%", "\\%")

    lines = ["# 由 systemd2rc 从 %s 生成" % timer.name]
    if timer.description:
        lines.append("# " + timer.description)
    delay = timer.get("Timer", "RandomizedDelaySec")
    if delay:
        lines.append("# 原 RandomizedDelaySec=%s：cron 没有随机抖动，可能所有机器同时跑" % delay)
    if timer.get("Timer", "Persistent") == "true":
        lines.append("# 原 Persistent=true：错过的周期靠 anacron（52-anacron）补")
    if not cmd:
        lines.append("# 注意：找不到对应的 ExecStart，命令需要自己补")
    lines.append("SHELL=/bin/sh")
    for cron in crons:
        lines.append("%s root %s" % (cron, cmd or "/bin/true"))
    return "\n".join(lines) + "\n"


def expand_requirements(units: UnitSet, candidates: dict[str, str], limit: int = 300) -> dict[str, str]:
    """systemd 会按 Requires=/BindsTo= 把依赖拉进来；这里做同样的闭包。

    只跟硬依赖（Requires/BindsTo），不跟 Wants：可选依赖会把一堆
    「你想不到自己需要」的单元拖进 rc.d（udev 的 load-credentials 就是例子）。
    """
    result = dict(candidates)
    queue = list(result.items())
    while queue and len(result) < limit:
        name, target = queue.pop()
        unit = units.find(units.canonical(name))
        if unit is None:
            continue
        for dep in unit.get_list("Unit", "Requires", "BindsTo"):
            dep = ALIAS_REDIRECT.get(dep, dep)
            if not dep.endswith(".service") or dep in result or dep in SKIP_UNITS:
                continue
            if units.find(units.canonical(dep)) is None:
                continue
            result[dep] = target
            queue.append((dep, target))
    return result


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        prog="systemd2rc",
        description="把 systemd 服务单元转换成 sysXinit 的 /etc/rc.d 脚本")
    p.add_argument("--root", default="/", help="对着离线快照操作（默认 /）")
    p.add_argument("--mode", choices=["enabled", "all"], default="enabled",
                   help="enabled=只转启用过的（默认），all=所有 .service")
    p.add_argument("--units", nargs="*", help="只转这些单元（默认按 --mode 自动发现）")
    p.add_argument("--instantiate", nargs="*", action="append", default=None,
                   help="实例化模板单元，如 getty@tty1")
    p.add_argument("--out", help="输出目录（不设则只打印报告）")
    p.add_argument("--install", metavar="DIR", nargs="?", const="/etc/rc.d",
                   help="直接安装到 DIR（默认 /etc/rc.d）")
    p.add_argument("--force", action="store_true", help="覆盖已存在的脚本")
    p.add_argument("--timers", choices=["skip", "cron"], default="skip",
                   help="timer 单元怎么处理（cron=生成为 cron.d 片段）")
    p.add_argument("--unit-dir", nargs="*", default=None, help="覆盖单元搜索路径")
    p.add_argument("--config-dir", nargs="*", default=None, help="覆盖启用关系目录")
    p.add_argument("--dry-run", action="store_true", help="只打印计划，不写文件")
    p.add_argument("--explain", action="store_true", help="展开每个单元的处理说明")
    p.add_argument("-v", "--verbose", action="store_true", help="跳过项也给出原因")
    p.add_argument("--json", action="store_true", help="以 JSON 输出结果")
    args = p.parse_args(argv)
    if args.install and not args.out:
        args.out = args.install
    if args.dry_run:
        args.out = None
        args.install = None
    return args


if __name__ == "__main__":
    sys.exit(main())
