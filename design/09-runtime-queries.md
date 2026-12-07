# 运行查询契约

任务提交后，Runtime 自行推进派发、恢复与结算。调用方用 Task ID 查询状态，需要定位一批任务时用搜索，需要排查时再查看执行明细或产物。

## 1. 接口与返回

| 接口 | 返回 |
| --- | --- |
| `task.submit` | 提交成功后返回 `task_id` 与初始状态。相同幂等键和请求重用已登记的提交回执，请求内容不同时返回冲突。 |
| `task.status(task_id)` | `task_id`、`status`、`attention`、`updated_at`。 |
| `task.list(project_id, query, filters, cursor)` | 任务摘要和下一页游标。摘要包含状态字段、目标、范围、当前或最近一次分配的 Worker、提交和结算时间、可用的失败或取消原因。 |
| `task.execution(task_id)` | Task 结算原因与时间、历次 Worker 分配及 Attempt、关联 Session 和 Turn、原生执行结果、可选的阻塞明细和结算证据引用。 |
| `task.artifacts(task_id)` | 已登记的输入和输出产物引用。包含产物 ID、用途、类型、版本或 hash、大小、登记时间和来源。 |
| `task.input_requests(task_id)` | 本地请求 ID、来源 Turn、问题和选项、阻塞属性、有效性及回复进度。 |

`status` 取 `queued`、`assigned`、`running`、`completed`、`failed` 或 `canceled`。当前阻塞以 `attention` 列表展示，正常时返回空列表。例如：

```json
{
  "task_id": "task_42",
  "status": "running",
  "attention": ["settlement_pending"],
  "updated_at": "2026-12-06T09:22:10Z"
}
```

`task.execution` 可展开待结算原因，如仍缺工具停止证据或正在重试 Artifact 登记。终态原因使用稳定的 `reason_code`，例如 `native_failed`、`native_interrupted`、`required_artifact_missing`、`required_artifact_invalid` 或 `canceled_by_request`。原因详情关联相应动作或证据。

使用 Runtime 的 Codex Worker 配置派发后，`task.execution` 返回 `codex_profile`。其中 `requested` 是请求设置，`thread_confirmed` 来自 App Server 的线程回执，`subagents` 和 `role_revisions` 是注册的角色设置及其版本。子角色配置不表示角色已被使用。旧记录缺省该字段，恢复或变更配置时也沿用原快照。

驻留 Runtime 首次派发的任务通过 `task.execution` 返回 `execution_policy`，包含派发时权限和等待时限、项目上下文与 Worker 指令的路径和 SHA-256。正文存入私有恢复记录。配置变更或断线恢复后仍可查询原快照。旧记录缺省该字段。

目标查询契约在 `task.execution` 中增加可选的 `blockers`。每项包含稳定原因码 `reason_code`、影响范围 `scope`、阻塞开始时间 `since` 和下一步处理方 `next_actor`。范围指出对应的 Runtime、后端、Task、Worker 或工作区。已核实的阻塞起点用 UTC 表示，旧记录没有可信时间时为 null。处理方区分 Runtime 自动推进、用户答复和运维处理。既有 `status` 和 `attention` 继续提供摘要。

| 当前阻塞 | 查询方可据此判断 |
| --- | --- |
| 等待用户输入 | 查看该 Task 的有效问题并提交答复。 |
| 额度暂满或后端暂时不可用 | 由 Runtime 在共享条件恢复后推进。 |
| 原生归属冲突或停止证据需人工核实 | 查受影响的执行和资源，按证据决定后续。 |

## 2. 搜索与分页

| 条件 | 首版语义 |
| --- | --- |
| `project_id` | 必填。限定在调用方有读取权限的 Project。 |
| `query` | 对 Task ID、目标和范围做字面子串匹配，任一字段匹配即可。忽略首尾空白，空串等同于省略。ASCII 字母忽略大小写，中文可直接按子串查询。 |
| `filters.status` | 按当前持久化状态筛选。传多值时匹配其中任一状态。 |
| `filters.worker_id` | 匹配当前分配的 Worker。没有当前分配时取最近一次分配，尚未分配的 Task 对应空值。历史分配见 `task.execution`。 |
| `filters.submitted_from` / `submitted_before` | 按 UTC 提交时间的左闭右开区间筛选，可单独传任一边界。 |
| `cursor` | 按 `submitted_at DESC, task_id DESC` 读取下一页。游标绑定原 Project、关键词及筛选条件。 |

关键字与各类筛选条件同时生效。每页限制返回条数，查询结果耗尽时下一页游标为空。各页读取各自的已提交快照。翻页期间状态和 Worker 可能变化，影响后续页的筛选结果。

搜索索引或 SQL 查询基于 SQLite 中的 Task 字段。完整 prompt、日志、文件内容及上层评测各自由引用访问。

## 3. 时间与耗时

时间以 UTC 表示。未发生或缺少可靠证据的时间返回空值。Attempt 与 Turn 明细保留时间来源，如 Runtime 事务、原生历史或首次可靠观察。

| 层级 | 起止字段 | 派生耗时 |
| --- | --- | --- |
| Task | `submitted_at` 为提交事务时间，`finished_at` 为终态提交时间。状态或 attention 变化时更新 `updated_at`。 | 任务总历时为 `finished_at - submitted_at`，包括排队、审批、恢复和结算。 |
| Assignment / Attempt | `assigned_at` 为分配事务时间，Attempt 记录创建、执行确认、结算及释放时点。 | 可由 `released_at - assigned_at` 得到占用时长。 |
| Turn | `started_at` / `ended_at` 优先取可核实的原生时间，否则使用首次可靠观察时间并标出来源。轮次仅从历史补收且无法核实开始时点时，保留开始时间为空。 | 两端时间可用于同一口径时计算轮次历时。观察时间计算的是观察区间，可能包含工具审批等待与断线，和模型实际计算时间分别理解。 |

缺少完整时间的历史记录可返回已知时间点，派生的最终耗时保持为空。重连补收记录原生时间或观察时间，并保留 Task 原结算时间。

## 4. 产物与快照边界

`task.artifacts` 从 SQLite 返回已登记的输入、输出和证据引用。失败、取消或捕获不完整时，可标记已登记的部分产物。产物正文按授权从受管 Artifact Store 读取，索引中登记的引用可以在 worktree 回收后继续使用。后续 Task 通过不可变 Artifact ID 选择具体版本。

每个只读请求使用同一个已提交的 SQLite 快照，并遵守 Project 的读取权限。App Server 断线或工作区已移除时，Runtime 仍可提供最近一次已确认的状态、attention、执行明细和登记引用。查询不会触发派发、对账或状态转换。产物已按保留规则删除或校验失败时，返回已记录的可用性，读取正文时报告实际错误，原 Task 结算记录继续保留。

上层程序与扩展使用同一查询接口，可自行选择查询时机和频率。变更状态、等待审批、待答问题及待结算等事实由 Runtime 持久化。评测、工具可用性分析、结果汇总和下一轮决策由上层执行。[数据与动作](05-data-and-actions.md)

<a id="input-requests"></a>

## 5. 待答问题与回复

| 接口 | 契约 |
| --- | --- |
| `task.status(task_id)` | 阻塞的原生请求待答时返回 `running` 和 `waiting_user_input`。请求是否可提交以请求明细为准。 |
| `task.input_requests(task_id)` | 从 SQLite 读取请求。`pending` 表示已核实仍待处理，`unknown` 表示需要对账，`closed` 表示已关闭。已登记回复的请求继续显示投递进度。 |
| `input.respond(input_request_id, answers)` | 以本地 ID 定位请求，按问题 ID 校验答案及允许的选项或自由文本。持久化回复 Action 后返回受理回执，执行器再向 App Server 回传。 |

调用方按权限查询和答复。相同幂等键与答案重用原回执，每条请求只登记一份答复。发送前复核当前连接的原生请求以及原 Turn，确认仍有效且未进入取消流程。断线后旧请求标记为 `unknown`，确认仍在当前连接有效后才可回复。已进入发送边界但结果不明时先对账。轮次结束或收到对应的 `serverRequest/resolved` 后关闭请求，迟到的答案返回失效。回复进度分别记录持久受理、本地已发送、原请求关闭及已取得的原生采纳证据。关闭可由答复、取消或轮次结束触发。协议关联和状态转换依据服务端消息处理。[协议识别与回复](08-codex-app-server-contract.md#user-input)
