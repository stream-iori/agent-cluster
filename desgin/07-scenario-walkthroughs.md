# 八个场景详解

以“重构登录功能”为例。Writer 和 Reviewer 是 Project 的长期 Worker，A、B 是 Task，C1、C2 是不同代码版本。保留现场、结算占用和业务验收分别记录。待验证的 Codex 行为见[协议与验证边界](08-codex-app-server-contract.md)。

| 场景 | 核心问题 |
| --- | --- |
| S1 | 一句“接着改”属于原任务，还是已验收后的新要求？ |
| S2 | 两个独立 worktree 怎样交接未提交代码？ |
| S3 | 人怎样给原轮次补话、审批或取消？ |
| S4 | 派发、取消和验收同时发生，以谁为准？ |
| S5 | Rust Runtime 重启后怎样接回原轮次？ |
| S6 | 响应丢失后，怎样确定 thread 或 turn 是哪一次请求的？ |
| S7 | 结果不合格，怎样保留记录并继续修复？ |
| S8 | 长期保留证据时，怎样看清剩余容量？ |

<a id="s1"></a>

## S1. 未验收追问，与已验收后的追加要求

### 背景

你给 Writer 一个 Task A：“实现账号密码登录，并通过约定测试”。它输出代码，但你还没有点击验收。你说：“错误提示还不对，再改一下。”

第二种情况是：你已经验收 Task A，过了一天又说：“现在增加短信登录。”

先按验收状态和原任务目标区分继续执行与新任务，再决定使用哪份上下文。

### 一次操作的具体过程

1. Writer 完成第一轮响应，Runtime 保存 Result R1。
2. Runtime 校验 R1 的格式和来源，A 进入“等待验收”。
3. 若你认为 R1 没满足原要求，记录拒绝理由，明确授权继续。
4. 同一执行策略下，在 A 内追加一次交互；旧 R1 不覆盖。
5. 若 A 早已验收完成，则创建 Task B，并记录 B 是 A 的后续动作。
6. B 使用自己的 thread，显式引用 A 的结果或代码版本。

```mermaid
flowchart TD
    Request[人提出继续修改] --> Accepted{原 Task 已验收}
    Accepted -- 否 --> Scope{仍在原目标范围}
    Scope -- 是 --> Same[原 Task 内新 Turn]
    Scope -- 否 --> New[创建关联的新 Task]
    Accepted -- 是 --> New
    Same --> Existing[同策略沿用原 thread]
    New --> Fresh[新 thread，引用确认的上下文]
```

### 为什么必须区分

如果把第二种情况也塞回 A，那么昨天“已经完成”的记录今天又变成“执行中”，之前的验收、耗时和成果版本都变得含糊。如果第一种情况每次都创建新 Task，原任务是否达标又被拆散了。

采用规则：**未验收且仍在原目标内，继续原 Task；已验收或新增目标，创建关联 Task。Task 身份不由 Session 是否复用决定。**

### 模型与三种数据形态

| 对象/数据 | 原任务内修复 | 已完成后的追加 |
| --- | --- | --- |
| Task/Attempt | A awaiting_review → running；策略不变则沿用 Attempt | A 保持 completed；创建 B |
| Session | 同一 Attempt 沿用原 thread，换策略先结算旧执行 | 新 thread，保留原历史 |
| config.toml | 不改 | 不改 |
| SQLite | 追加拒绝/继续决定、新 Turn | 新 Task、follows_up 关系、输入版本 |
| Artifact | 新 prompt、R2，不覆盖 R1 | B 的合同和产物，引用 A 的确定版本 |

### 异常与待选择项

若旧 Turn 是否结束仍未知，先只读对账或由人核实。Writer 还须核实上一轮相关写入已静止，才能继续派发。

本轮规则已经采用。UI 可以把两个入口写成“修复这次结果”和“基于结果创建新任务”，无需用户自己判断 Attempt 编号。

<a id="s2"></a>

## S2. 实现 → 审查 → 修复，如何传递未提交代码

### 背景

你要求不同 Writer Task 使用独立 worktree，同时不自动 commit。

假设 Writer 在目录 A 修改了登录代码，还新增了一个文件，但这些改动都没有提交。Reviewer 找出问题，你再发出修复 Task B。

如果只从 Git 当前提交创建目录 B，刚才没提交的改动不会自动出现。Session 即使记得改过什么，也不能替代真实文件。

### 具体过程

1. Task A 产生代码，Runtime 确认受管写入已经静止。
2. 捕获版本 C1：基线提交、已跟踪文件变更、需要交接的新增文件、内容校验信息。
3. Reviewer 明确审查 C1，而不是“目录 A 现在看起来是什么”。
4. 审查意见记录“针对 C1”，相关测试也记录 C1。
5. Task B 在新的独立 worktree 中还原 C1，再根据意见修改。
6. B 产生 C2；针对 C1 的通过结论不能自动算 C2 通过。

```mermaid
flowchart LR
    A[目录 A 中未提交修改] --> C1[固定版本 C1]
    C1 --> R[审查 C1]
    C1 --> B[新目录 B 还原 C1]
    R --> Issues[C1 的问题清单]
    Issues --> B
    B --> C2[固定版本 C2]
```

### 真正的问题

独立目录通过明确的 ChangeSet 交接成果，验收绑定该版本。

本轮采用 ChangeSet 作为不可变交接版本。它可以是若干 Artifact 加一个清单，不要求引入大型版本系统，也不要求自动提交 Git。

### 模型与三种数据形态

| 数据 | 动作 |
| --- | --- |
| config.toml | 保留独立 worktree 策略，可声明允许捕获的范围与敏感文件限制 |
| SQLite | A 的输出 C1、Review 目标 C1、B 的输入 C1、B 输出 C2；分别记录 Workspace/Access |
| Artifact | C1/C2 的清单和内容、测试结果、Review 意见、物化验证记录 |

Workspace 是目录；WorkspaceAccess 是它是否仍被执行占用。A 保留目录，不妨碍 B 使用另一个独立目录；A 仍在写入时则不能伪造稳定的 C1。

### 异常与待选择项

- 捕获期间文件又变了：不发布“已经稳定”的 C1，重新只读捕获或等人处理。
- 新文件包含凭据：不直接复制，报告交接缺口。
- 补丁无法应用、基线不存在：B 保持等待，不改用另一份代码。
- 人后来又改了目录 A：这是新变化，不改变 C1，也不悄悄改变 Reviewer 的目标。
- 即使捕获前后 hash 一致，也不能数学上排除所有外部编辑；需要静止流程和漂移检测，不能承诺强隔离。

版本交接规则已经采用。实现阶段还需确定允许捕获的路径和大小上限，但不改变业务规则。

<a id="s3"></a>

## S3. 人工接管当前会话

Writer 正在处理 Task A。人想限制接下来的修改范围，同时发现 Agent 在等待命令审批。

1. 通过 `human.intervention.begin` 暂停该 Worker 的新自动派发。Runtime 继续观察原轮次、工具和审批，保留执行占用。
2. 人查看受管 thread 的历史和当前事件。审批用 `approval.respond`，只回应当前可核对的请求。需要补话时用 `task.steer`，要求当前 turn ID 匹配。
3. 若原轮次已结束，且 Writer 的相关写入已静止，按明确授权走 `task.follow_up`。若人选择取消，进入 S4。结束介入只解除本次 Hold。
4. 若人查看的是已完成任务，可以从历史中选择证据，建立后续 Task。发现外部客户端写入了已受管会话时，记录冲突，冻结受影响的自动输入。

| 数据 | 记录 |
| --- | --- |
| SQLite | HumanIntervention、待审批请求、决定、补话或取消 Action |
| Artifact | 审批依据、补话内容、历史快照及原生 ID |
| config.toml | 使用既有的接入和授权配置 |

<a id="s4"></a>

## S4. 取消与派发、完成的竞争

| 先发生的事 | Runtime 的处理 |
| --- | --- |
| 取消先于发送 | 事务撤销尚未发送的 outbox，并冻结新派发。确认无外部执行后结算。 |
| `turn/start` 已发出，响应还没到 | 保存交付未知，等待原响应或用历史对账。核对原生 turn 前保留占用。 |
| 轮次已知且活跃 | 发 `turn/interrupt`，等待对应终态，核对相关工具及 worktree 是否还可能写入。 |
| 取消和业务验收竞争 | 由 SQLite 中先提交的业务决定裁定。取消先提交时，迟到的结果仍可存为证据。验收先提交时保留验收，剩余执行可通过 `task.interrupt` 单独停止并结算。 |

例如 App Server 已确认轮次中断，但后台工具仍可能写目录。此时展示 cancel_uncertain，保留相关占用。核实写入停止并保存最后证据后，再结算取消。SQLite 保存分步意图和终态，Artifact 保存轮次证据、工具状态和目录观察。[停止证据](04-lifecycles.md)

<a id="s5"></a>

## S5. Rust Runtime 重启时，原轮次继续执行

A、B 两个 Worker 同时运行。A 正在跑测试，B 可能在 Runtime 离线期间完成。

1. Rust Runtime 退出，独立 App Server 仍保持驻留。已获准继续的工作在同一原生 thread/turn 执行。
2. Rust 重启后冻结新派发，从 SQLite 加载已登记的 thread/turn 和待结算动作。连接、握手后读取原生状态及历史。
3. 若 A 仍在运行，接回同一轮次的事件。若 B 已完成，从历史补收结果和证据，各只登记一次。已批准的工具继续执行。断线前的待审批请求重连后先核实有效性；离线期间才提出的审批，按后端返回的等待、拒绝或结束状态处理。已失效的请求由人决定是否重新授权后续动作。
4. 如果 App Server 自身也退出或重启，先查历史。证据缺失的轮次进入恢复 Hold。需要重新生成时，按明确授权建立新的动作。

SQLite 继续保存原 assignment、占用和请求关联，Artifact 补存恢复摘要及必要历史。**测试要求是在工具正在运行时重启 Rust Runtime，并观察同一轮次在离线窗口内继续工作。** 部署时以集成测试确认该条件。[运行验收](06-runtime-architecture.md#acceptance)

如果这次启动从旧 SQLite 备份恢复，先只读对账。假设备份里的 A 仍显示待派发，但 App Server 已运行过 A，恢复时隔离旧 outbox，补记已发生的执行。缺证据时保留 Hold。[旧备份恢复](05-data-and-actions.md#restore-backup)

<a id="s6"></a>

## S6. 创建响应丢失与原生轮次归属不明

| 情况 | 核对方式 | 后续 |
| --- | --- | --- |
| `thread/start` 已发出，thread ID 未收到 | 查创建意图及可靠关联的原生证据。名称、cwd 和时间只用于调查。 | 冻结发送。能证明从未派发轮次且创建阶段无未结算副作用时，可放弃准备并释放占用。迟到响应只补充孤儿候选。[退出条件](04-lifecycles.md#abandon-preparation) |
| thread 已知，`turn/start` 响应未收到 | 查原 thread 的轮次和 item 历史，关联本地派发记录。 | 能证明就是原轮次时接回。证据不足则保留原占用。 |
| 历史出现其他客户端的输入或未经登记的 turn | 保留原派发记录及外部观察，由人核对实际活动和目录影响。 | 冻结该线程和相关 Worker 的自动输入，明确结算后恢复。 |

SQLite 保留创建和派发记录。恢复 Artifact 列出已确认的原生 ID、候选证据和仍缺的依据。人工决定再次发送前须确认原请求未生效，并排除迟到派发。

<a id="s7"></a>

## S7. Agent 说做完了，但结果无效或人不接受

### 背景

Task A 要求“错误密码时返回明确错误，测试通过”。Agent 输出“完成了”，但可能：

- 没有符合格式的结果；
- 结果格式正确，但引用的测试不是当前代码；
- 代码确实运行了，但你认为没有满足原需求。

这些情况都要保留原结果和证据。Codex 的轮次完成后，Task 仍须走结果校验和业务验收。

### 具体过程

1. 捕获 R1，记录其 Turn 和代码版本 C1。
2. 格式/关联检查失败：保存 invalid 与原因，Task 仍未进入可验收结论。
3. 格式有效：Task 进入 awaiting_review。
4. 人或被明确授权的 Leader 拒绝 R1，写明原因。
5. 拒绝不自动变成“允许 Agent 无限重试”；是否继续要有明确授权。
6. 授权修复、策略相同且相关写入已静止后，同一 Task/Attempt 新增 Turn，输出 R2/C2。旧工具仍在写时，先把追问留在待派发队列。
7. 如果改用新 Session，先结算旧 Attempt 再创建新 Attempt。
8. 验收 R2 时记录验收的是 R2/C2，R1 仍可追溯。

```mermaid
flowchart LR
    Output[Agent 输出] --> Capture[捕获 R1]
    Capture --> Valid{格式和关联有效}
    Valid -- 否 --> Invalid[保存无效原因]
    Valid -- 是 --> Review[等待业务验收]
    Review --> Accepted[指定版本验收]
    Review --> Rejected[保存拒绝理由]
    Invalid --> Decision[明确是否继续]
    Rejected --> Decision
    Decision --> Follow[授权后新 Turn]
    Follow --> R2[新结果 R2]
```

### 与 S1 的区别

S1 解决“这句话属于原 Task 还是新 Task”。S7 解决“原 Task 的不合格结果如何保存、拒绝、修复和验收”，重点是版本与状态转换。

### 模型与三种数据形态

| 数据 | 动作 |
| --- | --- |
| config.toml | 不变；验收权限来自既有 decision rights |
| SQLite | Result validation、拒绝理由、授权决定；reported → running；新 Turn，最终版本化 acceptance |
| Artifact | R1、R2、原输出、错误报告、测试和 C1/C2 都不覆盖 |

若修复要求等待人，assignment/Attempt 保留。上一 Turn 已结算则释放 Turn 占用，不代表 Worker 可转去另一个 Task。

### 异常与待选择项

输出截断、Turn 关联不明、测试版本不明时先补证据，不把未知直接说成业务失败。新版本不能自动继承旧 Review 的通过结论。

默认每次新的修复生成都要求明确授权。若将来希望“特定校验失败可自动修复最多 N 次”，需要配置清晰次数、成本和权限，不能从 task.reject 隐式推导无限执行。

<a id="s8"></a>

## S8. 活跃执行、待结算占用与磁盘容量

活动轮次和保留资源分开看。已结算的空闲会话可以卸载。历史、worktree 和 Artifact 继续占用磁盘，待结算的执行继续占用调度和写入配额。

| 指标 | 排查与处理 |
| --- | --- |
| 活跃轮次 | 展示 Worker、Task 和原生 turn。达到并发上限时暂停新分配。 |
| 待结算执行 | 展示交付或停止的证据缺口、目录占用和阻塞原因。 |
| 保留数据 | 展示历史、worktree 和 Artifact 的磁盘用量与回收候选。回收需检查归属、占用及授权。 |

例如在途测试写出大量日志，停止派发新任务后，App Server 历史、worktree 和 Artifact 仍可能增长。部署通过独立卷或配额保护结算空间。达到告警阈值时暂停新派发和非关键抓取，仍能保存取消动作、轮次终态和关键证据。config.toml 定义配额，SQLite 保存阻塞及回收动作。[容量与保留](06-runtime-architecture.md)
