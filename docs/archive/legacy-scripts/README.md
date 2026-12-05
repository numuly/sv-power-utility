# 归档：Python 栈的退役脚本（r212）

这里的文件**只是历史参考**，不在 `scripts/`、不进任何包、也不会被门禁或运维流程调用。

| 文件 | 原用途 | 退役原因 |
|---|---|---|
| `panafanpwrd-state-patch` | 给 Python 执行器 `panafanpwrd` 打只读 `state` 命令（EC50 温度 + `CEFM/EPLE/PEN1/PEN2`） | Python 执行器已退役；`sv-hw` 原生提供 `state` |
| `panafanpwrd-pl-patch` | 给 `panafanpwrd` 打带守卫的 `set-power-limits` | 同上；`sv-hw` 原生提供 `set-power-limits` |
| `stack-ab.py` | 跨“旧 Python 栈 / 新 Rust 栈”的 A/B 对比 | Python 栈已不存在，工具无法运行；包不再安装它 |

- 归档动作：r212（2026-12-06）。`deploy.sh` 仍保留 `remove /usr/local/bin/panafanpwrd-*-patch`，
  因为跑过旧部署的机器上还可能有已安装副本。
- 不要在现在的 v2 栈上运行这些脚本：它们会去找 `/usr/local/bin/panafanpwrd`、
  `/run/panafanpwr.sock`、`panafanpwrd-ppd.service` 等已删除的对象。
- 历史背景见 `docs/archive/HISTORY.md`。
