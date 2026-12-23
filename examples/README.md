# sysXinit 服务示例

把这里的脚本复制到 `/etc/rc.d/` 并 `chmod +x` 就能用。文件名里的数字前缀是**启动顺序**：

* 数字小的先启动；
* **数字相同**的服务并行启动（`--mode staged` 默认行为）；
* 没有数字前缀的服务排在最后，按名字顺序。

## 1. `10-example-service` — 最普通的守护服务

```sh
sudo install -m 755 examples/10-example-service /etc/rc.d/10-example-service
```

* `# TUX-Restart: on-failure` 表示脚本非 0 退出时自动重启；
* stdout/stderr 会被 init 重定向到 `/var/log/sysxinit/<服务名>.log`，
  可以用 `initctl logs 10-example-service` 看；
* 脚本应当捕获 `TERM`/`INT` 并优雅退出，关机时 init 会先发 `SIGTERM`。

## 2. `20-getty-service` — 需要自动重启的登录终端

`# TUX-Restart: always`：用户注销（agetty 正常退出）后也会被重新拉起。
脚本里对 `$1 = stop` 做了处理，因为 init 在关机时**会以 `stop` 参数调用一遍所有服务脚本**。

## 3. `30-notify-service` — 声明依赖 + 就绪通知

```sh
# TUX-Type: notify
# TUX-Requires: 10-example-service
```

* `TUX-Requires` 让本服务**等到 `10-example-service` 就绪**才启动；
* `TUX-Type: notify` 表示"我准备好之后会告诉你"：脚本往 `$TUX_NOTIFY_SOCKET`
  发一个 `READY=1` 数据报，init 收到后才启动下一阶段的服务；
* `TUX-Start-Timeout` 是等待上限，超时只会告警，不会卡住启动。

其它可用指令（全部写在 `#` 注释里，不影响脚本单独执行）：

| 指令 | 例子 |
|------|------|
| `TUX-After` | `# TUX-After: 08-dbus` |
| `TUX-Before` | `# TUX-Before: 40-user-session` |
| `TUX-Environment` | `# TUX-Environment: LANG=C.UTF-8 FOO=bar` |
| `TUX-Args` | `# TUX-Args: --verbose` |
| `TUX-Restart-Delay` | `# TUX-Restart-Delay: 500ms` |
| `TUX-Max-Restarts` | `# TUX-Max-Restarts: 5` |
| `TUX-Exec` | `# TUX-Exec: systemd-udevd`（守护化到 `setsid` 之外时用来识别进程） |

## 自己试一试（不会动到系统）

```sh
mkdir -p /tmp/systudemo/services /tmp/systudemo/log /tmp/systudemo/run
cp examples/* /tmp/systudemo/services/
./target/release/sysxinit --no-mount --no-reboot \
    --services-dir /tmp/systudemo/services \
    --log-dir /tmp/systudemo/log --run-dir /tmp/systudemo/run
# 另开一个终端：
initctl --run-dir /tmp/systudemo/run status
initctl --run-dir /tmp/systudemo/run logs 10-example-service 20
```

`--no-reboot` 保证它只停服务、绝不动电源，适合在开发机上观察行为。
