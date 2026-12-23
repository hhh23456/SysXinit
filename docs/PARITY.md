# C++ → Rust 对照表

原实现（C++）：`/home/h/code/Tux/SystemTuxD/`
新实现（本仓库，`sysXinit`）。所有 C++ 侧的函数/结构都能在 Rust 侧找到对应物（或明确记为"修正/删除"）。

## 文件级

| C++ | Rust | 说明 |
|-----|------|------|
| `TuxD.cpp` (`main`) | `crates/sysxinit/src/main.rs` | 引导顺序：block 信号 → 挂载 → 发现服务 → 启动 → 监督 → 关机 |
| `headers/SysMount.hpp` (`SysMount`) | `crates/sysXinit-core/src/mounts.rs` | 同一张挂载表，按组并行，mountinfo 解析修正，`/sys/fs/cgroup` 优先挂 cgroup2 |
| `headers/ServiceStart.hpp` (`ServiceStart`) | `crates/sysxinit/src/supervisor.rs` | 启动/监督/重启/防抖 |
| `headers/ServiceStart.hpp` (`ParseRestartPolicy`) | `crates/sysXinit-core/src/config.rs` (`parse_directives`, `Restart::parse`) | 指令解析更宽容，另支持 Type/Requires/After/Before/... |
| `headers/ServiceStart.hpp` (`InstallSignalHandlers`) | `crates/sysXinit-core/src/signals.rs` | 用 `pthread_sigmask` + `sigtimedwait` 代替 handler 里的 `volatile sig_atomic_t` |
| `headers/Shutdown.hpp` (`RunShutdownSequence`) | `crates/sysxinit/src/shutdown.rs` + `Supervisor::shutdown` | 钩子超时、真正的动作（poweroff/reboot/halt） |
| `headers/Shutdown.hpp` (`LoadServiceList`/`BuildServicePath`) | `crates/sysXinit-core/src/config.rs` (`parse_legacy_list`, `discover`) | 老配置回退路径保留 |
| `tools/tuxctl.cpp` | `crates/initctl/src/main.rs` | 命令集一致，优先走控制套接字 |
| `tools/tux-shutdown.cpp` | `crates/sysxinit-shutdown/src/main.rs` | 参数一致，动作不再被吞掉 |

## 函数级

| C++ | Rust | 差异 |
|-----|------|------|
| `ensure_dir` | `util::ensure_dir` | 语义相同（EEXIST 视为成功，非目录报错） |
| `is_mounted`（`mountinfo` 子串匹配） | `mounts::is_mounted` | 改为解析第 5 个字段并做八进制反转义，避免 `/run` 误匹配 `/run/lock` |
| `try_mount` | `mounts::mount_one` | 相同；新增 `MountOutcome` 便于测试 |
| `load_from_dir` | `config::scan_service_dir` | 相同筛选（普通文件 + 可执行），排序比较器等价 |
| `std::regex` 前缀排序 | `util::discovery_sort_key` | 去掉正则依赖，O(1) 解析数字前缀 |
| `start_one`（fork + dup2 + execl） | `process::spawn` | 增加 `setsid()`、清信号掩码、恢复 `SIGPIPE` 默认处置（Rust 运行时默认忽略它） |
| `sleep(1)` 串行启动 | `ordering::plan` + `Supervisor::start_batch` | **并行启动**，见 README |
| `waitpid(-1, WNOHANG)` 轮询 | `process::reap_any` + `Supervisor::poll_children` | 相同，另外 200ms 兜底轮询，SIGCHLD 丢了也不会漏 |
| `RegisterServicePid` / `UnregisterServicePid` | `Supervisor::pid_index` (HashMap) | 用哈希表替代线性 vector，注册/注销 O(1) |
| 反抖（60s 内 5 次） | `Unit::restarts` / `window_start` | 相同默认值，可配 `TUX-Max-Restarts`；额外支持 `TUX-Restart-Delay` |
| `HandleShutdownSignal`（置 flag） | `SignalWatcher`（sigwait 线程 → channel） | 主循环单线程处理状态，不存在 handler 竞争 |
| `RunShutdownSequence` 的钩子 | `shutdown::run_hooks` | 加**每个钩子的超时**，坏脚本不会再卡死关机 |
| `reboot(RB_POWER_OFF)` 固定 | `shutdown::perform_action` | **修正**：尊重请求的动作；sysrq 兜底仅在 PID 1 时使用 |
| `get_service_pid`（`popen("pgrep -f ...")`） | `control` 优先 + `process::find_pids_by_cmdline` 回退 | 不再起 shell，也不再猜 |
| `system("tail -N logfile")` | `util::tail_file` | 直接读文件 |

## 行为差异清单（有意为之）

1. **并行启动**：`--mode serial --serial-delay 1s` 可以完全复刻旧行为。
2. **子进程放进独立会话**（`setsid`）：`TUX-Setsid: no` 可关。
3. **重启策略解析放宽**：`#TUX-Restart = Failed` 这类写法现在能生效（旧版静默忽略）。
4. **关机动作被尊重**：旧版 `-r` 实际执行的是关机。
5. **`--no-reboot` / 非 PID 1 保护**：开发机上跑到关机会话也安全。
6. **控制套接字**：`initctl` 的状态来自 init 自己，而不是 `pgrep` 的猜测；
   没有套接字时自动回退，因此老 init 仍在运行时 `initctl` 照常工作。
7. **`SIGHUP` 支持 reload**：重扫服务目录，启动新增服务。
8. **进程树跟踪**（cgroup / session / `TUX-Exec:`）：守护化服务不再被误判为 stopped，
   `stop` 会杀整棵树。C++ 版只跟踪自己 fork 的那个进程，因此 `initctl status` 必然失真。
9. **`/sys/fs/cgroup` 挂 cgroup2 而不是 tmpfs**：C++ 版的挂载表会让
   `systemd-logind` 之类的服务 exit 1（非 systemd PID 1 下现在由 elogind 接管）。
10. **主动停止不算失败**：`initctl stop` 后用 SIGTERM 杀掉的服务不再显示为 failed。
