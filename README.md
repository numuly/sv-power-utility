# SV Power Utility

松下 Let's Note CF-SV1（CFSV1*）专用的风扇与功耗治理器：按温度闭环控制风扇转速和 CPU 功率。
其他机型不做任何硬件写入。

程序分两部分：非特权的 `sv` 负责决策，通过 `/run/sv/control.sock` 向特权进程 `sv-hw` 发指令；
`sv-hw` 是唯一写入 EC 的进程。

## 依赖

- `acpi_call-dkms`（必需）：提供 `/proc/acpi/call`，是读写 EC 的通道。Debian/Ubuntu 用包名
 `acpi-call-dkms`，Arch 在 `[extra]`，Fedora 需从 COPR 或本地缓存安装。
- `systemd`、`python3`、`bash`：部署脚本、热哨兵和采样工具依赖。

## 构建

```sh
cargo build --release --offline --locked -p sv
```

最低 Rust 版本 1.89；`rust-toolchain.toml` 固定复现版本 1.100.0。产物为 `target/release/sv`。

## 使用

运行 `sv` 打开控制台：显示状态与读数，按 `1`-`4` 选档位，`r` 睿频，`f` 固件/闭环，
`t` 托盘自启，`d` 详情，`q` 退出。其他 `sv` 命令供脚本使用，见 `sv help --all`。


## 上线 / 回滚

```sh
sudo scripts/deploy.sh --build             # 安装二进制和 systemd 单元
sudo scripts/deploy.sh --build --dry-run   # 只安装，不重启服务
sudo scripts/rollback.sh                   # 恢复上一版完整 v2 release
sudo scripts/rollback.sh --check           # 只做预检，不改动任何东西
```

详见 `DEPLOYMENT.md`。

## 安全

- 失效方向始终偏向更凉：基线为 cool，治理器退出时拉回 cool。
- 写入 EC 的命令只接受 root 和 `sv` 服务账号；`sv-ctl` 组仅有读权限。
- 独立热哨兵（`sentinel/`）在温度超阈值、服务 failed 或心跳超时三种情况下停止治理器并强制冷却；
 心跳使用 `CLOCK_BOOTTIME`，不受系统挂起和 NTP 校时影响。
- `acpi_call` 缺失时，`sv-acpi-guard` 用本地缓存重建内核模块。

## 测试

```sh
scripts/run-all-tests.sh
```

包含 Rust 单元测试、协议测试、行为回放、门禁检查以及移植的 Python 测试套件；
详见 `docs/GATES.md`。

## 文档

`AGENTS.md`（代理操作手册）、`DESIGN.md`（设计历史）、`docs/`（文档索引）、
`REPRODUCIBLE.md`（复现构建）。内容冲突时以代码为准。
