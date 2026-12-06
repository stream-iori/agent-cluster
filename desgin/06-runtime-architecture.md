# Runtime 组件与恢复设计

## 1. 进程与连接

Rust/Tokio Runtime 是单机调度器。它使用 SQLite WAL、短事务和有界异步任务。Codex App Server 由独立服务管理，以专用 Unix socket 提供 WebSocket JSON-RPC。Rust Runtime 启停只管理自己的连接，App Server 进程、配置和版本有独立生命周期。一个 App Server 可以承载多个 Worker 的受管顶层 thread。[传输协议](08-codex-app-server-contract.md)

```mermaid
flowchart LR
    Client[CLI / 上层] --> App[Transition Service]
    Client --> Query[只读查询]
    Query --> State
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
| Runtime API | 验证调用者、解析命令，提交业务动作，或从已提交的 SQLite 快照读取运行状态。 |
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
3. 按 SQLite 中 Session 绑定的 `thread.id` 读取线程状态、轮次和 item 历史。通过已核实的原生轮次绑定定位原 Attempt 和 Turn，补收已完成结果，核对审批及目录占用。
4. 对确认仍活跃的受管线程重新订阅。核对开始读取时和订阅后收到的新观察，按原生标识合并。对刚结束的轮次补收历史并重新核对结算证据。
5. 同一事务记录恢复结果和剩余 Hold。恢复无阻塞且满足配额的调度。未知动作继续保留占用和证据缺口。

Runtime 只从一个受管状态目录写入任务线程。部署为对应 Runtime 提供专用控制 socket，并限制其他写入客户端。SQLite 锁保护本项目的调度进程。观察到外部输入或命名空间不符，冻结受影响的自动动作并记录冲突。

| 场景 | 处理 |
| --- | --- |
| 只有 Rust Runtime 重启 | App Server 仍运行。按同一 thread/turn 接回事件，或补收重启期间已结束的结果。 |
| App Server 自己退出或重启 | 先只读查历史。保留未知交付和停止占用，只有证据充分或经人工核实才结算。 |
| Rust 找不到 App Server | 退避重连，冻结新副作用。查询继续返回 SQLite 中已提交的状态与 attention，进度以重新取得的证据为准。 |
| 事件丢失或重复 | 通过 Session、原生 turn 和 item 识别事实，重新读取历史补缺。已结算的 Turn 继续使用原绑定。流式增量按当前连接处理，持久结果以可核对的快照或终态为准。 |
| `thread/start` 响应丢失 | 暂停发送 prompt。满足[准备阶段放弃条件](04-lifecycles.md#abandon-preparation)时，可关闭本地 Attempt 并释放占用，保留孤儿候选和创建未知证据。 |
| 从旧备份恢复 | 先隔离快照中的旧 outbox 和待审批项，只读核对外部进度。逐项恢复已核实的资源和动作。[备份恢复](05-data-and-actions.md#restore-backup) |

轮次或审批在对账期间可能继续变化。对账时缓存观察，结算前检查新到事件。重连只为查证和观察，新的生成仍需走有明确身份和意图的派发动作。[协议证据](08-codex-app-server-contract.md)

## 3. 派发与取消

派发顺序为保存输入和意图 → 提交命令与 outbox → 核对 thread 当前执行占用、实际沙箱权限和前序写入状态 → 在短事务中复核当前授权、Revision 和 Hold，并标记 dispatch_started → 发 `turn/start` → 保存外部响应、通知或未知。已开始且无法确认交付的请求，只读查历史和相关证据。[执行权限](01-context-and-decisions.md#workspace-permissions)

Task 首次派发前，核对受管 thread 当前没有活跃轮次。收到响应后，确认返回的原生轮次属于这次派发，再登记绑定。若返回已绑定的旧轮次，或归属仍无法确认，保存观察和冲突，保留现有绑定及占用，冻结相关派发并对账。响应、通知和历史均通过同一个状态转换入口补充证据。[原生身份与接口](08-codex-app-server-contract.md#native-identity)

取消顺序为记录请求并冻结新派发 → 撤销尚未开始的发送 → 核对目标原生 thread 和 turn → 按需发 `turn/interrupt` → 等终态并检查相关工具和写入 → 保存证据并结算。若之前的发送仍可能迟到，或写入静止无法核实，保留占用。以 SQLite 首个已提交的业务决定处理取消与自动结算的竞态。[结算规则](04-lifecycles.md)

自动结算由 Supervisor 在取得原生终态证据后推进。核实停止写入，完整捕获合同要求的产物，并持久化证据与引用，再提交终态和占用释放。遇到持久化失败或证据缺口时保留待结算状态，恢复后沿用原记录重试。调用方无需持续在线。

## 4. Runtime 控制接口

| 接口 | 行为 |
| --- | --- |
| `task.submit` | 幂等登记 Task 和输入版本，提交后返回 Task ID 与状态。 |
| `task.assign` | 选择 Worker，持久化分配并准备 Attempt、工作目录和 Session。 |
| `task.steer` | 对已核对且仍活跃的当前轮次补话，校验预期原生 turn ID，保存本次输入和结果。 |
| `task.cancel` | 持久化取消决定，按原生归属核对、停止和结算。 |
| `task.interrupt` | 按预期原生轮次 ID 中断当前活跃 Turn。若确认为中断且没有取消请求，Task 以中断原因为失败结算。 |
| `approval.respond` | 校验调用者、待响应请求、具体工具动作及目标。只向仍有效且符合本次授权的请求返回决定。 |
| `input.respond` | 校验调用者、问题和答案，先持久化回复，再回应有效的原生输入请求。 |
| `human.intervention.begin` / `human.intervention.end` | 暂停或恢复相关 Worker 的自动派发，继续观察，按明确决定处理当前任务。 |
| `session.inspect` / `session.archive` | 查看历史和受管引用，或归档本地 Session 记录。 |
| `workspace.inspect` / `changeset.capture` / `changeset.materialize` / `worktree.remove` | 读取、交接版本，或按授权和占用检查回收目录。 |

任务状态、搜索、执行明细、产物引用和待答问题通过只读接口提供。[运行查询](09-runtime-queries.md)

无界面驱动可在终端显示待答问题并从 stdin 取答案，或由调用方读取问题后提供答案。等待人输入与 WebSocket 收包独立进行，期间继续处理事件、取消和其他 Worker。消息类型和 `method` 决定分发，普通 Agent 文本继续交给输出流。[协议识别与回复](08-codex-app-server-contract.md#user-input)

保留既有 Project 和 Worker 的业务生命周期入口。操作旧会话时可以检查历史或创建关联新 Task。工具审批或询问持久化为待处理记录。重连后仅按仍能核对的请求响应，过期或无法核对的请求显示缺口，由人判断后续。Runtime 关闭期间的审批行为以实际部署版本的证据为准。

审批恢复分三类。已批准且可继续的工具执行纳入续跑验收。断线前已出现的待审批请求在重连后核对有效性。离线期间新出现的审批按部署版返回处理：请求仍有效则交给人，已被拒绝或轮次已结束则记录结果，后续动作重新走明确授权。

## 5. 容量与保留

分别计量活跃轮次、待结算执行、写入占用及磁盘使用。磁盘统计覆盖 App Server 历史、在途和保留中的 worktree、Artifact 及 SQLite/WAL。未知派发继续占用容量，已结算的空闲 thread 可以卸载，保留历史仍计入磁盘。

磁盘配额留出 SQLite、取消动作和关键结算证据的空间。最低预留量由 `min_settlement_free_bytes` 配置。部署通过独立卷或实际可执行的配额限制在途工具和历史写入侵占预留空间，监控阈值用于提前暂停新派发。达到阈值时优先保留结算所需记录，暂停非关键抓取，展示占用和回收候选，继续处理在途任务。若连关键记录也无法持久化，冻结新副作用，保留未结算占用并报告故障。

<a id="acceptance"></a>

## 6. 验收与实施顺序

| 验证 | 通过条件 |
| --- | --- |
| 连接与事件 | Fake JSON-RPC 覆盖握手、审批往返、事件先于响应、重复事件、历史分页和断线期间漏收。 |
| 用户选择 | 普通输出中的问句不产生请求。验证部署版的阻塞和非阻塞行为。终端等待时仍能收包，答案通过原请求 ID 回传，同一 Turn 继续。覆盖重复提交、取消、轮次先结束和断线后请求有效性未知。 |
| 补话与追加工作 | 运行中补话归入原 Turn。过期的预期轮次 ID 被拒绝。结束后的追加工作通过关联新 Task 提交。 |
| 原生轮次唯一归属 | 同一轮次的响应、通知和重连历史只形成一条绑定。重复绑定到另一本地 Turn 时，即使原 Turn 已结算也会被拒绝。返回旧轮次或归属不明时保留原绑定，冻结相关派发并对账。 |
| 派发不确定 | 丢失 `thread/start` 响应且能证明从未派发时，安全放弃本地准备；模拟迟到响应，确认旧 Attempt 保持终态。丢失 `turn/start` 响应时先对账，未知执行不重复派发。 |
| 隔离与取消 | A、B 两个 Worker 并行。取消 A，核对其目标和终态，确认 B 继续。A 的写入证据不足时继续持有目录占用。 |
| 自动结算 | 上层离线期间 Task 自动完成。后台工具仍在写时保持待结算和目录占用。完整捕获后确认缺少必要产物则失败。临时持久化故障恢复后继续同一次结算。取消与结算竞争时核对两种提交顺序及迟到的证据。 |
| 运行查询 | 联合使用搜索和筛选并正确翻页。App Server 断线时仍可读已记录状态与 attention。清理 worktree 后仍可查询历史时序和已保留的产物。 |
| 有效权限 | 在临时目录中验证只读 Worker 写入被拦截；Writer 可写自己的 worktree，向未授权目录写入被拦截。审批同时校验工具动作和目标。 |
| **Runtime 重启续跑** | 使用同一个独立 App Server，启动两个 Worker。让测试工具在断线窗口内继续做可观察的工作。终止并重启 Rust Runtime，验证原 thread/turn 的工具继续执行，接回在途轮次，补收断线期间完成的结果，各只登记一次。 |
| 离线期间的审批 | 分开验证已批准工具继续执行、已有审批重连，以及离线期间首次出现审批。按部署版记录继续、等待或拒绝，已无效请求交由人工处理后续。 |
| App Server 重启与旧备份恢复 | 单独终止 App Server 验证只读对账。恢复一份早于 `turn/start` 的 SQLite 备份，Codex 中保留已执行记录，确认旧动作被隔离且不重复发送。 |
| 存储与交接 | 验证 SQLite 排他约束、Artifact 断点及 ChangeSet 交接。达到磁盘阈值后，在途增长受部署配额约束，控制面仍可持久化取消动作和关键结算证据。 |

实施先验证协议和独立进程续跑，再实现领域事务、单 Worker 流程和并发结算，最后验证目录交接、容量及长时间运行。部署版本须通过含真实工具的续跑测试，才能作为首版发布后端。测试使用自己拥有的 thread、App Server 和工作目录。[协议基线](08-codex-app-server-contract.md)
