# Runtime 组件与恢复设计

## 1. 进程与连接

Rust/Tokio Runtime 是单机调度器。它使用 SQLite WAL、短事务和有界异步任务。Codex App Server 由独立服务管理，以专用 Unix socket 提供 WebSocket JSON-RPC。Rust Runtime 启停只管理自己的连接，App Server 进程、配置和版本有独立生命周期。一个 App Server 可以承载多个 Worker 的受管顶层 thread。[传输协议](08-codex-app-server-contract.md)

```mermaid
flowchart LR
    Client[CLI / Leader] --> App[Transition Service]
    Scheduler[Scheduler / Worker Supervisor] --> App
    App <--> State[(SQLite 与 Outbox)]
    State --> Executor[Action Executor]
    Executor <--> Adapter[Codex Adapter]
    Adapter <-->|Unix socket| Server[独立 Codex App Server]
    Adapter --> Recover[事件分发与对账]
    Recover --> App
    Executor --> Git[Git / Workspace]
    Executor --> Files[Artifact Store]
    Executor --> App
```

| 模块 | 职责 |
| --- | --- |
| Runtime API | 验证调用者、解析命令，提交业务动作并返回 Action ID 或查询结果。 |
| Transition Service | 唯一业务写入入口。管理授权、业务版本、事务、占用和 outbox。 |
| Scheduler / Supervisor | 调度符合资格的任务，在每个 Worker 内串行协调派发、介入和取消。 |
| Action Executor | 执行持久步骤，报告已知或未知结果。 |
| Codex Adapter | 执行握手、匹配请求、分发事件与审批、查询历史，报告原生事实。 |
| Git / Workspace 与 Artifact Store | 创建、物化工作目录，捕获不可变 ChangeSet 和证据，执行已授权的回收。 |

领域逻辑与 Codex 消息类型隔离。配置变更、用户命令、调度建议及外部观察都经过同一状态转换入口。

<a id="recovery"></a>

## 2. 启动与恢复

1. 获取状态目录的进程锁，加载 SQLite、未结算动作、待处理审批和证据引用。此时冻结新派发。
2. 连接专用 App Server，握手并开始收集通知。校验部署版本和能力。用配置的历史命名空间及已登记 thread 的可验证身份核对归属。socket 路径相同只证明连接到了该地址。
3. 按 SQLite 登记的 thread ID 读取线程状态、轮次和 item 历史。查找原有轮次和可补收的结果，核对待处理审批及目录占用。
4. 对确认仍活跃的受管线程重新订阅。核对开始读取时和订阅后收到的新观察，按原生标识合并。对刚结束的轮次补收历史并重新验证业务结果。
5. 同一事务记录恢复结果和剩余 Hold。恢复无阻塞且满足配额的调度。未知动作继续保留占用和证据缺口。

Runtime 只从一个受管状态目录写入任务线程。部署为对应 Runtime 提供专用控制 socket，并限制其他写入客户端。SQLite 锁保护本项目的调度进程。观察到外部输入或命名空间不符，冻结受影响的自动动作并记录冲突。

| 场景 | 处理 |
| --- | --- |
| 只有 Rust Runtime 重启 | App Server 仍运行。按同一 thread/turn 接回事件，或补收重启期间已结束的结果。 |
| App Server 自己退出或重启 | 先只读查历史。保留未知交付和停止占用，只有证据充分或经人工核实才结算。 |
| Rust 找不到 App Server | 退避重连，冻结新副作用。已提交工作的进度以重新取得的证据为准。 |
| 事件丢失或重复 | 按 thread/turn/item 识别事实，重新读取历史补缺。流式增量按当前连接处理，持久结果以可核对的快照或终态为准。 |
| `thread/start` 响应丢失 | 记录创建未知。无法证实归属时，保留相关占用，暂停发送 prompt。 |

轮次或审批在对账期间可能继续变化。对账时缓存观察，结算前检查新到事件。重连只为查证和观察，新的生成仍需走有明确身份和意图的派发动作。[协议证据](08-codex-app-server-contract.md)

## 3. 派发与取消

派发顺序为保存输入和意图 → 提交命令与 outbox → 标记 dispatch_started → 核对 thread 当前执行占用 → 发 `turn/start` → 保存外部响应、通知或未知。已经开始且无法确认交付的请求，只读查历史和相关证据。

取消顺序为记录请求并冻结新派发 → 撤销尚未开始的发送 → 核对目标原生 thread 和 turn → 按需发 `turn/interrupt` → 等终态并检查相关工具和写入 → 保存证据并结算。若之前的发送仍可能迟到，或写入静止无法核实，保留占用。以 SQLite 首个已提交的业务决定处理取消与验收的竞态。[结算规则](04-lifecycles.md)

## 4. Runtime 控制接口

| 接口 | 行为 |
| --- | --- |
| `task.submit` / `task.assign` | 建立任务、分配 Worker、准备工作目录和受管 thread。 |
| `task.steer` | 对已核对且仍活跃的当前轮次补话，校验预期原生 turn ID，保存本次输入和结果。 |
| `task.follow_up` | 当前轮结算、同一 Task 和 Attempt 仍可继续时，在原 thread 发新轮次。 |
| `task.accept` / `task.reject` / `task.cancel` | 按版本记录决定。授权继续和拒绝结果各有独立记录。 |
| `task.interrupt` | 明确请求停止该 Task 仍可核实的活跃轮次。可用于验收后尚未结算的执行，保留既有业务决定。 |
| `approval.respond` | 校验调用者、目标和待响应请求，将决定回到仍有效的 App Server 请求。 |
| `human.intervention.begin` / `human.intervention.end` | 暂停或恢复相关 Worker 的自动派发，继续观察，按明确决定处理当前任务。 |
| `session.inspect` / `session.archive` | 查看历史和受管引用，或归档本地 Session 记录。 |
| `workspace.inspect` / `changeset.capture` / `changeset.materialize` / `worktree.remove` | 读取、交接版本，或按授权和占用检查回收目录。 |

保留既有 Project 和 Worker 的业务生命周期入口。操作旧会话时可以检查历史或创建关联新 Task。工具审批或询问持久化为待处理记录。重连后仅按仍能核对的请求响应，过期或无法核对的请求显示缺口，由人判断后续。Runtime 关闭期间的审批行为以实际部署版本的证据为准。

## 5. 容量与保留

分别计量配置 Worker、活跃轮次、待结算执行、写入占用和保留数据的磁盘大小。未知派发继续占用容量。已结算的空闲 thread 可以卸载，已保留的 thread 历史、worktree 和 Artifact 仍占磁盘。配额不足时暂停受影响的新分配，展示占用和回收候选，继续观察已有任务。

<a id="acceptance"></a>

## 6. 验收与实施顺序

| 验证 | 通过条件 |
| --- | --- |
| 连接与事件 | Fake JSON-RPC 覆盖握手、审批往返、事件先于响应、重复事件、历史分页和断线期间漏收。 |
| 派发不确定 | 分别丢失 `thread/start` 与 `turn/start` 响应。查证前保留占用，历史中无法确认的请求保持未知，原请求无重复执行。 |
| 隔离与取消 | A、B 两个 Worker 并行。取消 A，核对其目标和终态，确认 B 继续。A 的写入证据不足时继续持有目录占用。 |
| **Runtime 重启续跑** | 使用同一个独立 App Server，启动两个 Worker。让测试工具在断线窗口内继续做可观察的工作。终止并重启 Rust Runtime，验证原 thread/turn 的工具继续执行，接回在途轮次，补收断线期间完成的结果，各只登记一次。 |
| 审批与 App Server 重启 | 覆盖待审批时断线。仅处理重新核对为有效的请求。单独终止 App Server，验证只读对账、未知处理和占用保留。 |
| 存储与交接 | 验证 SQLite 排他约束、派发前后崩溃、Artifact 断点、Write/Review/修复之间的 ChangeSet 交接和容量耗尽。 |

实施先验证协议和独立进程续跑，再实现领域事务、单 Worker 流程和并发结算，最后验证目录交接、容量及长时间运行。部署版本须通过含真实工具的续跑测试，才能作为首版发布后端。测试使用自己拥有的 thread、App Server 和工作目录。[协议基线](08-codex-app-server-contract.md)
