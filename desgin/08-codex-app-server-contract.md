# Codex App Server 协议与验证边界

## 1. 证据基线

| 证据 | 当前状态 |
| --- | --- |
| 官方 App Server 文档 | 核对传输、握手、线程、轮次、审批和历史读取。 |
| 本机 CLI `0.174.0` 导出的 schema | 核对所需请求与事件的结构。schema 表示该二进制的协议形状。 |
| 运行验证 | 跨 Runtime 重启的轮次和工具续跑、离线审批、丢响应归属、停止写入及实际沙箱边界均待集成测试。 |
| Runtime 策略 | 串行分配、占用、验收、未知请求的处理和回收由本项目定义。 |

```sh
codex --version
codex app-server generate-json-schema --out /tmp/agent-cluster-codex-schema
```

支持范围以部署版本和契约测试为准。实验字段或方法可以记录能力状态，首版核心流程使用已核对的公开接口。[官方协议](https://learn.chatgpt.com/docs/app-server#protocol)

## 2. 连接与消息

部署使用独立驻留的 `codex app-server --listen unix://<socket-path>`。本地 Unix socket 上使用 WebSocket 帧承载双向 JSON-RPC，连接后依次发 `initialize` 和 `initialized`。Rust 可以收到响应、通知和服务端发起的请求，例如工具审批。请求 ID 的作用域是当前连接，用于匹配响应。持久关联使用已验证的 thread、turn 和 item 标识。

App Server 由独立服务管理，Rust Runtime 只管理自己的连接。配置使用 Runtime 专用的本地 socket，部署边界限制其他写入客户端。[连接与初始化](https://learn.chatgpt.com/docs/app-server#initialization)

## 3. 接口映射

| 用途 | Codex 接口 | 能证明的事实 |
| --- | --- | --- |
| 创建会话 | `thread/start` | 成功响应提供 thread 身份，随后可观察该 thread 的事件。 |
| 只读对账 | `thread/read`、`thread/turns/list`、`thread/items/list` | 查已知线程的状态和持久历史。按部署实际支持的历史查询方式读取。 |
| 恢复或重订阅 | `thread/resume` | 用原 thread ID 重新访问会话并接收事件。新生成由之后的输入触发。 |
| 派发 | `turn/start` | 成功响应带原生 turn。本地必须检查 thread 归属和当前执行占用，避免把新任务输入发到已有活跃轮次。 |
| 执行中补话 | `turn/steer` | 通过 `expectedTurnId` 校验当前轮次，补话仍属于这一轮。 |
| 中断 | `turn/interrupt` | 响应确认请求已受理。用相同 thread/turn 的 `turn/completed` 及 `interrupted` 状态确认结束。 |
| 输出与工具证据 | `turn/*`、`item/*`、`outputSchema` | 结构化结果或执行观察。关联完整证据后由 Runtime 进行业务验收。 |
| 审批与输入 | 服务端审批请求、`item/tool/requestUserInput` | 有效待响应请求。Runtime 按当前请求和人的决定回传。 |
| 写入权限 | 部署版的 sandbox 或权限配置 | 配置声明用于设定边界。用受控目录验证实际生效的读写限制，按具体工具动作和目标授权。 |
| 停止观察 | `thread/unsubscribe` | 移除本连接订阅。历史保留，后端可按空闲策略卸载线程。 |

[线程与接口](https://learn.chatgpt.com/docs/app-server#api-overview) · [轮次](https://learn.chatgpt.com/docs/app-server#turns) · [审批](https://learn.chatgpt.com/docs/app-server#approvals)

受管任务使用符合其沙箱策略的执行入口。官方文档标明 `thread/shellCommand` 在会话沙箱外运行，因此它不在 Runtime 的受管任务入口内。[App Server Shell Command](https://learn.chatgpt.com/docs/app-server#run-a-thread-shell-command)

## 4. 关联、重连和停止证据

- 本地记录原生 `threadId`、`turnId` 和必要的 item ID。超时、断线、历史有分页缺口时，保留未知和原占用。若 `thread/start` 响应丢失，仅凭名称、cwd 或时间无法确定归属。
- 创建结果未知时，只有证明从未派发轮次且创建阶段副作用已结算或隔离，才可放弃本地准备。迟到的创建响应只补充证据，旧 Attempt 保持终态。[准备阶段的退出](04-lifecycles.md#abandon-preparation)
- 重连时读取持久状态、对账并重订阅已验证的活跃线程。通知缺口用历史补齐，结果和结算按稳定 ID 幂等登记。断线前的增量与历史快照分别处理，避免把重放内容拼接两次。
- 在途轮次继续运行是独立 App Server 部署的验收条件。只读历史、重新订阅和模型在同一轮继续是三个可分别测试的事实。App Server 自身退出时，现有历史用于判断原执行，无法证明的部分保持未知。
- 轮次结束后还要核对相关工具和 worktree 的写入静止。后台终端查询和终止接口在官方文档中标为实验能力。依部署的可验证证据或明确的人工核实来结算占用。
- 分开核对已批准且执行中的工具、断线前已有审批和离线期间才产生的审批。官方文档记载部分命令审批在无合格连接时会被拒绝，具体处理以部署版本测试为准。重连仅回应仍有效的审批。[Codex 命令审批契约](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)
- 本机 schema 中 `spawnAgent` 是协作事件里的工具名，客户端请求列表没有对应 RPC。已观测的子线程及其事件能用于排查。需由 Runtime 独立调度的工作使用顶层 thread。

[历史查询](https://learn.chatgpt.com/docs/app-server#read-a-stored-thread-without-resuming) · [空闲卸载](https://learn.chatgpt.com/docs/app-server#unsubscribe-from-a-loaded-thread) · [断线期间工具卡住的旧版报告](https://github.com/openai/codex/issues/40306)

## 5. 契约测试

优先验证握手、事件关联、审批往返、历史分页及响应丢失。真实集成测试须覆盖独立 App Server 上的双 Worker 并发，包含 Runtime 重启前后仍在执行的工具、断线期间完成的结果、待审批请求、取消和 App Server 自身退出。以 [Runtime 验收](06-runtime-architecture.md#acceptance) 为发布门槛。
