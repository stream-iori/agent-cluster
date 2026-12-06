# 生命周期与场景状态变化

## 1. 生命周期、控制状态、观察状态分开

业务阶段、暂停原因和原生执行状态分别记录。

| 层次 | 权威记录 | 示例 |
| --- | --- | --- |
| 业务生命周期 | Task / Attempt | running、awaiting_review、completed |
| 执行控制 | cancel request、ExecutionHold、reservation | 等待人、交付未知、禁止新 Turn |
| 交付与响应 | Turn + 发送 Action 的 Observation | acknowledged、unknown、responded |
| 外部观察 | Codex thread/turn/item Observation | thread active、turn interrupted、item completed |
| 资源保留 | AgentSession、Workspace | retained、archived、missing、removed |
| 访问占用 | Assignment、Attempt、WorkspaceAccess | released_at 是否为空 |

例如 Task canceled、Session retained、Workspace retained 可以同时成立。轮次结束、业务验收和写入静止分别结算。

本章状态名为设计契约，不声称现有 Python 已实现。图中省略的非法转换必须拒绝；API 的 attention 标签由控制记录派生。

## 2. Project

```mermaid
stateDiagram-v2
    [*] --> Active
    Active --> Paused: project.pause
    Paused --> Active: project.resume
    Active --> Completed: complete with unsettled-task decision
    Paused --> Completed: complete with unsettled-task decision
    Completed --> Active: project.reopen
    Completed --> Archived: project.archive
```

pause 停止新的自动派发，不自动中断已经运行的生成。complete 也不是停止命令；有未结算执行时，必须展示清单并记录人的处理决定。completed/archived 保留会话、worktree 和待处理控制记录。停止执行与资源回收各走独立动作。

## 3. Worker

Worker 不再使用把健康、分配、暂停混为一体的单一状态图：

```text
lifecycle: enabled → retired（显式）
health: healthy ↔ unhealthy / unknown（基于证据与显式恢复）
automation: enabled ↔ suspended
assignment: none → held → released
```

调度资格同时要求：Project active、Worker enabled/healthy、desired_enabled、automation enabled、无 assignment、无阻塞 Hold、资源配额满足。

unhealthy 保留原 assignment。恢复健康后继续检查该 assignment，不直接回 idle；有未结算 assignment 时不允许 retire 作为绕过取消的捷径。

## 4. Task

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Assigned: acquire assignment
    Assigned --> Running: execution ready
    Running --> AwaitingReview: validated result captured
    AwaitingReview --> Running: reject and authorize follow-up
    AwaitingReview --> Completed: task.accept with result version
    Queued --> Canceled: cancel before dispatch
    Assigned --> Canceled: cancel with no unresolved dispatch
    Assigned --> Queued: abandon verified preparation and explicitly requeue
    Running --> Canceled: cancellation settled
    AwaitingReview --> Canceled: cancellation settled
    Assigned --> Failed: explicit failure settlement
    Running --> Failed: explicit failure settlement
    AwaitingReview --> Failed: explicit failure settlement
```

- waiting_human、recovery_required、cancel_requested、cancel_uncertain 为 UI attention/control 标签，不是另一套业务生命周期。
- task.cancel 先创建取消记录、冻结新 dispatch，保留当前业务阶段；确认结算后才进入 canceled。
- completed 是验收结果，不自动释放执行占用；存在写入静止缺口时额外显示 settlement_pending。
- completed/canceled/failed 默认不重开。已完成后的追加要求创建关联 Task，保留原结论。
- 换 Session 时 Task 仍可保持 running，但必须先结算旧 Attempt，再创建新 Attempt。

## 5. Attempt

```mermaid
stateDiagram-v2
    [*] --> Preparing
    Preparing --> Running: thread and workspace ready
    Running --> Reported: validated result captured
    Reported --> Running: result rejected and follow-up authorized
    Reported --> Completed: accepted
    Preparing --> Interrupted: cancellation settled
    Running --> Interrupted: cancellation settled
    Reported --> Interrupted: cancellation settled
    Preparing --> Failed: explicit failure
    Running --> Failed: explicit failure
    Reported --> Failed: explicit failure
    Preparing --> Superseded: verified preparation abandoned
    Running --> Superseded: old execution settled
    Reported --> Superseded: old execution settled
```

等待、unknown 和人工介入通过 Hold 冻结，不复制成 Attempt 的 delivery_unknown/stop_unknown 状态。终态和 released_at 分别表示业务结论与执行占用结算，更新须遵守同一事务规则。

## 6. Turn 的正交状态

### 6.1 交付

```mermaid
stateDiagram-v2
    [*] --> Prepared
    Prepared --> Sending: dispatch committed
    Sending --> Acknowledged: matching RPC response
    Sending --> Unknown: timeout or crash
    Sending --> ConfirmedAbsent: verified no-effect failure
    Unknown --> ConfirmedDelivered: evidence or explicit human finding
    Unknown --> ConfirmedAbsent: evidence plus no outstanding dispatch
    Acknowledged --> ConfirmedDelivered: correlated native evidence
    ConfirmedAbsent --> Prepared: explicit retry with new send Action
```

确认未交付不能只靠等待超时。重新发送保留旧 Action 历史；如果旧调用仍可能迟到，不允许转 ConfirmedAbsent 或重发。

### 6.2 执行与中断

轮次执行状态为 not_started / unresolved / responded / interrupted / failed。中断状态为 none / requested / confirmed / unknown。可靠关联的终态到达时，可以原子补齐交付事实和轮次结果，即使客户端没有看到开始事件。

Turn 占用在轮次已结算，或明确未派发且已撤销时释放。若相关工具或目录状态仍未知，Attempt、assignment 和 WorkspaceAccess 继续保留。Writer 的 follow-up 即使沿用原 Attempt 和目录占用，也须等待上一轮相关写入静止。证据不足时保留追问为待派发。

## 7. 停止证据与执行静止

| 要确认的事实 | 依据 |
| --- | --- |
| 中断请求已受理 | 匹配的 `turn/interrupt` 响应 |
| 对应轮次已停止 | 同一原生 thread/turn 的终态事件或可信历史。因中断结束时状态为 `interrupted`。 |
| 当前受管写入已静止 | 可关联的工具结束证据及目录版本捕获。证据不全时，记录人工核实的范围与依据。 |
| 资源可回收 | 明确授权、归属检查、相关占用已结算 |

轮次终态与停止写入分别验证。一段时间内目录没有变化、只看到 thread idle、只收到 RPC 响应，均不足以确认所有写入已静止。取消需要排除未发送和迟到派发风险、核实轮次与写入停止，并保存最近证据，才可进入 canceled。证据不足显示 cancel_uncertain。

<a id="abandon-preparation"></a>

## 8. 准备阶段的退出

创建 thread 响应丢失时，可放弃本地准备。Runtime 在同一事务中冻结该 Attempt、撤销未开始的发送，并核实从未进入 `turn/start` 的发送边界。还要确认创建阶段的相关副作用已结束或已可靠隔离，无待结算工具或共享资源占用。符合条件时记录放弃、结算 Attempt 和相关占用，经明确授权可将 Task 重新排队。

原创建结果继续记为未知。迟到的创建响应只补充孤儿候选和证据，旧 Attempt 维持终态。若已有轮次可能派发，或创建阶段的副作用仍无法结算，保留对应 Hold 和占用。

## 9. Session 与 Workspace

Session 的引用状态为 pending_ref / available / unknown / unavailable，保留状态为 retained / archived。对应 thread 可能加载、空闲、活跃或卸载。断线与卸载只追加观察。授权重新打开会话时，仍检查原线程归属及运行事实。归档保留本地审计和历史引用。

Workspace 记录目录是否存在、保留或回收。WorkspaceAccess 通过独立记录标记 acquired / released。目录保留与写入占用可以同时存在。正常验收与取消都保留 worktree；显式回收前检查路径、授权和占用。

## 10. 联合状态变化

| 场景 | Task / Attempt | 执行占用与资源 |
| --- | --- | --- |
| 派发中 | assigned / preparing | 获取 assignment 和 Attempt；thread 归属未知时暂停发送 |
| 轮次已运行 | running / running | 保留 Turn 和相关目录占用 |
| 结果可审核 | awaiting_review / reported | 原结果保存，保留当前 assignment |
| 验收后写入仍未知 | completed / completed + settlement_pending | 保留相关 Attempt、assignment 和目录占用 |
| 验收或取消已结算 | completed 或 canceled | 释放本次执行占用，保留 thread、worktree 和 Artifact |
| 等待人或暂时断线 | 原业务阶段加对应 Hold | 已提交轮次以 App Server 为准，先保留占用 |
| Worker unhealthy | 原业务阶段 | 保留原 assignment，继续观察并对账 |

## 11. 竞态的结算规则

1. **取消先于发送**：同一 Worker 协调入口先取消未 dispatch 的 outbox；如果已经开始外部调用，按可能已发送处理，不能直接宣告 canceled。
2. **完成与取消竞争**：以 SQLite 已提交的业务决定和版本为准。完成先提交则取消返回 already_completed；取消先提交则结果仅作为证据，不自动验收。要改业务决定由人新建明确动作。
3. **结果被拒绝**：保留 Result 版本和理由；task.reject 的决定与授权继续可以是两个动作。授权前不自动发送 follow-up。
4. **新 Attempt**：先结算旧 Attempt 和所有未知 dispatch，不能用换 Session 绕过单一执行原则。
5. **归属异常**：保留旧 Observation。核对历史命名空间、thread、turn 和派发记录，证据不足交由人处理。
6. **Hold 解除**：只解除对应原因，不能一次 resume 顺带清除交付未知、健康异常等其他阻塞。

具体背景、动作过程和数据变化见 [8 个场景详解](07-scenario-walkthroughs.md)。
