# Agent Cluster 长期 Runtime 设计

目标是用 Rust/Tokio 实现单机调度器，由独立驻留的 Codex App Server 执行任务。Rust Runtime 重启期间，已提交且可继续的轮次在 App Server 内继续执行。重连后接回原轮次或补收结果。人工通过 Runtime 查看历史、审批、补话和取消。当前 Python CLI 仍可作为行为对照，本文描述目标架构。

```mermaid
flowchart LR
    Human[人 / Leader] --> Runtime[Rust Runtime]
    Runtime --> DB[(SQLite 状态与审计)]
    Runtime --> Artifacts[结果、证据与 ChangeSet]
    Runtime <-->|Unix socket JSON-RPC| Codex[独立 Codex App Server]
    Codex --> A[Worker A 的任务 thread]
    Codex --> B[Worker B 的任务 thread]
```

| 文档 | 内容 |
| --- | --- |
| [01 设计边界与决策](01-context-and-decisions.md) | 归属、会话内接管、续跑和资源保留 |
| [02 场景动线](02-scenario-flows.md) | 派发、验收、取消与重连 |
| [03 领域模型](03-domain-model.md) | 角色、任务、会话和执行占用 |
| [04 生命周期](04-lifecycles.md) | 状态转换、停止证据和竞态结算 |
| [05 数据与动作](05-data-and-actions.md) | 配置、SQLite、Artifact 和外部动作 |
| [06 Runtime 架构](06-runtime-architecture.md) | 进程边界、控制接口、恢复和发布门槛 |
| [07 场景详解](07-scenario-walkthroughs.md) | 八个可用于验证设计的例子 |
| [08 Codex App Server 协议](08-codex-app-server-contract.md) | 官方契约、本机 schema 基线和待实测行为 |

## 核心关系

- Project 管目标和授权。Worker 是长期角色，固定归属一个 Project，一次只执行一个 Task。
- 新 Task 使用新 Codex thread。同一 Attempt 内的追问沿用 thread，已验收后的追加要求创建关联任务，显式带入结果和 ChangeSet。
- 轮次终态、业务验收、写入停止和资源保留分开记录。证据不足时保留相关占用。
- SQLite 保存业务事实和动作审计。Codex 历史提供执行证据，关键证据另外保存为 Artifact。

## 八个场景

- [S1 未验收追问与已验收追加](07-scenario-walkthroughs.md#s1)
- [S2 未提交代码的跨 worktree 交接](07-scenario-walkthroughs.md#s2)
- [S3 人工接管当前会话](07-scenario-walkthroughs.md#s3)
- [S4 派发、取消和完成竞争](07-scenario-walkthroughs.md#s4)
- [S5 Runtime 重启时原轮次继续运行](07-scenario-walkthroughs.md#s5)
- [S6 线程创建或轮次归属不明](07-scenario-walkthroughs.md#s6)
- [S7 结果被拒绝后的继续执行](07-scenario-walkthroughs.md#s7)
- [S8 活跃执行、待结算占用和磁盘容量](07-scenario-walkthroughs.md#s8)

**首版发布门槛**是在工具正在运行时重启 Rust Runtime，验证同一 App Server 上的同一轮次继续运行，重连后能够接回或补收结果。运行验证状态及故障场景见 [Runtime 验收](06-runtime-architecture.md#acceptance)。
