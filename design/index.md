# Agent Cluster 长期 Runtime 设计

目标是用 Rust/Tokio 实现单机调度器，由独立驻留的 Codex App Server 执行任务。Rust Runtime 重启期间，已提交且可继续的轮次在 App Server 内继续执行。重连后接回原轮次或补收结果。Runtime 自动结算 Task，保留可查询的运行状态、耗时和产物引用。人或上层系统可以审批、补话、取消，也可按需拉取数据开展评测和集成。本文描述目标架构，运行验证状态见协议章。

```mermaid
flowchart LR
    Human[人 / Leader / 上层] <-->|控制与查询| Runtime[Rust Runtime]
    Runtime --> DB[(SQLite 状态与审计)]
    Runtime --> Artifacts[结果、证据与 ChangeSet]
    Runtime <-->|Unix socket JSON-RPC| Codex[独立 Codex App Server]
    Codex --> A[Worker A 的任务 thread]
    Codex --> B[Worker B 的任务 thread]
```

| 文档 | 内容 |
| --- | --- |
| [01 设计边界与决策](01-context-and-decisions.md) | 归属、会话内接管、续跑和资源保留 |
| [02 场景动线](02-scenario-flows.md) | 派发、结算、取消与重连 |
| [03 领域模型](03-domain-model.md) | 角色、任务、会话和执行占用 |
| [04 生命周期](04-lifecycles.md) | 状态转换、停止证据和竞态结算 |
| [05 数据与动作](05-data-and-actions.md) | 配置、SQLite、Artifact 和外部动作 |
| [06 Runtime 架构](06-runtime-architecture.md) | 模块边界、事件交接、控制接口、恢复和发布门槛 |
| [07 场景详解](07-scenario-walkthroughs.md) | 十个可用于验证设计的例子 |
| [08 Codex App Server 协议](08-codex-app-server-contract.md) | 原生接口、恢复和[输入请求识别与回复](08-codex-app-server-contract.md#user-input) |
| [09 运行查询](09-runtime-queries.md) | 状态、搜索、执行明细、时间口径和产物引用 |

## 核心关系

```text
Project → Task → Attempt → Turn ──绑定──→ Codex turn.id
                    └─引用──→ Session ──绑定──→ Codex thread.id
```

- Project 管目标和授权。Worker 是长期角色，固定归属一个 Project，一次只执行一个 Task。
- Attempt 固定一次执行方案，首版使用独立 Session。一个 Task 执行一个工作轮次。运行中补话归入原 Turn，轮次结束后的追加工作创建关联 Task。
- Session 绑定 `thread.id`，Turn 绑定所在 Session 中的 `turn.id`。已结算的轮次继续保留身份映射，供重连和历史对账复用。
- 轮次终态、写入静止和 Task 结算分别记录。原生轮次额度按停止证据归还，Task 终态与剩余领域占用释放在同一事务提交。
- SQLite 保存业务事实和动作审计。Codex 历史提供执行证据，关键证据另外保存为 Artifact。

## 十个场景

- [S1 运行中补话与轮次结束后的追加](07-scenario-walkthroughs.md#s1)
- [S2 未提交代码的跨 worktree 交接](07-scenario-walkthroughs.md#s2)
- [S3 人工接管与无界面回复用户选择](07-scenario-walkthroughs.md#s3)
- [S4 派发、取消和完成竞争](07-scenario-walkthroughs.md#s4)
- [S5 Runtime 重启时原轮次继续运行](07-scenario-walkthroughs.md#s5)
- [S6 线程创建或轮次归属不明](07-scenario-walkthroughs.md#s6)
- [S7 必要产物缺失与上层评测](07-scenario-walkthroughs.md#s7)
- [S8 活跃执行、待结算占用和磁盘容量](07-scenario-walkthroughs.md#s8)
- [S9 CLI、提示词和帮助文本迭代](07-scenario-walkthroughs.md#s9)
- [S10 多 Worker 并行与上层汇总](07-scenario-walkthroughs.md#s10)

**首版发布门槛**是在工具正在运行时重启 Rust Runtime，验证同一 App Server 上的同一轮次继续运行，重连后能够接回或补收结果。运行验证状态及故障场景见 [Runtime 验收](06-runtime-architecture.md#acceptance)。
