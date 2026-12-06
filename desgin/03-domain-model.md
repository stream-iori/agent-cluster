# 领域模型

## 1. 对象的职责与必要性

对象按需要持续保存的事实划分。关联记录可以与领域对象放在同一 Rust 模块。

| 对象 | 回答的问题 | 不承担什么 |
| --- | --- | --- |
| Project | 长期要实现什么，由谁决定？ | 不表示 daemon 或所有进程的状态 |
| Worker | 哪个长期角色负责执行？ | 由配置持续定义 |
| Task | 这次要完成什么，如何验收？ | 不隐含资源清理 |
| Attempt | 这次采用哪套执行策略？ | 不等于一次网络请求 |
| Turn | 这份 prompt 是否交付，得到了什么？ | 不等于业务验收 |
| AgentSession | 哪份原生对话历史？ | 不表示当前进程位置 |
| AgentApproval | 哪次执行正在等待哪个服务端请求的决定？ | 需要核对请求是否仍有效 |
| Workspace | 哪个目录、什么基线被保留？ | 不表示谁仍占用写权限 |
| WorkspaceAccess | 哪次执行仍占用这个目录？ | 不决定目录是否删除 |
| ChangeSet | 实现、测试和 Review 对应哪一版变更？ | 不等于目录当前内容 |
| Action / Observation | 请求做什么 / 实际观察到什么？ | 不互相冒充 |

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
    WORKSPACE ||--o{ CHANGE_SET : captured_as
    TASK ||--o{ RESULT : produces
    CHANGE_SET ||--o{ RESULT : evidence_for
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

Worker 不决定 Project 方向、全局调度、最终验收或自动清理。串行保证覆盖 Runtime 的受管动作。发现外部输入时按[人工介入场景](07-scenario-walkthroughs.md#s3)处理。

## 4. Task

Task 是一次有边界的动作，保存目标、范围、约束、验收条件和输入版本。

```text
task_id, project_id, profile_snapshot_id
goal, scope, constraints, acceptance
input_changeset_id, input_context_version
lifecycle, revision
```

业务生命周期为 queued / assigned / running / awaiting_review / completed / canceled / failed。等待决策、恢复不明、取消请求作为控制记录和 attention 视图，不复制成多套独立恢复状态机。

关系包括 depends_on、reviews、follows_up、supersedes、created_by_decision。已验收 Task 的后续要求创建新 Task；未验收结果的修复仍可属于原 Task。新 Task 创建独立 thread，关联关系只传递明确选定的上下文、结果或 ChangeSet。

## 5. Attempt

Attempt 固定一次执行策略：Worker、Session 记录、Profile snapshot、环境引用及输入版本。一个 Task 同时最多一个未结算 Attempt。

```text
attempt_id, task_id, worker_id, session_id, sequence
profile_snapshot_id, environment_ref, input_changeset_id
lifecycle: preparing | running | reported | completed | interrupted | failed | superseded
released_at
```

创建新 Attempt：显式换 Session、放弃旧策略、换执行环境。先证明旧执行不再活动并结算占用，再创建新 Attempt；“换一个试试”不能绕过未知执行。

不创建新 Attempt：同策略 follow-up、只读查询重试、重连对账、确认未发送后重新投递同一语义 Turn。重新投递产生新的发送 Action/dispatch，保留旧记录。

同一 Attempt 内的后续轮次沿用 thread。Writer 的上一轮已结算且相关写入已确认静止后，才可派发下一轮。Runtime 重连后接回原轮次，或用历史补收原结果。只有换会话或执行策略才建立新 Attempt。

## 6. Turn 与发送动作

Turn 保存一次逻辑轮次及首条不可变 prompt。后续补话各有自己的不可变输入与 Action，并归入原 Turn。轮次结束后的 follow-up 建立新 Turn。

```text
turn_id, attempt_id, sequence, prompt_artifact_id, prompt_hash
codex_turn_id
delivery: prepared | sending | acknowledged | unknown | confirmed_delivered | confirmed_absent
execution: not_started | unresolved | responded | interrupted | failed
interrupt: none | requested | confirmed | unknown
response_artifact_id, result_validation, released_at
```

- 一次 `turn/start` 响应可关联原生 turn。可靠关联的通知或持久历史也可补齐映射。证据必须指向同一 thread 和这次派发。
- 每个逻辑 Turn 最多一个未结算派发。只有明确未交付且排除迟到风险时，才可授权新的发送 Action。超时、线程空闲、历史暂缺等情况保持未知。
- 连接内请求 ID 负责响应关联。原生 thread/turn ID 负责执行关联。业务结果由校验与验收记录确认。
- `task.steer` 只有在 Runtime 持有当前轮次占用且原生 ID 匹配时才能发出。App Server 校验 `expectedTurnId`。

## 7. AgentSession 与会话占用

```text
session_id, project_id, worker_id, task_id, codex_namespace, codex_thread_id
availability: pending_ref | available | unknown | unavailable
retention: retained | archived
summary_artifact_id, last_verified_at
```

AgentSession 保存归属和持久历史引用。先持久化创建意图，再用可靠的响应或关联证据登记 `codex_thread_id`。创建结果不明时保留 pending_ref 或 unknown 及原占用。满足[准备阶段放弃条件](04-lifecycles.md#abandon-preparation)时，可关闭本地 Attempt，原创建结果仍记为未知。相同 Codex 历史命名空间内，一个原生 thread 对应一个本地 Session。命名空间标识受管历史的作用域。

未释放的 Attempt 通过 `session_id` 持有会话占用。同一 Session 最多一个未释放的 Attempt。暂时断线或线程未加载时，恢复用原归属和占用继续对账。Attempt 结算后释放占用，保留线程历史。

## 8. Assignment 与执行占用

WorkerAssignment 保存 worker_id、task_id、acquired_at、released_at。Attempt、Turn 和 WorkspaceAccess 同样有显式占用。

```text
acquire → 执行 / 等待决策 / 交付或停止未知 → 证据确认并结算 → release
```

约束基于 released_at IS NULL。Task 已验收但写入尚未确认静止时，显示 completed + settlement_pending，相关占用仍保留。只读历史查询和事件订阅可以继续。已完成任务的目录与历史由独立资源策略管理。

## 9. 原生执行与审批观察

原生 thread 加载状态、turn 终态、item 和工具活动是 Observation。按已验证的命名空间与原生 ID 关联。连接代号只区分本地连接，PID、socket 路径和相似名称均不能单独确定任务归属。

AgentApproval 关联本地 Task/Turn、原生 thread/turn、待响应请求的作用域和标识、请求内容引用与人工决定。Runtime 只回应当前连接上重新核实为有效的请求。审批绑定具体工具动作和目标，回复前复核其权限范围。已拒绝、已结束或无法关联的请求保留实际结果。异常断线时以持久记录和重新收到的请求或结果对账。运行中未登记或来自外部的输入触发 Hold，保留双方证据。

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

同一规范化物理路径最多一个未释放 write access；严格 snapshot/read 与 write 不并存，多个 read 可并存。明确标为 live_observation 的诊断读取可观察变化，但不能作为稳定版本的验收证据。

路径冲突在 Runtime 全局检查；外部编辑器/人工不受数据库锁约束。shared_read、isolated_worktree、exclusive_checkout、review_target 是策略，不同时充当权限枚举。默认不同 Writer Task 各有独立 worktree，exclusive_checkout 需要明确例外授权。

WorkspaceAccess 负责 Runtime 内的调度互斥，工具的实际读写边界由[生效的 Codex 权限](01-context-and-decisions.md#workspace-permissions)执行。目录可以在占用释放后继续保留。确认当前受管执行已静止才释放访问占用，否则禁止冲突执行或删除目录。只读任务观察到 diff 只能证明发生变化，不能直接归因给该任务。

## 11. ChangeSet、Result、Artifact、Summary

ChangeSet 是不可变版本描述，可以用 Artifact manifest 表达：

```text
changeset_id, repository_id, base_commit, parent_changeset_id
tracked_patch_ref, untracked_manifest_ref, content_digest
source_task_id, source_turn_id, capture_evidence_ref
```

捕获要关联静止点，覆盖删除、重命名、二进制、文件模式和未跟踪文件；不直接打包 .git、凭据或无关大文件。捕获中检测到漂移则重新只读捕获或报告不稳定，不能发布伪一致快照。只读捕获重试不等于重发 prompt。

Review/TestResult 绑定 ChangeSet digest；修复 Task 在新 worktree 中物化该输入版本。基线不可取得、补丁冲突、关键文件未收录时暂停，不偷偷改用当前 main。新 ChangeSet 不自动继承旧版本的 Review 结论。

Result 保存来源 Turn、schema/profile digest、validation、acceptance 和 ChangeSet 引用。格式有效不等于业务验收通过。

Artifact 保存不可变内容、hash、大小、来源 Action/Observation。Summary 保存覆盖日志范围、对象版本、artifact hashes 和生成器信息；它可重建，但不能替代原始事实。

## 12. 人工决策、介入与阻塞

HumanDecision 保存问题、选项、选择、理由和证据。HumanIntervention 保存对象、开始/结束、来源、暂停范围和恢复选择。

ExecutionHold 是轻量控制记录：owner_type/id、reason、source_observation_id、opened_at、resolved_at、decision_id。原因包括 waiting_decision、delivery_unknown、stop_unknown、identity_unknown、human_intervention。每个原因有唯一归属；Task/Worker attention 是派生视图，不能“点恢复”绕过源问题。

暂停自动化不等于停止已经运行的 Agent；结束人工介入不自动解除其他 Hold。

## 13. 领域不变量

1. Worker 永久归属一个 Project。Session 永久归属其创建时的 Worker 和 Task。
2. 每个 Worker 和 Task 最多一个未释放 assignment，每个 Task 最多一个未释放 Attempt，每个 Attempt 最多一个未释放 Turn。
3. 每个原生 thread 在同一历史命名空间内唯一映射到一个 Session。每个 Session 最多一个未释放的 Attempt。
4. 同一 Turn 最多一个未澄清的发送。派发或停止未知期间保留相关占用。
5. 同一物理路径最多一个受管写占用，验收证据绑定确定的代码版本。
6. 业务终态、轮次终态、写入静止及资源保留独立记录。Worker unhealthy 时保留任务分配。
7. 所有业务转换经过 Transition Service。外部副作用先记录意图。
