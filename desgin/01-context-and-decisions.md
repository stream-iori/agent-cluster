# 设计边界与决策

## 1. 系统定位

长期 Runtime 是单机、持久化的 Agent 控制面。Rust/Tokio Runtime 管 Project、Worker、Task、权限、调度、结算和恢复。Codex App Server 管原生会话、轮次、工具执行、结果和审批请求。首版由一个独立驻留的 App Server 服务多个受管任务，Runtime 通过专用 Unix socket 连接。[协议与验证状态](08-codex-app-server-contract.md)

| 对象 | 控制边界 |
| --- | --- |
| 人类与 Leader | 人决定目标、原则和授权。Leader 或上层系统拆任务、拉取状态和产物，决定评测、汇总、集成及下一轮工作。 |
| Runtime | 保存执行状态和动作记录，串行协调每个 Worker，核实工具审批与目录归属，自动结算任务。 |
| App Server | 执行已提交的轮次，提供 thread、turn、item 和审批的原生证据。 |

Runtime 是 RSI 的运行基础。CLI、提示词或 `--help` 的迭代可表达为普通 Task，也可分给多个 Worker 并行开发。运行时间、状态和产物引用持久化后供上层按需查询。评测、工具可用性观察、改动汇总和迭代决策由上层承担。[运行查询](09-runtime-queries.md)

App Server 由独立服务管理，生命周期与 Rust Runtime 分开。**Rust Runtime 重启时，已提交且可继续的轮次须在原 App Server 继续运行。** 还需审批的工作以部署版 App Server 实际返回的等待、拒绝或结束为准。App Server 自己退出或重启时，Runtime 按历史证据处理未结算执行。[恢复与验收](06-runtime-architecture.md#recovery)

## 2. Project、Worker 与会话

- Project 保存长期目标、原则、授权和决策。完成时展示未结算任务，并记录人的处理决定。会话历史、worktree、结果和证据默认保留。
- Worker 是配置声明的长期角色，固定归属一个 Project，一次最多一个未释放任务分配。Worker 不健康时保留原分配，恢复后继续核对原任务。
- Task 固定本次目标、约束、输入和必要产物。首版每个 Attempt 使用独立 Session，由适配器创建顶层 Codex thread。Session 固定归属原 Worker 和 Task，绑定 `thread.id`。
- 执行中补话沿用原 Turn。轮次结束后的追加工作创建关联 Task，可引用之前的输入、产物或 ChangeSet。
- 需要 Runtime 独立派发、取消和结算的工作各用自己的顶层 thread。Codex 原生 Subagent 由父 Agent 委派。子线程活动用于观察和结算证据。

## 3. 派发、取消与自动结算

| 情况 | Runtime 处理 |
| --- | --- |
| 派发或会话创建 | 先记录意图，再发外部请求。已知 thread 归属后才发送任务。 |
| 响应丢失 | 保留结果未知和相关占用，按已记录请求、线程历史及可靠证据对账。证据充分后才授权新的副作用。 |
| 请求取消 | 冻结新派发，核对原生 thread 和 turn 后按需中断。收集轮次终态及工具和目录停止写入的证据。 |
| 轮次结束 | 核对原生终态，确认受管执行静止，保存必要产物或记录明确失败原因，结算 Task 并释放本次占用。 |
| 查询与保留 | Task 提供状态，执行明细和产物引用按需查询。会话历史、工作目录和产物按保留策略管理，回收需显式授权。 |

轮次结束后仍有写入或持久化缺口时，保留原 Task 阶段和相关占用，显示待结算原因。可记录人工核实的对象、范围和依据。[生命周期](04-lifecycles.md)


## 4. 会话内接管

通过 Runtime 查看历史和实时事件、回应审批、补充指令或取消。显式介入默认暂停相关 Worker 的新自动派发，继续观察既有轮次并保留占用。结束介入时明确选择继续、取消或保留，只解除本次介入造成的阻塞。

进行中的补话绑定当前轮次。轮次结束后可读历史，也可提交引用原 Task 和产物的新 Task。发现外部写入了受管线程时，记录冲突并冻结相关自动输入，等人确认后再恢复。

<a id="workspace-permissions"></a>

## 5. 工作目录策略

| Task 类型 | 默认策略 |
| --- | --- |
| Explore / 只读分析 | `shared_read` |
| Implement / Writer | `isolated_worktree` |
| 明确授权的单 Writer | `exclusive_checkout` |
| Review | `review_target`，绑定不可变 ChangeSet 或确定提交 |

同一物理路径的受管写占用互斥。不同 Writer Task 默认用独立 worktree。测试、Review 和修复引用确定版本。结算和取消保留目录，Git 集成和资源回收由明确授权触发。[领域模型](03-domain-model.md)

派发前核对部署版实际生效的 Codex 权限。Explorer、Reviewer 使用只读沙箱。Writer 的可写范围限定为分配的 worktree 和明确授权的辅助路径。cwd 和目录占用负责定位和协调，写入限制由沙箱执行。审批绑定具体工具动作和目标。无法核实生效范围或审批将超出授权时暂停该动作，交给人工处理。[Codex 轮次权限](https://learn.chatgpt.com/docs/app-server#turns)

## 6. 状态变更和审计

业务转换统一经过 Transition Service。它用 SQLite 短事务维护占用、授权、动作和审计。外部事件及历史读取作为带来源的 Observation 提交。状态未知时保留事实和缺口，恢复以原线程、轮次及本地动作记录为依据。[数据设计](05-data-and-actions.md)
