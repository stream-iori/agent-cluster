# 生命周期与场景状态变化

## 1. 生命周期、控制状态、观察状态分开

业务阶段、暂停原因和原生执行状态分别记录。

| 层次 | 权威记录 | 示例 |
| --- | --- | --- |
| 业务生命周期 | Task / Attempt | queued、running、completed |
| 执行控制 | cancel request、ExecutionHold、reservation | 等待人、交付未知、禁止新 Turn |
| 交付与响应 | Turn + 发送 Action 的 Observation | acknowledged、unknown、responded |
| 外部观察 | Codex thread/turn/item Observation | thread active、turn interrupted、item completed |
| 资源保留 | Session、Workspace | retained、archived、missing、removed |
| 访问占用 | Assignment、Attempt、WorkspaceAccess | released_at 是否为空 |

例如 Task canceled、Session retained、Workspace retained 可以同时成立。轮次结束、写入静止和 Task 终态分别记录。

图中的箭头定义合法转换。API 的 attention 标签由控制记录派生。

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
    Assigned --> Running: execution confirmed
    Assigned --> Queued: abandon verified preparation and explicitly requeue
    Queued --> Canceled: cancel before dispatch
    Assigned --> Canceled: cancellation settled
    Running --> Canceled: cancellation settled
    Running --> Completed: success and settlement committed
    Assigned --> Failed: preparation failure settled
    Running --> Failed: execution or output failure settled
```

- 原生通知或历史可补齐漏掉的轮次开始事实。若先收到可靠的终态，可在同一事务中补记合法阶段，再提交可确定的结算。开始时间缺证据时保持为空。
- `completed` 要求关联的原生轮次成功、必要产物已持久化登记、受管写入已确认静止。Task 终态和本次仍持有的领域占用释放在同一 SQLite 事务提交。
- 轮次明确失败、未提交取消请求时被中断，或完整捕获后确认必要产物缺失或格式无效时，保存理由和可得证据，待安全释放占用后结算为 `failed`。非必要产物可缺省，已有的部分产物可独立登记。
- 写入静止、捕获完整性或持久化仍不确定时，保留当前阶段，显示 `settlement_pending` 和具体原因。恢复后重试证据读取、捕获和结算。
- `task.cancel` 先持久化取消请求并冻结派发，完成停止与结算后才进入 `canceled`。等待审批、恢复不明和取消待结算均展示为 attention。
- 原生阻塞输入仍在等待时，Task 保持 `running`，展示 `waiting_user_input` 并保留本次占用。回传答案后继续观察原 Turn。请求关闭时解除其对应 Hold。轮次一旦结束，就按终态与证据推进结算，未答问题同时失效。
- 一次工作轮次自动结算。后续工作提交关联 Task。上层何时查询、评测或集成由上层决定。

## 5. Attempt

```mermaid
stateDiagram-v2
    [*] --> Preparing
    Preparing --> Running: execution confirmed
    Running --> Completed: successful task settlement
    Preparing --> Interrupted: cancellation settled
    Running --> Interrupted: interrupted execution settled
    Preparing --> Failed: preparation failure settled
    Running --> Failed: execution or output failure settled
    Preparing --> Superseded: verified preparation abandoned
```

等待、未知和人工介入通过 Hold 表达。Attempt 终态保存这次执行方案的结论，`released_at` 另外保存释放时间。Task 终态的结算事务同步更新对应 Attempt 及仍持有的占用。

## 6. Turn 的正交状态

### 6.1 交付

```mermaid
stateDiagram-v2
    [*] --> Prepared
    Prepared --> Sending: dispatch committed
    Sending --> Acknowledged: matched response with verified turn identity
    Sending --> ConfirmedDelivered: correlated native evidence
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

执行中补话的 Action 归入原 Turn。轮次结束后的追加工作由新 Task 发起。轮次结算后保留其原生绑定，收到迟到或重复证据时按原绑定补记。

Turn 占用在轮次已结算，或明确未派发且已撤销时释放。工具或目录状态未知时，继续保留对应的 Attempt、assignment 和 WorkspaceAccess，并展示阻塞原因。

<a id="stop-evidence"></a>

## 7. 停止证据与执行静止

| 要确认的事实 | 依据 |
| --- | --- |
| 中断请求已受理 | 匹配的 `turn/interrupt` 响应 |
| 对应轮次已停止 | 同一原生 thread/turn 的终态事件或可信历史。因中断结束时状态为 `interrupted`。 |
| 当前受管写入已静止 | 可关联的工具结束或可靠隔离证据，覆盖 Shell、原生 Subagent 和其他可能后台写入的执行。捕获目录版本作为产物证据。人工核实时保存范围与依据。 |
| 资源可回收 | 明确授权、归属检查、相关占用已结算 |

轮次终态与停止写入分别验证。一段时间内目录没有变化、只看到 thread idle、只收到 RPC 响应，均不足以确认所有写入已静止。取消需要排除未发送和迟到派发风险、核实轮次与写入停止，并保存最近证据，才可进入 canceled。证据不足显示 cancel_uncertain。

满足轮次终态和写入静止，或明确未派发且无迟到风险时，按持久证据归还原生轮次额度。额度用于新派发限流。Turn、Attempt、Worker assignment 和 WorkspaceAccess 等领域占用沿原生命周期推进，剩余占用与 Task 终态同事务释放。停止或交付未知时保留相应额度和占用。[容量口径](06-runtime-architecture.md#capacity)

<a id="abandon-preparation"></a>

## 8. 准备阶段的退出

创建 thread 响应丢失时，可放弃本地准备。Runtime 在同一事务中冻结该 Attempt、撤销未开始的发送，并核实从未进入 `turn/start` 的发送边界。还要确认创建阶段的相关副作用已结束或已可靠隔离，无待结算工具或共享资源占用。符合条件时记录放弃、结算 Attempt 和相关占用，经明确授权可将 Task 重新排队。

原创建结果继续记为未知。迟到的创建响应只补充孤儿候选和证据，旧 Attempt 维持终态。若已有轮次可能派发，或创建阶段的副作用仍无法结算，保留对应 Hold 和占用。

## 9. Session 与 Workspace

Session 的引用状态为 pending_ref / available / unknown / unavailable，保留状态为 retained / archived。对应 thread 可能加载、空闲、活跃或卸载。断线与卸载只追加观察。授权重新打开会话时，仍检查原线程归属及运行事实。归档保留本地审计和历史引用。

Workspace 记录目录是否存在、保留或回收。WorkspaceAccess 通过独立记录标记 acquired / released。目录保留与写入占用可以同时存在。结算与取消都保留 worktree；显式回收前检查路径、授权和占用。

## 10. 联合状态变化

| 场景 | Task / Attempt | 执行占用与资源 |
| --- | --- | --- |
| 派发中 | assigned / preparing | 获取 assignment 和 Attempt；thread 归属未知时暂停发送 |
| 轮次已运行 | running / running | 保留 Turn 和相关目录占用 |
| 原生轮次已结束，证据或持久化仍有缺口 | 原阶段 + `settlement_pending` | 保留受影响的执行占用，继续只读查证或补存 |
| 自动结算已提交 | completed / failed / canceled | 释放本次执行占用，保留 thread、worktree 和已登记 Artifact |
| 等待人或暂时断线 | 原业务阶段加对应 Hold | 已提交轮次以 App Server 为准，先保留占用 |
| Worker unhealthy | 原业务阶段 | 保留原 assignment，继续观察并对账 |

## 11. 竞态的结算规则

1. **取消先于发送**：同一 Worker 协调入口先撤销尚未进入发送边界的待处理动作；如果已经开始外部调用，按可能已发送处理，不能直接宣告 canceled。
2. **结算与取消竞争**由先提交的 SQLite 决定裁定。结算先提交时返回已存在的终态。取消请求先提交时继续取消流程，迟到的原生成功和产物仍可保存为证据。终态保留原决定。
3. **重复结算**按原 Attempt、Turn 和结算动作去重。重复通知、历史补收或持久化重试可补充证据，沿用已提交的终态和时间戳。
4. **安全重新准备**先结算旧 Attempt 和原有占用，只在确认从未交付且旧派发无迟到风险时允许重新准备。已进入轮次执行的工作按原绑定恢复。
5. **归属异常**保留原 Observation 和 Turn 绑定。若响应指向另一个已绑定轮次，或预期的新轮次无法核实，冻结相关派发，按历史命名空间、thread、turn 和派发记录对账。
6. **Hold 解除**：只解除对应原因，不能一次 resume 顺带清除交付未知、健康异常等其他阻塞。

具体背景、动作过程和数据变化见 [10 个场景详解](07-scenario-walkthroughs.md)。
