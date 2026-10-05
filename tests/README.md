# tests/

Rust 测试在各 crate 的 `tests/` 下：

| 文件 | 覆盖 |
|---|---|
| `crates/nagi-core/tests/oracle.rs` | 与 Python `nagi.py` 的随机对拍（`fixtures/oracle.json`）+ 属性不变量 |
| `crates/nagi-core/src/model.rs`（单测） | claim/truth 类型、`Observed` serde、`Fact` 不可构造 |
| `crates/nagi-ipc/tests/protocol.rs` | claim 解析 / 握手 / 覆盖率 / 指纹 / 强类型往返与拒漂移 |
| `crates/nagi/tests/client.rs` | apply 顺序、失败、瞬时 status、并发告警、A4 |
| `crates/nagi/tests/loop_integration.rs` | `test_loop_integration.py` S1–S5 端口 + 影子模式 |
| `crates/nagi/tests/replay.rs` | `nagi replay` 决策流（与 Python shadow 脚本对齐） |
| `crates/nagi/tests/config.rs` | INI 解析、CLI 覆盖、缺省 |

移植自 Python 的套件（**原文件**，位于 `/root/nagi-backup/`）由
`scripts/run-all-tests.sh` 一并执行，作为 oracle 的健全性检查。

`tests/shadow/` 是 `scripts/shadow-soak.sh` 的产物（JSONL），已 gitignore。
