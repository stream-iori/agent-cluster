# Codex App Server 协议与验证边界

## 1. 证据基线

| 证据 | 当前状态 |
| --- | --- |
| 官方 App Server 文档 | 核对传输、握手、线程、轮次、审批和历史读取。 |
| 本机 CLI `0.174.0` 导出的 schema | 核对所需请求与事件的结构。schema 表示该二进制的协议形状。 |
| 运行验证 | 驻留 Runtime 双 Worker 续跑、App Server 单独退出、同轮用户输入和 Writer 沙箱已有本地实测。完整发布条件见 [Runtime 验收](06-runtime-architecture.md#acceptance)。 |
| Runtime 策略 | 串行分配、占用、自动结算、未知请求的处理和回收由本项目定义。 |

```sh
codex --version
codex app-server generate-json-schema --out /tmp/agent-cluster-codex-schema
```

支持范围以部署版本和契约测试为准。实验字段或方法可以记录能力状态，首版核心流程使用已核对的公开接口。[官方协议](https://learn.chatgpt.com/docs/app-server#protocol)

本地 Codex CLI `0.174.0` 的复验记录：

| 用例 | 可核对的结果 |
| --- | --- |
| Rust Runtime 在工具运行中退出 | Task `d1545582-1744-48f4-87f4-e1fd4faaef02` 在离线期间完成，补收原 Turn `01a24bbe-bf22-7362-b99b-f46752d2c735`。Task `e1304809-7898-44e8-81a1-8fc874237397` 接回仍在途的 Turn `01a24bbe-bf44-7670-b94e-f6870e4d2065`。各登记 3 项产物。 |
| App Server 在工具运行中单独退出 | Task `1be6c69f-4b61-4a58-b96a-647cf24a7ed5` 保留原 Turn `01a24bc0-1699-7ab2-a190-d3a25dd2f7ab` 和 `recovery_required`，Runtime 持续提供查询。 |
| 用户输入与审批 | CLI 答案回到原 Plan 轮次。真实验收中，已批准的工具在断线后完成，Turn 为 `01a24bfb-5acf-7722-824e-f2920b055394`。断线前待审批和断线后才出现的审批，在观察连接接回原 thread 后均收到可核对的请求并拒绝，受控写入未发生。两项 Turn 分别为 `01a24bfb-5ad0-7472-ab54-efc7977d5574` 和 `01a24bfb-5ace-7c10-91d7-e57682d4ab6b`。Runtime 对旧请求失效和新请求归属的处理通过模拟协议测试。 |
| 补话与备份对账 | CLI 补话动作 `d93f20aa-dabc-4e82-b627-92978cfc2b31` 收到原 Turn `01a24bca-4ba9-7012-8489-e14c6ad00a67` 的确认。两任务选择路径实际完成，备份副本只读查询下游原生终态。丢回执后按客户端消息 ID 找回轮次的场景通过模拟协议测试。 |
| Writer | 真实 Writer 成功登记 ChangeSet。受控沙箱探针可写分配目录，写相邻目录被拒绝。Shell 与原生 Subagent 的停止证据另按目标部署版验收。 |
| 仓库交接 | 在隔离的普通 Git 仓库中，Task `3002e983-d825-4a90-987a-3789d37f5293` 和 `05d0fc7d-a114-4456-acce-393c39c53c74` 的执行窗口重叠，各登记 ChangeSet。Task `773c4935-fade-49b1-a447-7bb4114eb4bd` 审查左侧版本，修复 Task `5911664c-88b4-4d2e-8fd1-729237b16b62` 在新 worktree 接续该版本。 |
| 容量与回收 | 独立 96 MiB 测试卷上，新任务在低空间时保持排队并能取消。已在途任务 `97f1ed44-a901-4702-be40-9b4ebd9b8e70` 在原轮次结算并登记 3 项产物。受控 worktree 测试在回收后复用了原 ChangeSet。 |


## 2. 连接与消息

部署使用独立驻留的 `codex app-server --listen unix://<socket-path>`。本地 Unix socket 上使用 WebSocket 帧承载双向 JSON-RPC，连接后依次发 `initialize` 和 `initialized`。Rust 可以收到响应、通知和服务端发起的请求，例如工具审批。请求 ID 的作用域是当前连接，用于匹配响应。持久关联使用已验证的 thread、turn 和 item 标识。

App Server 由独立服务管理，Rust Runtime 只管理自己的连接。配置使用 Runtime 专用的本地 socket，部署边界限制其他写入客户端。[连接与初始化](https://learn.chatgpt.com/docs/app-server#initialization)

<a id="native-identity"></a>

## 3. 原生身份与接口映射

本地 Session 绑定 `(codex_namespace, thread.id)`。App Server 的 `thread.sessionId` 标识会话树根，派发与恢复使用 `thread.id`。本地 Turn 在所属 Session 内绑定 `turn.id`。RPC 响应用连接内请求 ID 匹配请求，随后按请求对应的 thread 核对返回的 `turn.id`。[Codex 线程接口](https://learn.chatgpt.com/docs/app-server#threads)

| 用途 | Codex 接口 | 能证明的事实 |
| --- | --- | --- |
| 创建会话 | `thread/start` | 用响应的 `thread.id` 绑定本地 Session，随后可观察所绑定 thread 的事件。 |
| 只读对账 | `thread/read`、`thread/turns/list`、`thread/items/list` | 查已知线程的状态和持久历史。按部署实际支持的历史查询方式读取。 |
| 恢复或重订阅 | `thread/resume` | 用原 thread ID 重新访问会话并接收事件。新生成由之后的输入触发。 |
| 派发 | `turn/start` | 成功响应带原生 turn。核对返回轮次是否属于预期派发后，才把 `turn.id` 绑定本地 Turn。 |
| 执行中补话 | `turn/steer` | 通过 `expectedTurnId` 校验当前轮次，补话仍属于这一轮。 |
| 中断 | `turn/interrupt` | 响应确认请求已受理。用相同 thread/turn 的 `turn/completed` 及 `interrupted` 状态确认结束。 |
| 输出与工具证据 | `turn/*`、`item/*`、`outputSchema` | 结构化结果或执行观察。Runtime 关联原生终态、受管写入停止证据和必要产物后结算 Task。 |
| 操作审批 | 服务端审批请求 | 按工具动作和目标核对权限，向当前请求返回审批决定。 |
| 用户选择或补充信息 | `item/tool/requestUserInput` | 按问题 ID 回答当前请求，同一 Turn 可有多次请求。 |
| 写入权限 | 部署版的 sandbox 或权限配置 | 配置声明用于设定边界。用受控目录验证实际生效的读写限制，按具体工具动作和目标授权。 |
| 停止观察 | `thread/unsubscribe` | 移除本连接订阅。历史保留，后端可按空闲策略卸载线程。 |

[线程与接口](https://learn.chatgpt.com/docs/app-server#api-overview) · [轮次](https://learn.chatgpt.com/docs/app-server#turns) · [审批](https://learn.chatgpt.com/docs/app-server#approvals)

受管任务使用符合其沙箱策略的执行入口。官方文档标明 `thread/shellCommand` 在会话沙箱外运行，因此它不在 Runtime 的受管任务入口内。[App Server Shell Command](https://learn.chatgpt.com/docs/app-server#run-a-thread-shell-command)

## 4. 关联、重连和停止证据

- 本地记录原生 `threadId`、`turnId` 和必要的 item ID。超时、断线、历史有分页缺口时，保留未知和原占用。若 `thread/start` 响应丢失，仅凭名称、cwd 或时间无法确定归属。
- `turn/start` 的输入可能加入已有活跃轮次。新派发前核对线程归属、执行占用和当前轮次。响应返回已知旧轮次或归属不明时记录冲突，冻结相关派发并对账。已有绑定继续有效。[Codex 活跃轮次输入](https://github.com/openai/codex/blob/main/sdk/python/docs/api-reference.md#turn-options)
- 创建结果未知时，只有证明从未派发轮次且创建阶段副作用已结算或隔离，才可放弃本地准备。迟到的创建响应只补充证据，旧 Attempt 保持终态。[准备阶段的退出](04-lifecycles.md#abandon-preparation)
- 重连时读取持久状态、对账并重订阅已验证的活跃线程。响应、通知、历史回读通过已核实的身份关联同一条 Turn 绑定。断线前的增量与历史快照分别处理，避免重复拼接。已结算轮次仍可补存观察。
- 在途轮次继续运行是独立 App Server 部署的验收条件。只读历史、重新订阅和模型在同一轮继续是三个可分别测试的事实。App Server 自身退出时，现有历史用于判断原执行，无法证明的部分保持未知。
- 轮次结束后还要核对相关工具和 worktree 的写入静止。后台终端查询和终止接口在官方文档中标为实验能力。依部署的可验证证据或明确的人工核实来结算占用。
- 分开核对已批准且执行中的工具、断线前已有审批和离线期间才产生的审批。官方文档记载部分命令审批在无合格连接时会被拒绝，具体处理以部署版本测试为准。重连仅回应仍有效的审批。[Codex 命令审批契约](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)
- 本机 schema 中 `spawnAgent` 是协作事件里的工具名，客户端请求列表没有对应 RPC。已观测的子线程及其事件能用于排查。需由 Runtime 独立调度的工作使用顶层 thread。

[历史查询](https://learn.chatgpt.com/docs/app-server#read-a-stored-thread-without-resuming) · [空闲卸载](https://learn.chatgpt.com/docs/app-server#unsubscribe-from-a-loaded-thread) · [断线期间工具卡住的旧版报告](https://github.com/openai/codex/issues/40306)

<a id="rpc-recovery"></a>

### 4.1 各类 RPC 的核对与重发

发送前提交动作身份、目标、适用的执行归属和发送标记。进入发送边界后因超时、崩溃或断线失去结果，按可能已经发出处理。连接内 RPC ID 用于关联响应，持久派发标识用于从历史核对副作用。

| 操作 | 发送前保存 | 可确认的结果与后续发送条件 |
| --- | --- | --- |
| `thread/start` | 创建意图、Attempt、历史命名空间和执行设置 | 由匹配响应或可验证的原生身份建立绑定。仅有名称、cwd 或时间时保留创建未知。满足安全放弃条件后，可明确授权新 Attempt 重新准备。 |
| `turn/start` | 原 thread、Attempt、Turn、输入版本和客户端消息 ID | 用匹配响应及已核实的新轮次身份，或在历史中用同一客户端消息 ID 查证。确认无副作用且旧调用无迟到风险后，可经明确授权创建新发送动作。 |
| `turn/steer` | 补话动作、输入引用、预计的 thread/turn 和用于对账的输入标识 | 用匹配响应或关联的原生输入核实。交付未知时读取原轮次历史。只有确认无交付、无迟到风险且原 Turn 仍活跃，才允许明确授权的新补话。 |
| `turn/interrupt` | 中断意图、原生 thread/turn 和发送标记 | 匹配响应确认受理，原轮次终态确认执行停止，写入仍需独立核实。活跃快照只说明轮次仍活跃。交付未知时，自动重发要求部署版已验证对同一原生 Turn 重复调用的安全语义、原 Turn 仍活跃且原中断意图仍有效。证据不足时保留未知并继续观察。 |
| 输入和审批回复 | 人的决定、原请求及连接身份、执行归属和回复动作 | 发送成功记录本地已发送，`serverRequest/resolved` 或轮次终态可关闭请求，采纳需有相应原生证据。进入发送边界后结果未知时先对账。旧连接的原请求 ID 保留用于审计。重新收到并核实为有效的新请求后，按当前请求登记和授权。 |

写入静止的确认范围覆盖本 Task 的 Shell、原生 Subagent 和可能继续写入的工具。部署版证据须能说明相关执行均已结束，或相关写入路径已被可靠隔离。只看到父轮次终态、Shell RPC 返回或短时目录稳定时，静止仍待核实。[停止证据](04-lifecycles.md#stop-evidence)

## 5. 契约测试

优先验证握手、事件关联、审批往返、历史分页及响应丢失。真实集成测试须覆盖独立 App Server 上的双 Worker 并发，包含 Runtime 重启前后仍在执行的工具、断线期间完成的结果、待审批请求、取消和 App Server 自身退出。同时验证 Writer 使用 Shell、原生 Subagent 的正常结束和仍有后台写入的两条路径，并记录后端版本和判定依据。停止证据不充分时保留占用。以 [Runtime 验收](06-runtime-architecture.md#acceptance) 为发布门槛。

<a id="user-input"></a>

## 6. 识别选择请求并回复

**驱动按 JSON-RPC 消息类型和 `method` 识别待答请求，无需让 LLM 再判断每条输出。** 收到 `item/tool/requestUserInput` 服务端请求后，解析 `params.questions`，按原生 `threadId`、`turnId` 和 `itemId` 核对归属，记录当前连接和原请求 `id`。请求先于轮次绑定到达时，先保留观察，核实归属后才开放回复。普通 `agentMessage` 及其增量按输出流处理，即使文本中有问题或选项。

回复是发给原服务端请求的 JSON-RPC response。使用原请求 `id`，以问题 ID 为键传答案。终端输入的选项编号先映射为该问题的选项值。假设原请求 `id` 为 `42`，问题 ID 为 `output_format`，选项为 `JSON`：

```json
{"id":42,"result":{"answers":{"output_format":{"answers":["JSON"]}}}}
```

执行中的输入回到同一 Turn。`turn/steer` 用于普通补话，`approval.respond` 用于工具和权限审批。`serverRequest/resolved` 表示该请求已关闭，也可能由轮次结束或中断触发。答案是否已发送、是否有后端采纳证据分别记录。[输入请求协议](https://learn.chatgpt.com/docs/app-server#toolrequestuserinput)

以部署版 schema 和测试确认请求是否阻塞。官方测试覆盖 Plan 模式下的阻塞输入，也覆盖开启对应特性后的 Default 模式非阻塞输入。业务要求回答后才能开工，而所用模式无法保证原 Turn 等待时，可让首个 Task 按约定的 `outputSchema` 产出选项 Artifact。调用方取得用户答案后，提交引用该产物和答案的新 Task。[官方往返测试](https://github.com/openai/codex/blob/main/codex-rs/app-server/tests/suite/v2/request_user_input.rs)


## Worker 模型与原生子角色

- 主 Agent 的模型和线程档位使用 `thread/start.model` 和 `thread/start.serviceTier`。推理强度通过 `thread/start.config.model_reasoning_effort` 以及 `turn/start.effort` 传递，只读交互 Plan 也传入同一强度。预检和首次派发使用 `model/list` 核对组合。
- 原生角色通过 `thread/start.config.agents` 和版本化的角色文件注册。父 Agent 使用原生委派工具选择角色，子角色保留父级权限。
- 独立子角色档位需要观察仅指定角色后的实际模型请求。使用本地模型接口探针时，Codex 0.174.0 的子请求采用了角色指定的 `gpt-6-luna` 和 `low`，仅选择角色时请求未携带所配的 `priority`。打开单次委派覆盖并显式传入 `service_tier` 后，子请求才携带该档位。因此现阶段阻止这类配置派发。模型目录中列出某个档位仅说明模型可选该档位。
