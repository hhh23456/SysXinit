# sysXinit — Rust 重写版

> 名字：sysvinit 的 **V** 是罗马数字 5，我们用 **X**——10。

一个用 Rust 写的 Linux init 系统（PID 1）：服务脚本仍是普通的可执行文件（放在 `/etc/rc.d`），
支持 **并行启动**、控制套接字、就绪通知、cgroup 进程树跟踪和 systemd 单元批量迁移。

* 服务发现、日志、重启策略、关机流程与 C++ 版一致，现有服务脚本**内容不用改**（Rust 版默认从 `/etc/rc.d` 读取）；
* 新增并行启动：9 个服务的启动时间从 **~8.0s 降到 ~11ms**（实测见下）；
* `initctl` / `sysxinit-shutdown` 命令集保持一致，并修掉了几个 C++ 版的老问题。

---

## 目录结构

```
sysxinit/
├── Cargo.toml                    # workspace
├── Makefile                      # 与 C++ 版 makefile 同名目标（PREFIX/SBINDIR/BINDIR/DESTDIR）
├── crates/
│   ├── sysXinit-core/            # 公共库：配置解析、调度、挂载、cgroup、进程、信号、控制协议
│   ├── sysxinit/                 # init 本体（PID 1）
│   ├── initctl/                  # 控制工具
│   └── sysxinit-shutdown/        # 关机/重启工具
├── scripts/
│   ├── pidns-smoke.sh            # 在 user+pid namespace 里以真正的 PID 1 跑一遍
│   └── bench-boot.sh             # 启动耗时对比（legacy / staged / parallel）
├── examples/                     # 示例服务脚本
├── tools/systemd2rc/             # systemd unit → /etc/rc.d 批量转换器（Python）
└── docs/PARITY.md                # C++ → Rust 逐函数对照表
```

外部依赖只有一个 `libc`（release 构建开 LTO + panic=abort，init 本体约 400KB）。

## 构建与安装

这就是一个普通的 cargo workspace，**直接用 cargo** 即可（虚拟 workspace 根目录下
`cargo build` 会构建全部三个二进制）：

```sh
cargo build                     # 调试构建 → target/debug/{sysxinit,initctl,sysxinit-shutdown}
cargo build --release           # 发布构建 → target/release/...
cargo build -p sysxinit       # 只构建 init 本体

cargo test --workspace          # 单元 + 集成测试（66 个）
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

`Makefile` 只是一层薄封装，存在的唯一理由是旧的打包脚本会调 `make` / `make install`
并传 `PREFIX/SBINDIR/BINDIR/DESTDIR`，这些用法原样保留：

```sh
make                 # ≡ cargo build --release
make debug           # ≡ cargo build
make test            # ≡ cargo test --workspace
make smoke           # 以真正的 PID 1 在命名空间里跑一遍（需要 unshare）
make bench           # 启动耗时对比

sudo make install    # 装到 /usr/sbin/sysxinit 和 /usr/bin/{initctl,sysxinit-shutdown}
sudo make install DESTDIR=/mnt/target   # 打包/装到镜像里
```

`make install` 与 C++ 版一样**只写 $(PREFIX)/sbin 和 $(PREFIX)/bin**，不碰别的地方。

---

## 与原 C++ 版的行为对照

| 行为 | C++ 版 | Rust 版 |
|------|--------|---------|
| 服务目录 | 旧版 `/etc/tux.d`，可执行文件才算服务 | 默认 `/etc/rc.d`（`--services-dir` 可指回去），筛选规则一致 |
| 排序 | 数字前缀优先，再按名字 | ✅ 一致（`sysxinit_core::util::discovery_sort_key`） |
| 老配置回退 | `/etc/tuxrc/startup.conf` + `/etc/tuxrc/rc/<svc>` | ✅ 一致 |
| 日志 | 子进程 stdout/stderr → `/var/log/sysxinit/<name>.log` | ✅ 一致 |
| 重启策略 | `# Restart: always\|on-failure` | ✅ 一致，且解析更宽容（见下） |
| 防抖 | 60 秒内最多重启 5 次 | ✅ 一致（可用 `Max-Restarts` 调） |
| 关机顺序 | 反序跑 stop 钩子 → SIGTERM → 等待 → SIGKILL → `sync()` | ✅ 一致（每个钩子有超时） |
| 启动方式 | `fork(); sleep(1);` 一个接一个 | ⚡ **并行**（见下） |
| 关机动作 | **永远** `RB_POWER_OFF` | ✅ 修好：`-r` 真的重启，`-H` 支持 halt |
| `initctl status` | `pgrep -f` 猜 pid | 优先问控制套接字，失败回退老办法 |
| `Restart = Failed` | 解析不到（只认 `:`） | ✅ `:` / `=`、大小写、空格都认 |

---

## 服务状态：现在能看出"守护化"的服务了

旧版（包括 Rust 版最初的实现）只能看见自己 `fork()` 出来的那个进程。可现实里的服务脚本几乎都会
**守护化**：

```sh
# /etc/rc.d/00-udev
/lib/systemd/systemd-udevd --daemon ...     # 自己 fork，脚本随即退出
# /etc/rc.d/02-getty-tty1
exec setsid /sbin/agetty ...                # setsid 会再 fork 一次
```

于是 init 眼里的子进程消失 → `initctl status` 报 `00-udev is stopped`，
而 `ps aux | grep udev` 里 udevd 活得好好的（你截图里那个 139 号进程）。
同时 `Restart: always` 会不停地"重启"一个根本没死的服务，直到触发防抖放弃。

现在每个服务都有**进程树归属跟踪**，三层来源，按可靠性依次降级：

| 来源 | 机制 | 说明 |
|------|------|------|
| `cgroup` | `/sys/fs/cgroup/sysxinit/<服务名>/cgroup.procs` | 最准确：不管 fork 多少次、有没有 `setsid`，只要属这个服务就在里面；`stop` 直接 `cgroup.kill` 整棵树 |
| `session` | 服务自己的 session（init 给每个服务 `setsid`） | cgroup 不可用时的兜底，能覆盖 `cmd &` 这类守护化 |
| `exec` | `Exec:` 声明的可执行文件名 | 覆盖 glibc `daemon()`（它会 `setsid`，逃出 session）这类情况 |

`initctl status` 现在长这样：

```
● 00-udev is running (PID: 139, daemonised)          # 脚本退了，udevd 还在跑
● 01-hostname has exited successfully (exit code 0)  # oneshot 正常跑完
● 02-getty-tty1 is running (PID: 226, 2 processes, daemonised)
● 03-some-service failed (exit code 1)              # 真的起不来
● 08-dbus is stopped                                 # 真的没跑
```

几个关键语义：

* **脚本退出但进程树还活着** → 状态是 `running`，不带重启（`Restart: always` 不再空转）；
* **进程树后来消失了** → 判定服务死了，按重启策略处理（`on-failure` 会把 `00-udev` 重新拉起来）；
* **`initctl stop`** → 信号发给整棵树（cgroup 优先，`cgroup.kill` 一次搞定），不只是那个早已退出的脚本；
* **主动停掉的服务**不会被记成 `failed`（SIGTERM 杀掉不算失败）；
* **脚本退出后 1.5s 的 settle 窗口**：给守护化进程一点时间出现，避免误判和抖动（仅对声明了 `Exec:` 的服务）。

顺带修掉的一个老问题：C++ 版把 `/sys/fs/cgroup` 挂成 **tmpfs**，而现代系统要 cgroup2
（在非 systemd PID 1 下，`systemd-logind` 就是因为这个 exit 1 的；现在由 `elogind` 接管）。
现在优先挂 `cgroup2`，内核不支持才退回 `tmpfs`，
挂载表里同一 target 的多个条目就是"依次尝试"的备选。

## 并行启动

C++ 版的主循环是：

```cpp
for (size_t i = 0; i < entries.size(); ++i) { start_one(i); sleep(1); }   // 每个服务固定 1 秒
```

Rust 版把它变成**依赖图 + 尽早调度（ASAP）**：

1. 每个服务是一个节点；
2. `Requires:` / `After:` 产生边 *依赖 → 本服务*，`Before:` 产生反向边；
3. 默认 `staged` 模式下，文件名数字前缀产生"阶段屏障"（10-x 全都在 20-y 之前）；
   **但显式依赖优先**：如果 `After` 已经要求反序，屏障就不加（不会形成环）；
4. 节点层级 `level = 1 + max(前驱层级)`，**同一层的服务并发启动**；环会被检测、报告并打破，
   init 绝不会因为配置写错而卡死。

三种模式：

| 模式 | 含义 | 用途 |
|------|------|------|
| `--serial` | 一次一个，按文件顺序（可加 `--serial-delay 1s` 完全复刻 C++ 行为） | 排查问题、对照 |
| `--staged` | **默认**：同前缀并行，阶段间有序 | 兼容 SysV 语义，绝大多数场景 |
| `--parallel` | 全部同时启动，只看显式依赖 | 最快，需要脚本互不依赖 |

`-j/--jobs N` 限制同时启动的数量。

### 就绪判定（`Type`）

并行启动如果不看"到底起来没有"，就会踩到竞态。四种类型：

| 类型 | 就绪时机 |
|------|---------|
| `simple`（默认） | fork 之后立刻算就绪（和 C++ 行为一致，最省时间） |
| `forking` | 脚本自己退出且退出码为 0 |
| `oneshot` | 脚本跑完 |
| `notify` | 服务往 `$NOTIFY_SOCKET` 发 `READY=1` |

只有后三种会让下一阶段等待，并且都受 `Start-Timeout`（默认 10s）限制，超时只警告不阻塞。

### 实测

`scripts/bench-boot.sh 9`（9 个服务，模拟真实 `/etc/rc.d`）：

```
services: 9
-------------------------------
legacy      8013 ms      <- C++ 版就是这一行（fork; sleep 1;）
staged        11 ms      <- 默认
parallel      11 ms
-------------------------------
```

即使选 `--staged`（保留前缀顺序），因为不再等待、不再 `sleep 1`，也是毫秒级。

---

## 服务脚本格式

脚本本身就是可执行文件，元数据写在**注释行**里，所以脚本仍然可以手工执行：

```sh
#!/bin/sh
# Restart: on-failure      # always | on-failure | never
# Type: notify             # simple | forking | oneshot | notify
# Requires: 08-dbus        # 硬依赖：等它就绪再启动本服务
# After: 10-NetworkManager # 软排序
# Before: 40-user-session  # 插到某个服务前面
# Environment: LANG=C.UTF-8 FOO=bar
# Args: --verbose
# Start-Timeout: 5s        # 就绪/oneshot 的最长等待
# Restart-Delay: 500ms     # 重启前的退避
# Max-Restarts: 5          # 每个窗口内最多重启几次
# Setsid: yes              # 是否放进独立会话（默认 yes）

exec /usr/sbin/mydaemon --foreground
```

| 指令 | 说明 |
|------|------|
| `Restart` | 重启策略，兼容 `always`/`on-failure`/`never`，也接受 `Failed` 这种老写法 |
| `Type` | 就绪模型，见上表 |
| `Requires` | 该服务**必须**先就绪；缺失只告警，不会拖死启动 |
| `After` / `Before` | 只影响顺序 |
| `Environment` | 追加环境变量（`KEY=VALUE`，空格分隔） |
| `Args` | 传给脚本的额外参数 |
| `Exec` | 服务真正跑的可执行文件名/路径，用于识别逃出 session 的守护进程 |
| `Daemonise` | 脚本是否会守护化（默认 yes）。getty 这类"主进程退出即结束"的服务要写 `no` |
| `Start-Timeout` | `500ms` / `3s` / `2m`，裸数字按秒 |
| `Restart-Delay` / `Max-Restarts` | 重启退避与预算 |

指令行可以**在值后面跟注释**（`# Type: notify   # 等 READY=1`），注释不会混进值里；
`#` 紧贴在词中间（`FOO=a#b`）则视为数据。键名大小写不敏感，`:` 和 `=` 都可以，前后空格随意。
其它不认识的 `# Key: value` 注释会被忽略，不会产生告警，所以可以放心写普通注释。

服务运行时还会拿到这些环境变量：

| 变量 | 内容 |
|------|------|
| `SERVICE_NAME` | 服务名（如 `00-udev`） |
| `LOG_FILE` | 该服务的日志文件 |
| `NOTIFY_SOCKET` | 就绪通知用的 unix dgram 套接字（配合 `Type: notify`；名字与 sd_notify(3) 一致） |

> 兼容性：旧版本用 `TUX-Restart:` 这类带前缀的指令，1.x 脚本仍能直接跑（前缀被兼容解析）；
> 旧的环境变量名 `TUX_SERVICE_NAME` / `TUX_NOTIFY_SOCKET` / `TUX_LOG_FILE` 也仍然会导出，已废弃，
> 新脚本请用上面的名字。

**关机钩子**：关机时 init 会按**反序**把每个服务脚本再跑一遍，并带上第一个参数 `stop`。
脚本里写上 `case "$1" in stop) ... ;; esac` 就能做清理（每个钩子有 `--hook-timeout`，默认 10s，
超时会被杀掉，不会像 C++ 版那样无限等待）。钩子同样会拿到 `SERVICE_NAME` / `LOG_FILE`
等环境变量，输出也写进同一个日志文件。

`notify` 例子（脚本里）：

```sh
printf 'READY=1' | socat - UNIX-SENDTO:"$NOTIFY_SOCKET"
```

---

## 控制通道与工具

init 会在 `/run/sysxinit/control.sock` 上监听（`--no-control-socket` 可关）。
协议是纯文本一行一答，用 `socat` 也能手搓：

```
$ printf 'status 00-udev\n' | socat - UNIX-CONNECT:/run/sysxinit/control.sock
00-udev	running	412	restarts=1	uptime=12.3s
OK
```

命令：`ping` `version` `status [svc]` `list` `start/stop/restart <svc>`
`logs <svc> [n]` `reload` `poweroff` `reboot` `halt`。

`initctl` 会优先走套接字，连不上就退回老式 `/proc` 扫描，所以在老 init 还开着机时也能用：

```sh
initctl status                 # 全部服务
initctl status 00-udev
initctl logs 00-udev 200
initctl restart NetworkManager
initctl disable 12-dhcpcd      # 移到 /etc/tux.services.disabled.d/
initctl enable 12-dhcpcd
initctl reload                 # 让 init 重扫服务目录并启动新服务
```

`sysxinit-shutdown`：

```sh
sysxinit-shutdown              # 关机
sysxinit-shutdown -r           # 重启（C++ 版这里其实是关机，已修）
sysxinit-shutdown -H           # halt
sysxinit-shutdown -t 60        # 60 秒后关机；sysxinit-shutdown -c 取消
sysxinit-shutdown -w           # 查看是否有待执行的关机
sysxinit-shutdown -f           # 绕过 init 直接 reboot(2)
```

信号约定：`SIGTERM` → 关机（沿用旧工具的约定），
`SIGINT` → 重启（内核把 Ctrl-Alt-Del 送给 PID 1 就是这个），`SIGHUP` → reload 服务目录。

---

## init 命令行

```
-n, --dry-run                        只打印启动计划，不启动任何东西
-m, --mode <serial|staged|parallel>  启动调度模式（默认 staged）
-j, --jobs N                         同时启动的上限（0 = 不限）
    --serial-delay DUR               serial 模式下每个服务之间的间隔（默认 0，C++ 版是 1s）
    --no-mount                       不挂载 /dev /proc /sys /run /tmp ...
    --no-parallel-mount              挂载也改成串行
    --services-dir / --log-dir / --run-dir DIR
    --cgroup-root DIR                cgroup2 根目录 [默认: /sys/fs/cgroup]
    --no-cgroup                      不用 cgroup，退回 session 跟踪
    --start-timeout DUR              覆盖所有服务的就绪超时
    --stop-timeout DUR               关机宽限期（默认 5s，与 C++ 一致）
    --hook-timeout DUR               单个 stop 钩子的最长运行时间（默认 10s）
    --no-stop-hooks                  关机时不跑 stop 钩子
    --no-control-socket              不监听控制套接字
    --no-reboot                      只停服务，绝不调用 reboot(2)（测试/救援用）
    --allow-reboot                   非 PID 1 时也允许 reboot(2)
    --colour <auto|always|never>  -q/--quiet  -v/--verbose
```

### 先看计划再动手（`--dry-run`）

```sh
sysxinit --dry-run                       # 打印发现到的服务、分批情况、指令摘要
sysxinit --dry-run --parallel            # 看看全并行会怎么排
sudo sysxinit --dry-run --services-dir /etc/rc.d
```

`--dry-run` 不会创建目录、不会挂载、不会 fork，任何机器上都能安全执行：

```
batch 1  (1 service)
    00-udev              exec=/etc/rc.d/00-udev           type=simple   restart=on-failure
batch 2  (1 service)
    01-hostname          exec=/etc/rc.d/01-hostname       type=simple   restart=never
...
```

路径也可以用环境变量覆盖：`SYSXINIT_SERVICES_DIR`、`SYSXINIT_LOG_DIR`、
`SYSXINIT_RUN_DIR`、`SYSXINIT_LEGACY_RC_DIR` 等（集成测试用的就是这套）。

**安全设计**：不是 PID 1 时默认既不挂载也不关机，只会打印"我会做什么"，
所以可以在开发机上直接跑起来看行为。

---

## 从 systemd 批量迁移（tools/systemd2rc）

`tools/systemd2rc/` 是一个独立的 Python 工具，把一台 systemd 机器上**启用过的**单元
批量转换成 `/etc/rc.d` 脚本——`Type=notify`、`dbus-daemon 自降权`、守护化进程的
`Exec`、`Type=dbus` 服务的总线等待这些坑都在里面固化成一张 quirks 表：

```sh
make systemd2rc                      # = tools/systemd2rc/systemd2rc.py --dry-run
tools/systemd2rc/systemd2rc.py --out ./rc.d            # 先生成、自己 review
sudo tools/systemd2rc/systemd2rc.py --install          # 装进 /etc/rc.d（不覆盖已有文件）
make systemd2rc-test                 # 工具自己的 17 个单元测试
```

细节（映射表、分带编号、做不到的事）见 `tools/systemd2rc/README.md`。

## 测试

```sh
cargo test --workspace    # 67 个测试：42 单元 + 12 内部 + 13 集成
                          #   （并行启动/重启/控制/关机/就绪/守护化服务/进程树跟踪）
make smoke                # 用 unshare 在 user+pid namespace 里以真正的 PID 1 跑，验证：
                          #   服务里 /proc/1/comm == sysXinit
                          #   daemon 化服务留下的孤儿被 PID 1 回收，不留僵尸
                          #   SIGTERM → 关机序列 → 正常退出
make bench                # 启动耗时对比
```

集成测试全部跑在临时沙箱里（`--no-mount --no-reboot`），**不会**碰到你的
`/etc/rc.d`，也**不会**真的关机。

---

## 从 C++ 版切换

1. `cargo build --release && sudo make install`（`make` 也行，它内部就是这条 cargo 命令）：`/usr/sbin/sysxinit` 被替换，`initctl`、`sysxinit-shutdown` 一起换掉；
2. 把服务脚本放进 `/etc/rc.d`，指令写成 `# Restart: on-failure` 这种形式（旧的 `# TUX-Restart:` 也仍然认）；
3. 想验证再切：`sudo ./target/release/sysxinit --no-mount --no-reboot --services-dir /etc/rc.d --log-dir /tmp/sysxlog --run-dir /tmp/sysxrun`，
   然后 `initctl --run-dir /tmp/sysxrun status`；
4. 回滚：把原来的 init 二进制放回 `/usr/sbin` 即可，配置格式完全兼容。

## 后续可做

* 基于依赖图的反序关机（现在沿用 C++ 的"反文件序"）；
* cgroup v2 资源限制 / 进程组回收；
* 套接字激活（systemd `LISTEN_FDS`）；
* 服务超时看门狗（`Watchdog-Sec`）；
* `initctl` 的 `--json` 输出，方便脚本消费。
