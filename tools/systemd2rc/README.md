# systemd2rc

把 systemd 的服务单元批量转换成 sysXinit 的 `/etc/rc.d` 脚本。

手写一个 `NN-name` 并不难，难的是**手写第 32 个**：`Type=notify` 没有对端、`dbus-daemon`
不能再套 `setpriv`、`polkitd` 会在拿到总线名之前就退出、`cupsd` 不加 `-f` 就自己进后台……
这些坑每台机器都会再踩一次。这个工具把它们固化进一张 quirks 表，让"一键转换"真的能跑起来。

```sh
tools/systemd2rc/systemd2rc.py --dry-run          # 看它打算干什么
tools/systemd2rc/systemd2rc.py --out ./rc.d       # 生成到目录，自己 review
sudo tools/systemd2rc/systemd2rc.py --install     # 直接装进 /etc/rc.d
```

---

## 它怎么工作

```
扫描 *.wants/*.requires ──► 解析 unit ──► 套 quirks ──► 分带编号 ──► 生成脚本 + 报告
        │                      │            │            │
   只转「启用过」的       ExecStart/Type/  已知坑的处理    依赖拓扑排序
   再补 Requires 闭包      Restart/条件                   同带内按序号排
```

### 1. 只转「这台机器启用过的」

systemd 的启用状态就是「搜索路径里存在 `*.target.wants/*.service` 符号链接」。工具扫描
`/etc`、`/run`、`/usr/lib`、`/lib` 下的这些目录（`/lib` 下随包附带的也算，`dbus.service`
就在那儿），再沿 `Requires=` / `BindsTo=` 做闭包——`elogind` 就是靠 `sddm` 的依赖才被拉进来的。

`--mode all` 会把所有 `.service` 都转一遍（包括你根本没启用的），一般只在摸清家底时用。

### 2. 指令映射

| systemd | rc.d |
|---------|------|
| `Type=simple/exec` | 不写（默认 `simple`） |
| `Type=oneshot`（含 `RemainAfterExit=yes`） | `TUX-Type: oneshot` |
| `Type=forking` | `TUX-Type: forking` |
| `Type=notify` / `notify-reload` / `dbus` | 按 `simple` 处理 + 报告警告 |
| `Restart=always` / `on-failure` / `on-abort` | `TUX-Restart:`（`on-abort` 降级为 `on-failure`） |
| `TimeoutStartSec=` | `TUX-Start-Timeout:` |
| `After=` / `Wants=` | `TUX-After:`（只保留不晚于自己的依赖） |
| `Requires=` / `BindsTo=` | `TUX-Requires:` |
| `Environment=` | `TUX-Environment:` |
| `EnvironmentFile=` | 脚本里 `. <文件>`（`-` 前缀表示可选，会加 `[ -e ] &&` 判断） |
| `User=` / `Group=` | `setpriv --reuid=… --clear-groups`（自己降权的进程除外） |
| `ExecStop=` | `stop)` 分支；用 `$MAINPID` 的降级为 `pkill` |
| `Run/State/Cache/LogsDirectory=` | `mkdir -p` + `chown` |
| `ConditionPathExists/IsDirectory/IsReadWrite/IsSymbolicLink/PathExistsGlob/DirectoryNotEmpty` | 脚本开头的 `[ -e … ] \|\| exit 0` |
| `ConditionSecurity=apparmor` | `[ -d /sys/kernel/security/apparmor ] \|\| exit 0` |
| `ConditionVirtualization=no` | `systemd-detect-virt` 判断后退出 |

### 3. 编号：分带 + 带内拓扑排序

数字前缀决定粗粒度顺序（同号并行），分带把服务按 `WantedBy=` 归位：

| 带 | 最少槽位 | 典型内容 |
|----|---------|----------|
| `sysinit` | 19 | tmpfiles、sysctl、hwdb、udev、udev-trigger、键盘/控制台、apparmor |
| `basic` | 10 | low-memory-monitor、wtmpdb |
| `multi-user` | 20 | dbus、NetworkManager、cups、ssh、cron、anacron… |
| `graphical` | 10 | accounts-daemon、udisks2、power-profiles、switcheroo |
| `display-manager` | 5 | sddm |
| `timers` | 10 | 定时任务（见 `--timers`） |

区间是**按实际服务数动态分配**的（每个带至少上表那么多槽，带与带之间空一个号方便插队），
所以报告第一行会给出这次的真实区间：

```
编号区间：sysinit 01–19 · basic 21–30 · multi-user 32–51 · graphical 53–62 · display-manager 64–68
```

带内先按 `After=`/`Requires=` 做拓扑排序，再顺序编号，所以 `udev` 一定在 `udev-trigger`
前面、`dbus` 一定在所有 `Type=dbus` 的服务前面。成环的依赖会被打破并在报告里点名。

### 4. 报告

```
  45-ssh                             →    ssh.service
        ! Type=notify：没有 sd_notify 对端，按 simple（可能提前算就绪）
```

- `!` 开头是**警告**：脚本能跑，但语义和 systemd 不完全一样，值得看一眼；
- 末尾列出**跳过**的单元和原因（`-v` 展开，`--explain` 连转换说明一起展开）；
- `--json` 给脚本消费。

---

## quirks：工具的知识库

`systemd2rc.py` 顶部的 `QUIRKS` 表是这东西真正的价值所在。每条对应一个"照抄 ExecStart 会翻车"的
真实服务，例如：

| unit | 为什么要特殊处理 |
|------|------------------|
| `dbus.service` | 去掉 `--systemd-activation`；自己建 `/run/dbus`、清残留；**不能**套 `setpriv`（`dbus-daemon` 按 `system.conf` 自己降权） |
| `systemd-udevd.service` | `--daemon` 会 setsid 逃出 session，要 `TUX-Exec: systemd-udevd` 才能被跟踪 |
| `systemd-udev-trigger.service` | 原本靠 `.socket` 激活；改成先等 `udevd` 起来再 `udevadm trigger` |
| `polkit` / `ModemManager` | 抢不到 D-Bus 名会**退出 0**，init 会误判"正常结束"，必须 `TUX-Exec:` |
| `low-memory-monitor` | `/proc/pressure` 是内核早期才建好的，要等它出现 |
| `avahi` / `bluetooth` / `sshd` / `cupsd` | 分别要 `-s` / `-n` / `-D` / `-l -f` 才会留在前台 |
| `cups` / `avahi` / `polkit` | 都是 `Type=dbus`：起来时系统总线可能还没就绪，脚本里显式等 socket |
| `getty@` | `TUX-Daemonise: no`：agetty 退出就是这次登录结束，要 init 重新拉起 |
| `sddm` | `TUX-Restart: always` + 硬依赖 elogind + 建 `StateDirectory` |

新增一个坑就往表里加一条，不用改逻辑。表项支持：
`exec / exec_args / drop_args / rename / tux_exec / type / restart / daemonise /
start_timeout / pre / wait_dbus / self_drop / stop_name / band / require / notes`。

---

## 它做不到的（会明确报告，不会假装成功）

| 情况 | 处理 |
|------|------|
| `.timer` 单元 | 默认跳过；`--timers cron` 把常见 `OnCalendar` 近似成 `/etc/cron.d` 片段（`RandomizedDelaySec`/`Persistent` 只能注释提醒） |
| `.socket` 单元 | 没有 `LISTEN_FDS`，对应的守护进程改成常驻，脚本里等总线/设备就绪 |
| `Type=notify` | 没有 `sd_notify` 对端，按 `simple` 处理——可能"提前算就绪" |
| `$MAINPID` / `ExecReload` | rc.d 没有 reload 语义，降级为 `pkill` 并告警 |
| 模板单元 `foo@.service` | 跳过；用 `--instantiate getty@tty1` 指定实例 |
| `ConditionCapability` / `ACPower` | 没有等价的 shell 判断，忽略并告警 |
| 已被取代的单元 | `systemd-logind` → elogind、`systemd-journald` 等，见 `SKIP_UNITS` / `ALIAS_REDIRECT` |

对着一台**已经跑着 sysXinit** 的机器转换时，手写服务（如 `25-elogind`）不会重复生成：
`EXTERNAL_SERVICES` 里登记过的，被依赖时直接引用它的文件名。

---

## 对着离线快照开发

不需要碰真机——把 `systemd` 目录打包下来就能跑：

```sh
# 在 guest 里
tar czf /tmp/units.tgz --absolute-names /lib/systemd/system /etc/systemd/system
# 在主机上
mkdir snap && tar xzf units.tgz -C snap
tools/systemd2rc/systemd2rc.py --root snap --dry-run -v
```

`--root` 下所有路径都会重定位，绝对符号链接（`/usr/lib/...`）也按 root 解析。

## 测试

```sh
python3 -m unittest discover -s tools/systemd2rc/tests -v
```

覆盖：unit 解析（重复键/续行/空值语义）、`Exec*` 前缀与 `%` 说明符、`OnCalendar`→cron、
端到端生成（`TUX-*` 指令、`setpriv`、`ExecStop`、依赖顺序）、masked/缺 `ExecStart` 的跳过、
NM 与 ifupdown 的冲突收敛。

## 已知边界

* 只处理 `.service`；`.mount`/`.swap` 交给 `/etc/fstab`（`00-fstab`）；
* 不做 `SysV init.d` → rc.d 的转换（那是另一件事，脚本里要猜的东西更多）；
* 生成的脚本**不保证**和手写版逐字一致——目标是"能起来、语义说得清"，不是克隆；
* `--install` 默认不覆盖已有文件（`--force` 才覆盖），免得把 `25-elogind` 这类手写服务冲掉。
