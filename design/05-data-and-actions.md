# 数据存储与持久动作

## 1. 事实源与派生数据

第一版使用“SQLite 权威当前状态 + append-only 审计记录”，不是完整 Event Sourcing。不承诺仅凭日志就能重建数据库；需要可恢复的数据库备份与对应 Artifact 集合。

```mermaid
flowchart LR
    Config[config.toml 期望配置] --> App[Application Transition Service]
    Commands[人类命令与外部观察] --> App
    App --> DB[(SQLite 状态与审计)]
    DB --> Outbox[持久化待执行步骤]
    Outbox --> Exec[Executor]
    Exec --> Ext[Codex App Server / Git]
    Ext --> Obs[Observation]
    Obs --> App
    Exec --> Files[(不可变 Artifact)]
    Files --> App
    DB --> Views[派生视图与摘要]
```

| 形态 | 权威范围 | Runtime 的动作 |
| --- | --- | --- |
| config.toml | 期望配置、默认策略、安全上限 | 读取、验证、保存 digest，不自动编辑 |
| SQLite | Task 状态、可搜索字段、执行时序、占用、动作、关键观察与 Artifact 引用 | 短事务更新状态并追加审计事实 |
| Artifact Store | 版本化 prompt、输出文件、完整证据和可交接的代码快照 | 在受管目录中不可变写入，校验后登记引用 |
| 工作区临时文件 | 草稿、缓存、构建中间物和可重建的临时日志 | 随工作区管理。任务需要保留的内容先登记为 Artifact |

SQLite 的当前状态行和 outbox 调度字段可以更新；已记录的 Action intent、Observation、Domain Event 不覆盖，纠错追加新事实。JSON/JSONL 用于导出与审计，不成为第二个可写主状态。

## 2. config.toml 与有效配置

以下是目标 Runtime 的配置示例。

```toml
[runtime]
max_active_executions = 8
max_retained_bytes = 10737418240
min_settlement_free_bytes = 268435456
max_thread_starts_per_minute = 4
reconcile_interval_seconds = 30
[app_server]
socket_path = "/path/to/private/app-server.sock"
history_namespace = "agent-cluster-local"

[[projects]]
id = "auth-redesign"
goal = "重构认证系统并保持客户端兼容"

[[projects.repositories]]
id = "main"
path = "/path/to/repo"

[[projects.workers]]
id = "explorer"
role = "read-only-explorer"
agent = "codex"
allowed_tasks = ["explore", "review"]
workspace_policy = "shared_read"

[[projects.workers]]
id = "implementer"
role = "software-implementer"
agent = "codex"
allowed_tasks = ["implement", "fix"]
workspace_policy = "isolated_worktree"
```

Worker 一次一个 Task 是不变量，不提供可调到大于 1 的选项。Worker 可按需装载任务会话，App Server 由独立服务管理。

### Codex 模型配置

现行 CLI 配置使用 `[app_server.codex_defaults]` 和 `[projects.<project>.workers.<worker>.codex]`。逐字段解析 `model`、`reasoning_effort` 和 `service_tier`，优先级依次为 Worker、Runtime 为 App Server 声明的默认值及 Codex 自身默认值。作为受管 Worker 的 Leader 也有自己的配置。

`[projects.<project>.workers.<worker>.codex.subagents.<role>]` 声明父 Worker 的命名角色。适配器把模型设置和角色描述传给 Codex，角色 TOML 以内容摘要版本化保留于私有状态目录。配置读取和派发验证失败时保留原任务记录。首次发送轮次前，把任务实际采用的设置和角色版本写入恢复记录。 [协议边界](08-codex-app-server-contract.md)

### 驻留 Runtime 的生效配置

目标架构沿用 `max_active_executions` 配置键，数值限制已预留、活跃或结果未知的原生轮次额度。拆分后，已确认轮次结束和写入静止、仅等待产物登记的任务归还原生额度，继续持有领域占用。配置文件沿用原键和取值，上线时明确计数口径的变化。[容量口径](06-runtime-architecture.md#capacity)

`runtime check` 的 `effective_config` 展示配置文件在下一次启动所采用的配置和字段来源。后端不可用时仍返回本地视图。项目上下文 `context_file` 与 Worker 的 `instructions_file` 由 Runtime 启动时读取，相对路径以配置文件所在目录为基准。

Worker 的 `allowed_task_modes` 和 `allow_interactive` 与现有仓库、Writer 和写路径授权共同约束受理与首次派发。收紧配置后，超出授权的队列项保留并显示等待原因。带版本的上下文文本作为任务输入，操作权限由后端沙箱和 Runtime 授权维护。

Worker 的 `timeout_seconds` 覆盖 Runtime 执行等待。Runtime 的 `recovery_timeout_seconds` 限制单次自动对账，默认使用 Runtime 执行等待。`app_server.connect_timeout_seconds` 可覆盖各握手入口的默认时限。派发事务保存有效授权、超时、上下文正文及摘要。后续配置只用于首次派发，已在途任务用保存的时限接回原轮次。 [执行查询](09-runtime-queries.md)

### 有效配置的优先规则

1. Project 首次创建时，goal/原则等用配置初始化，记录来源 digest。
2. 人工通过 Runtime 修改的 goal/决策成为带版本的 runtime override；重载不能覆盖它。
3. 配置相同字段发生变化时生成 config_drift，展示 configured/effective 值；人明确选择采用配置、保留 override 或清除 override。
4. 安全限制、能力允许集采用更严格的有效约束，不能用普通 override 绕过硬限制；冲突时阻止新派发，要求人处理。
5. 已开始的 Attempt 保存 Profile/配置/输入快照。修改角色不悄悄改变当前 prompt；收紧限制时冻结新的不合规动作，但不擅自中断现有进程。
6. 删除 Worker 配置只变更 desired_enabled，不删除实体、Session、assignment 或资源。
7. reload 验证失败继续使用最后有效配置，记录失败而不部分应用。

`app_server.socket_path` 指向独立驻留的受管服务。`app_server.history_namespace` 由部署者为同一份 Codex 持久历史分配，进程重启或 socket 路径变化时沿用。切换到另一份历史时使用新标识；原任务有未结算执行时先处理其归属和占用。配额值为配置示例。

## 3. SQLite 表组与事务

### 3.1 表组

```text
projects, project_context_versions, workers, worker_assignments
tasks, task_dependencies, task_input_artifacts, attempts, turns, turn_dispatches
agent_sessions, agent_approvals, input_requests
repositories, workspaces, workspace_accesses
artifacts, summary_versions
human_decisions, human_interventions, execution_holds, cancel_requests
actions, action_steps, action_observations, domain_events, outbox
config_revisions, runtime_instances, reconcile_runs
```

关系记录不必都独立聚合。外键和事务验证 Project/Worker 归属；同一物理路径的冲突键不包含 Project ID。

| 记录 | 供运行查询使用的字段 |
| --- | --- |
| `tasks` | Project、Task ID、目标、范围、状态、结算原因、`submitted_at`、`updated_at`、`finished_at`、合同及 Profile 快照引用 |
| `task_input_artifacts` | 有序的不可变输入引用及用途 |
| `worker_assignments` / `attempts` | Worker、分配与尝试时间、执行环境、状态、释放时间和证据引用 |
| `turns` / `agent_sessions` | Session 与原生 ID、轮次开始与结束时间、结果和证据引用 |
| `execution_holds` / `agent_approvals` / `input_requests` | 阻塞、审批及输入请求，保留归属、有效性、问题和回复 Action 引用 |
| `artifacts` | Task 与来源执行定位、类型、版本、相对路径、内容 hash、大小和登记时间 |

以 Project 和提交时间/Task ID 支持按游标读取。状态、Worker 筛选可按查询计划增加索引。关键字匹配使用本地 SQLite 中的 ID、目标和范围。耗时从起止时间派生，查询口径见[运行查询](09-runtime-queries.md)。

### 3.2 占用与原生身份约束

下列是以目标字段为前提的 SQLite 索引示意，不是完整 migration：

```sql
CREATE UNIQUE INDEX one_assignment_per_worker
ON worker_assignments(worker_id) WHERE released_at IS NULL;

CREATE UNIQUE INDEX one_assignment_per_task
ON worker_assignments(task_id) WHERE released_at IS NULL;

CREATE UNIQUE INDEX one_attempt_per_task
ON attempts(task_id) WHERE released_at IS NULL;

CREATE UNIQUE INDEX one_turn_per_attempt
ON turns(attempt_id) WHERE released_at IS NULL;

CREATE UNIQUE INDEX attempt_session_pair
ON attempts(attempt_id, session_id);

CREATE UNIQUE INDEX one_local_turn_per_codex_turn
ON turns(session_id, codex_turn_id) WHERE codex_turn_id IS NOT NULL;

CREATE UNIQUE INDEX one_dispatch_per_turn
ON turn_dispatches(turn_id) WHERE resolved_at IS NULL;

CREATE UNIQUE INDEX one_active_attempt_per_session
ON attempts(session_id) WHERE released_at IS NULL;

CREATE UNIQUE INDEX one_local_record_per_codex_thread
ON agent_sessions(codex_namespace, codex_thread_id)
WHERE codex_thread_id IS NOT NULL;

CREATE UNIQUE INDEX one_writer_per_physical_path
ON workspace_accesses(physical_path_key)
WHERE released_at IS NULL AND mode = 'write';
```

不按 running/unknown 等枚举圈定活跃范围，因此 delivery unknown、取消未确认、等待人、待结算不会漏出排他约束。

`codex_namespace` 是受管历史的作用域。pending_ref 时 `codex_thread_id` 可空。会话占用由未释放的 Attempt 持有，事务校验原 Worker 和 Task 归属。

`turns.attempt_id` 和 `turns.session_id` 均为非空，使用 `FOREIGN KEY (attempt_id, session_id) REFERENCES attempts(attempt_id, session_id)` 核对归属。数据库连接开启 SQLite 外键检查。`codex_turn_id` 绑定前可空。原生身份索引覆盖已释放的轮次及已归档的会话。

首版创建 Turn 时，Transition Service 在同一事务中检查该 Attempt 尚无逻辑 Turn。安全重投沿用已有的 Turn 和 prompt。

绑定在状态转换事务中处理。原配对再次到达时合并证据。原生 ID 已属其他 Turn，或本地 Turn 已绑定不同原生 ID 时，记录冲突和 Hold，保留原配对及占用。

严格读写互斥仍需事务检查：在 BEGIN IMMEDIATE 短事务中查询该 path 的所有未释放访问，校验 reader/writer 兼容性后插入；上面的 writer 索引不能独自保证读写互斥。路径标准化、大小写/符号链接和 repository 身份必须先统一。外部进程不受该数据库约束。

归属不明期间保留旧记录和占用。重连后按稳定原生 ID、持久历史和本地派发记录核对。

### 3.3 单一业务转换入口

命令、配置协调、调度建议、外部观察都提交给 Application Transition Service。它统一：

1. 验证授权、对象 revision、Hold 和占用。
2. 在短事务中更新相关对象和 reservation。
3. append 决策、Observation、Domain Event。
4. 按需插入 outbox step。
5. commit 后返回；不在事务内等待 Codex App Server 或 Git。

Supervisor 的串行 mailbox 只是协调机制，数据库约束才覆盖所有入口。不要让 Event Ingestor、Scheduler 各维护一套可直接写状态的路径。

## 4. 不可变 Artifact

### 4.1 路径与版本

```text
state/
├── runtime.db
└── artifacts/<project-id>/
    ├── project/context/<version-id>.json
    ├── workers/<worker-id>/summaries/<summary-id>.json
    ├── sessions/<session-id>/observations/<capture-id>.json
    ├── tasks/<task-id>/contracts/<version-id>.json
    ├── tasks/<task-id>/attempts/<attempt-id>/turns/<turn-id>/
    │   ├── prompt.md
    │   ├── responses/<capture-id>.md
    │   └── outputs/<artifact-id>
    ├── changesets/<changeset-id>/manifest.json
    ├── reviews/<review-id>.json
    ├── codex-history/<capture-id>.json
    └── recovery/<capture-id>.json
```

同一 Turn 可多次读取输出，新捕获使用不同 capture ID。同一捕获动作在恢复时沿用持久记录的 ID，以去重登记。快照记录原生 thread、turn、适用的 item ID、来源、时间范围和缺失情况。Codex 服务侧历史与 Runtime 备份的 SQLite 和 Artifact 分别维护，依赖的关键证据按来源存入 Artifact。可按 hash 去重，但逻辑版本与引用不能丢失。

<a id="settlement-evidence"></a>

### 4.2 写入与崩溃窗口

Artifact Store 的生命周期独立于 worktree。需要跨 Task 使用或在工作区清理后查询的文件，须先捕获到受管存储并完成登记。

轮次观察或历史对账先保存结算输入，包括 Task、Attempt 与原生 thread/turn 的绑定、终态和原因、停止写入的证据、合同与工作区基线以及所需输出引用。可信的原生事件与历史通过同一状态入口应用。捕获阶段使用可校验的持久引用，后端暂不可用时仍可从已有证据恢复。SQLite 记录状态和引用，需留存的正文按 Artifact 规则写入。

1. 写临时文件并计算内容 hash，校验预期大小。
2. fsync 文件，原子 rename 到新版本路径，再 fsync 目录。
3. 在 SQLite 事务中登记 artifact 和依赖它的状态。
4. 必要记录齐备时，Transition Service 复核执行归属和先提交的取消决定，在同一事务提交 Task 终态、必要产物引用和剩余领域占用释放。临时写入故障保持待结算，补存沿用原任务及捕获动作。

rename 成功但事务没提交会留下孤立文件。启动扫描将文件列为待核对项。来源、hash 和关联 Action 可验证时可补登记，其余交由人清理。

数据库引用文件缺失或 hash 错误时保存 artifact_unavailable Hold，阻止依赖动作。历史结算保留原记录。恢复必须验证备份清单中的所有被引用文件。备份使用一致 SQLite snapshot 加该快照引用的不可变文件集合，不直接复制仍在写入的裸数据库文件。

<a id="restore-backup"></a>

### 4.3 从旧备份恢复

通过显式恢复入口还原备份，先进入只读对账模式。同一数据库的进程重启沿用最新持久状态；旧快照里的待发送动作和审批可能早于 Codex 及 Git 现场。

隔离快照中所有未结算的外部动作，包括看似尚未发送的项。用原生历史、已有证据和受管资源核对。确认既有执行则补记结果；确认无副作用且无迟到风险后，才可明确授权新动作。检查快照之后出现的线程和工具活动，无法确定归属时冻结相关 Worker 和目录。旧动作和审批保持隔离，受影响的资源经核对后再开放派发。

## 5. Action、Observation、Domain Event

```text
Action：人或 Runtime 要做什么，例如 task.cancel。
Observation：收到 RPC 响应、原生轮次事件、工具结果或历史查询。
Domain Event：依据规则得出的业务变化，例如 cancellation_settled。
```

中断 RPC 的受理只记录为 Observation。业务结算附原生轮次终态、写入静止证据与决策来源。

Action envelope 包含 action_id、project_id、actor、target、payload_ref、idempotency_key、expected_revision、created_at。客户端 key 负责 Runtime 的重复受理检查。应用层按原生 ID 对账 App Server 的执行；请求内容不一致但 key 相同时返回冲突。

### 5.1 动作与步骤

```mermaid
stateDiagram-v2
    [*] --> Accepted
    Accepted --> Planned
    Planned --> Executing
    Executing --> Succeeded
    Executing --> Failed
    Executing --> OutcomeUnknown
    OutcomeUnknown --> Reconciling
    Reconciling --> Succeeded: evidence confirms effect
    Reconciling --> Failed: evidence confirms no effect
    Reconciling --> HumanRequired: unresolved
    HumanRequired --> Succeeded: human finding with evidence
    HumanRequired --> Failed: verified no effect
```

人决定重试时创建关联的新 Action/step，保留旧 unknown。停止追查可追加 abandoned decision。只有满足[准备阶段放弃条件](04-lifecycles.md#abandon-preparation)，或取得对应执行已静止的证据并完成结算，才释放相应占用。

一个业务动作可以有多个持久步骤，例如取消包含冻结 dispatch、中断请求、证据捕获、结算。每一步分别保存 intent/observation，不能只在第一步记一条日志后连续做多个不可恢复副作用。

### 5.2 outbox 与崩溃

本节是待执行步骤需要持久投递时的目标设计。现阶段单机 Runtime 使用已持久化的任务、派发和控制记录推进，进程内通知可由扫描补足。各 RPC 已开始但结果未知时按具体动作核对证据和重发条件。[RPC 核对与重发](08-codex-app-server-contract.md#rpc-recovery) · [命令、观察与唤醒](06-runtime-architecture.md#module-communication)

- 可安全发送的待执行 step 与领域状态同事务提交。
- Executor 在发送前持久标记 dispatch_started；claim 超时或 daemon 重启不使已开始 step 自动回到可重发。
- dispatch_started 后崩溃，即使实际还没发出，也按可能已发出处理，只读对账。
- 收到响应后在事务中保存 Observation、派生状态、占用结算和 outbox 结果。
- 网络调用期间不持 SQLite 写事务。
- 取消与派发在 Worker 协调入口排序；取消先提交则尚未开始的发送被撤销，已经开始的发送必须视为可能迟到。
- thread/start、turn/start、turn/steer、turn/interrupt、审批回复和 worktree 修改发生未知时先对账。重连后只响应仍能核实的审批。

## 6. Context 与 Summary

Project/Worker 上下文来自配置快照、人工决策、Task 输入与执行结算、Session 引用、资源观察和 Artifact hash。新 Session 的上下文顺序：

1. Project 当前有效目标与原则。
2. Worker 角色与能力快照。
3. 当前 Task 合同与输入 Artifact。
4. 相关已确认事实及尚未解决的不确定性。
5. 有来源、有覆盖范围的 Worker 摘要。
6. 人显式选择的历史 Session 摘要。

Summary 保存 covered event sequence、源对象 revision、Task/Session IDs、artifact hashes、生成器版本和生成时间。摘要不得把 unknown 改写成成功。

恢复摘要首先使用本地结构化事实和可读取证据；不得给正在恢复的 Agent 自动追加“请总结”prompt。若需要模型总结，必须是单独授权的摘要生成动作，不混入原 Task 或假装无副作用查询。

## 7. 典型动作的持久记录

| 动作 | SQLite | Artifact | 外部动作 |
| --- | --- | --- | --- |
| 加载配置 | digest、期望与有效状态、override | 版本化配置快照 | 无 |
| 提交 Task | Task、依赖、输入版本、提交时间和幂等回执 | 合同与 Profile 快照 | 无 |
| 分配 Worker 和准备目录 | assignment、Attempt、目录占用 | 基线与输入版本 | 需要时物化 Git worktree |
| 创建 thread | 创建意图、原生引用或未知 | 关联证据和配置快照 | `thread/start` |
| 派发或补话 | Turn、dispatch 或独立补话 Action | prompt、补话、响应 | `turn/start` 或 `turn/steer` |
| 轮次与结算 | 原生归属、终态、静止证据和输出引用；原生额度归还；Task 终态和剩余领域占用释放 | 合同需要的输出、证据和已登记的产物 | 证据不足时查历史；证据齐备后读取目录并捕获 |
| 等待审批与决定 | 待处理请求、Hold、人的决定 | 审批内容与依据 | 向仍有效的请求回复 |
| 等待输入与回复 | 请求归属、问题、选项、有效性、回复 Action 及投递证据 | 不可变答案内容 | 回应当前连接上仍有效的原请求 |
| 取消 | cancel request、冻结派发、分步证据和结算 | 最近输出与目录状态 | 需要时发 `turn/interrupt` |
| 重连 | 原生 ID 对账、未结算记录和恢复决定 | 历史快照与恢复摘要 | 查历史，接回已核对的活跃线程 |
| Session 归档与目录回收 | 本地归档，或授权、占用检查和删除动作 | 保留历史与最终目录状态 | 仅执行明确授权的回收 |

配置 TOML 记录期望值。以上执行动作不回写配置。

## 8. 保留与回收

Task/Project 完成不删数据；资源回收、Session 归档、Artifact 清理各为独立显式动作。审计记录默认保留；备份和归档不能破坏引用。敏感原生对话、transcript 和代码快照按私有运行数据处理，不提交仓库、不输出凭据。

Task 终态和本次剩余领域占用释放在同一结算事务中提交。资源回收独立授权并审计。
