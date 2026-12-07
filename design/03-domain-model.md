# 领域模型

## 1. 对象的职责与必要性

对象按需要持续保存的事实划分。关联记录可以与领域对象放在同一 Rust 模块。

| 对象 | 回答的问题 | 保存的事实 |
| --- | --- | --- |
| Project | 长期要实现什么，由谁决定？ | 目标、原则、授权、Worker 和 Task 归属 |
| Worker | 哪个长期角色负责执行？ | 角色、能力、任务分配 |
| Task | 这次要做什么，执行到哪一步？ | 目标、约束、输入、必要产物和可查询的运行状态 |
| Attempt | 这次采用哪套执行方案？ | Worker、Session、目录、权限和输入版本 |
| Turn | 这一轮发了什么，取得了什么结果？ | 输入、派发、原生轮次引用和结算证据 |
| Session（AgentSession） | 从哪份对话历史继续？ | 本地归属与 Codex `thread.id` 引用 |
| AgentApproval | 哪次执行正在等待人的决定？ | 服务端请求、有效性和审批决定 |
| InputRequest | Agent 在哪一轮问了什么，这条请求还可回答吗？ | 问题和选项、原生关联、有效性、答案引用及投递证据 |
| Workspace / WorkspaceAccess | 使用哪个目录，现由谁占用？ | 目录归属、版本基线和读写占用 |
| Artifact / ChangeSet | 这份产物来自哪里，对应哪版内容？ | 不可变内容引用与来源，ChangeSet 描述可交接的代码版本 |
| Action / Observation | 请求做什么，实际观察到了什么？ | 动作意图与外部事实 |

Thread 是 Codex App Server 的对话对象。Session 和 Turn 由 Runtime 先建立，原生引用在证据充分后登记。尝试恢复同一份会话时，适配器使用已登记的 `thread.id`。[术语与协议映射](08-codex-app-server-contract.md#native-identity)

```mermaid
erDiagram
    PROJECT ||--o{ WORKER : configures
    PROJECT ||--o{ TASK : owns
    WORKER ||--o{ AGENT_SESSION : owns
    WORKER ||--o{ WORKER_ASSIGNMENT : receives
    TASK ||--o{ WORKER_ASSIGNMENT : assigned_through
    TASK ||--o{ ATTEMPT : executes_as
    ATTEMPT ||--o{ TURN : contains
    ATTEMPT }o--|| AGENT_SESSION : selects
    TASK ||--o{ AGENT_SESSION : retains
    TURN ||--o{ AGENT_APPROVAL : awaits
    REPOSITORY ||--o{ WORKSPACE : contains
    TASK ||--o{ WORKSPACE_ACCESS : acquires
    WORKSPACE ||--o{ WORKSPACE_ACCESS : grants
    TASK |o--o{ ARTIFACT : registers
    TURN |o--o{ ARTIFACT : produces
```

Project 是归属与授权边界，不是所有对象共用一把锁的巨大聚合。Project、Worker、Task 等各有 revision；跨对象的 assignment、reservation 和状态更新使用 SQLite 短事务，不跨网络调用持锁。不同 Project 不共享 Session/Worker；相同物理目录的访问冲突仍在 Runtime 全局检查。

## 2. Project

保存长期目标、原则、decision rights、人类决策、配置引用及生命周期。

```text
project_id, goal, principles, decision_rights
config_ref, config_digest, effective_context_version
lifecycle, revision
```

completed 只表示业务决定，不停止 Agent、不清理资源。若还有未结算 Task，完成动作先列出它们，要求明确保留/处理决定，不能暗中完成这些 Task。Project 完成后不派发新执行，继续只读观察；要继续执行先显式 reopen。

## 3. Worker

Worker 是由配置声明、永久属于一个 Project 的长期逻辑执行身份。负责角色/能力、串行 assignment、Session 归属及上下文引用。Supervisor 推进执行，Codex 调用由 Adapter 负责。

```text
worker_id, project_id, role, capabilities, desired_enabled
lifecycle: enabled | retired
health: healthy | unhealthy | unknown
automation: enabled | suspended
current_assignment_id, context_summary_ref, revision
```

这些维度独立。idle 是“无未释放 assignment 且允许调度”的视图；从 unhealthy 恢复不能直接把 Worker 设成 idle 并丢弃原 Task。

Worker 不决定 Project 方向、全局调度、评测结论或资源回收。串行保证覆盖 Runtime 的受管动作。发现外部输入时按[人工介入场景](07-scenario-walkthroughs.md#s3)处理。

## 4. Task

Task 是一次有边界的工作，提交时固定可搜索的目标与范围、执行约束、输入版本和必要产物。必要产物可声明类型、来源和格式，用于技术校验。

```text
task_id, project_id, profile_snapshot_id
goal, scope, definition_artifact_id
lifecycle, reason_code, revision
submitted_at, updated_at, finished_at
```

生命周期为 queued / assigned / running / completed / failed / canceled。等待人、恢复不明和待结算通过控制记录展示为 attention。任务有可核实的终态且本次执行占用可释放时，Runtime 自动结算。[生命周期](04-lifecycles.md)

关系可包括 depends_on、reviews、follows_up、supersedes、created_by_decision。输入可以引用多份不可变 Artifact（如提示词、上游产物和 ChangeSet）。轮次结束后的追加工作提交新 Task，显式引用原 Task 和所需产物。

## 5. Attempt

Attempt 固定一次执行方案，包含 Worker、Session、工作目录、权限和输入版本。确认准备阶段可安全退出时，Task 可以重新准备。一个 Task 同时最多一个未结算 Attempt。首版每个 Attempt 使用自己的 Session，由适配器创建新的顶层 thread。

```text
attempt_id, task_id, worker_id, session_id, sequence
profile_snapshot_id, environment_ref, input_artifact_refs
lifecycle: preparing | running | completed | interrupted | failed | superseded
created_at, started_at, finished_at, released_at
```

首版只为一个 Task 执行一个工作轮次。准备阶段安全放弃并重新排队时，可建立新的 Attempt。轮次一旦交付或仍可能交付，恢复须核对原 Attempt 和 Turn。需要再执行一轮时，提交关联新 Task。

只读捕获重试、重连对账和已确认未交付后的同一逻辑 Turn 重新投递沿用原 Attempt。重新投递保留各次发送 Action 和 dispatch。

## 6. Turn 与发送动作

Turn 保存一次逻辑轮次及首条不可变 prompt。补话各有自己的输入与 Action，归入仍在运行的原 Turn。

```text
turn_id, attempt_id, session_id, sequence, prompt_artifact_id, prompt_hash
codex_turn_id（绑定前可空）
delivery: prepared | sending | acknowledged | unknown | confirmed_delivered | confirmed_absent
execution: not_started | unresolved | responded | interrupted | failed
interrupt: none | requested | confirmed | unknown
native_outcome, outcome_evidence_ref, started_at, ended_at, released_at
```

- `session_id` 由 Attempt 决定。`turn/start` 响应、通知和持久历史可用于绑定，证据必须指向同一 thread 和这次派发。同一原生轮次重复到达时，给原 Turn 补证据。
- 原生 ID 确认后保持原绑定。如果证据指向已绑定的另一个 Turn，或试图给同一 Turn 绑定新的原生 ID，记录冲突并冻结相关派发，保留原绑定和相关占用。
- 每个逻辑 Turn 最多一个未结算派发。只有明确未交付且排除迟到风险时，才可授权新的发送 Action。超时、线程空闲、历史暂缺等情况保持未知。
- 连接内请求 ID 负责响应关联。原生 thread/turn ID 负责执行关联。原生终态与 Task 的结算结论分别记录。
- `task.steer` 仅在 Runtime 仍持有当前活跃轮次占用且原生 ID 匹配时发送。App Server 校验 `expectedTurnId`。

## 7. Session 与会话占用

```text
session_id, project_id, worker_id, task_id, codex_namespace, codex_thread_id
availability: pending_ref | available | unknown | unavailable
retention: retained | archived
summary_artifact_id, last_verified_at
```

Session（存储中的 AgentSession）保存原 Worker、Task 和对话历史引用。先持久化创建意图，再用可靠的响应或关联证据登记 `thread.id` 为 `codex_thread_id`。创建结果不明时保留 pending_ref 或 unknown 及原占用。满足[准备阶段放弃条件](04-lifecycles.md#abandon-preparation)时，可关闭本地 Attempt，原创建结果仍记为未知。同一 Codex 历史命名空间内，一个原生 thread 对应一个本地 Session。

未释放的 Attempt 通过 `session_id` 持有会话占用。同一 Session 最多一个未释放的 Attempt。暂时断线或线程未加载时，恢复用原归属和占用继续对账。Attempt 结算后释放占用，保留线程历史。

## 8. Assignment 与执行占用

WorkerAssignment 保存 `worker_id`、`task_id`、`assigned_at`、`released_at`。Attempt、Turn 和 WorkspaceAccess 同样有显式占用。

```text
acquire → 执行 / 等待决策 / 交付或停止未知 → 证据确认并结算 → release
```

约束基于 `released_at IS NULL`。原生轮次已结束而写入静止或必要证据仍未知时，Task 保留当前阶段，显示 `settlement_pending` 并保留相关占用。历史查询可以继续。结算后的目录与历史由独立资源策略管理。

## 9. 原生执行与审批观察

原生 thread 加载状态、turn 终态、item 和工具活动是 Observation。按已验证的命名空间与原生 ID 关联。连接代号只区分本地连接，PID、socket 路径和相似名称均不能单独确定任务归属。

AgentApproval 关联本地 Task/Turn、原生 thread/turn、待响应请求的作用域和标识、请求内容引用与人工决定。Runtime 只回应当前连接上重新核实为有效的请求。审批绑定具体工具动作和目标，回复前复核其权限范围。已拒绝、已结束或无法关联的请求保留实际结果。异常断线时以持久记录和重新收到的请求或结果对账。运行中未登记或来自外部的输入触发 Hold，保留双方证据。

InputRequest 保存本地 `input_request_id`、Task/Turn 归属、原生 thread/turn/item、连接作用域内的请求 ID、问题和选项、阻塞属性及时间。请求有效性为 `pending`、`unknown` 或 `closed`，答案引用及投递进度由回复 Action 单独记录。已确认阻塞且仍待答的请求使 Task 保持 `running`，并展示 `waiting_user_input`。非阻塞请求可查询，轮次可继续执行。工具授权仍由 AgentApproval 管理。[协议识别与回复](08-codex-app-server-contract.md#user-input)

## 10. Workspace 与 WorkspaceAccess

Workspace 是实际目录资源：

```text
workspace_id, project_id, repository_id
canonical_path, physical_path_key, worktree_id
kind: shared_checkout | isolated_worktree
base_commit, materialized_changeset_id
state: preparing | available | retained | missing | remove_unknown | removed
dirty_observation_ref
```

WorkspaceAccess 是访问占用：

```text
access_id, task_id, attempt_id, workspace_id, physical_path_key
mode: read | write
consistency: snapshot | live_observation
acquired_at, released_at, release_evidence_ref
```

同一规范化物理路径最多一个未释放 write access；严格 snapshot/read 与 write 不并存，多个 read 可并存。明确标为 live_observation 的诊断读取可观察变化，但不能作为稳定版本的捕获证据。

路径冲突在 Runtime 全局检查；外部编辑器/人工不受数据库锁约束。shared_read、isolated_worktree、exclusive_checkout、review_target 是策略，不同时充当权限枚举。默认不同 Writer Task 各有独立 worktree，exclusive_checkout 需要明确例外授权。

WorkspaceAccess 负责 Runtime 内的调度互斥，工具的实际读写边界由[生效的 Codex 权限](01-context-and-decisions.md#workspace-permissions)执行。目录可以在占用释放后继续保留。确认当前受管执行已静止才释放访问占用，否则禁止冲突执行或删除目录。只读任务观察到 diff 只能证明发生变化，不能直接归因给该任务。

## 11. Artifact、ChangeSet 与 Summary

Artifact 保存不可变内容引用、hash、大小、类型和来源。可关联生产它的 Task、Attempt、Turn 或 Action。任务合同可要求特定产物，Runtime 核对归属、完整性和声明的格式。上层评测报告可显式提交为 Artifact，并被后续 Task 引用。

ChangeSet 是可选的 Artifact 类型，用于把未提交修改交给下一个独立 worktree。它的 manifest 包含：

```text
artifact_id, repository_id, base_commit, parent_changeset_id
tracked_patch_ref, untracked_manifest_ref, content_digest
source_task_id, source_turn_id, capture_evidence_ref
```

捕获关联静止点，覆盖删除、重命名、二进制、文件模式和未跟踪文件，排除 `.git`、凭据和无关大文件。检测到漂移时重新只读捕获或报告不稳定。基线不可取得、补丁冲突、关键文件未收录时暂停物化。审查和测试的上层结论应绑定具体 digest。

Summary 保存覆盖的日志范围、对象版本、Artifact hash 和生成器信息。可从事实重建。

## 12. 人工决策、介入与阻塞

HumanDecision 保存问题、选项、选择、理由和证据。HumanIntervention 保存对象、开始/结束、来源、暂停范围和恢复选择。

ExecutionHold 是轻量控制记录：owner_type/id、reason、source_observation_id、opened_at、resolved_at、decision_id。原因包括 waiting_decision、waiting_user_input、delivery_unknown、stop_unknown、identity_unknown、settlement_pending、human_intervention。每个原因有唯一归属；Task/Worker attention 是派生视图，不能“点恢复”绕过源问题。

暂停自动化不等于停止已经运行的 Agent；结束人工介入不自动解除其他 Hold。

## 13. 领域不变量

1. Worker 永久归属一个 Project。Session 永久归属其创建时的 Worker 和 Task。
2. 每个 Worker 和 Task 最多一个未释放 assignment，每个 Task 最多一个未释放 Attempt，每个 Attempt 最多一个未释放 Turn。
3. 每个原生 thread 在同一历史命名空间内唯一映射到一个 Session。每个 Session 最多一个未释放的 Attempt。
4. 同一 Session 内，一个原生 `turn.id` 只绑定一个本地 Turn。已确认的绑定在结算和归档后继续有效。
5. 同一 Turn 最多一个未澄清的发送。派发或停止未知期间保留相关占用。
6. 同一物理路径最多一个受管写占用，捕获证据绑定确定的代码版本。
7. Task 终态与本次仍持有的领域占用释放在同一事务提交。轮次终态、写入静止和资源保留分别记录。原生轮次额度按停止证据独立归还。Worker unhealthy 时保留任务分配。[容量口径](06-runtime-architecture.md#capacity)
8. 所有业务转换经过 Transition Service。外部副作用先记录意图。
