# Agent Cluster

## 运行 Rust 原型

示例用两个真实 Codex 任务完成一次 CLI 迭代。A 补齐 `--format` 的说明，外部评测发现缺少 JSON 用法示例，B 基于 A 的改动和报告补齐示例。Codex 以只读权限返回结构化修改，Rust 只写入隔离 worktree 的 `help.txt` 和 `prompt.md`。结果、改动和评测报告可通过命令行查询。

准备 Rust `1.100.0`、Git 和已登录的 Codex CLI。使用 Codex CLI `0.174.0` 验证了这条路径。

在第一个终端启动独立 App Server，记下打印的目录。

```sh
cluster_demo_dir=$(mktemp -d /tmp/agent-cluster.XXXXXX)
printf '%s\n' "$cluster_demo_dir"
codex app-server --listen "unix://$cluster_demo_dir/app.sock"
```

在第二个终端进入仓库。将 `cluster_demo_dir` 的值填为第一个终端打印的路径。

```sh
cargo install --path . --locked
cluster_demo_dir=/tmp/agent-cluster.XXXXXX
cargo run --locked --example cli_rsi -- \
  --runtime "$(command -v agent-cluster)" \
  --socket "$cluster_demo_dir/app.sock" \
  --state "$cluster_demo_dir/state" \
  --run-id demo-1
```

结果为一行 JSON。`status` 为 `passed` 时，`help` 包含 `demo-cli --format json`，`task_a`、`task_b` 和两个评测报告 ID 可用于追溯。首次运行加 `--stop-after-a` 可停在 A 的评测之后。同一运行 ID 再运行时省略该参数，即可接续 B。

填入结果中的任务和报告 ID，查询状态、列出产物或读取报告。

```sh
task_id=TASK_ID
report_id=ARTIFACT_ID
agent-cluster --state "$cluster_demo_dir/state" task status "$task_id"
agent-cluster --state "$cluster_demo_dir/state" task artifacts "$task_id"
agent-cluster --state "$cluster_demo_dir/state" artifact read "$report_id"
```

`task run --socket PATH --spec FILE` 接收包含 `idempotency_key`、`goal`、绝对 `repo` 路径和完整 `base_commit` 的 JSON。后续任务可提供 `input_changeset` 及同一来源任务的 `evaluation`。`task run` 返回任务状态，调用方以 JSON 中的 `status` 和 `attention` 判断结果。`artifact register --task ID --kind evaluation --file FILE` 登记外部评测报告。

每个 Worker 同时执行一个未结算任务。未指定 Worker 时使用 `default`。重复提交相同请求会返回原任务。交付或执行结果未知时保留原任务占用，状态查询仍可用。出现 `settlement_pending` 时，重试同一请求可以继续保存已核实结果。示例仓库、worktree、SQLite 和产物都保留在指定状态目录。

### 恢复同一轮次

如果前台 Rust 进程退出，App Server 仍在运行时可用原 Task ID 恢复。

```sh
agent-cluster --state "$cluster_demo_dir/state" task recover "$task_id" \
  --socket "$cluster_demo_dir/app.sock"
```

恢复会接回已确认的活跃轮次，或补收离线期间的结果。重复恢复可返回已结算的原任务和产物。若提交时指定了 `--history-namespace`，恢复时传同一个值，默认是 `agent-cluster-local`。缺少原生轮次 ID、恢复快照或结果证据时，查看状态中的待确认原因。

### 并行 Worker、取消和人工输入

下列命令使用同一个状态目录。各 Worker 拥有独立的任务占用和 worktree。

| 操作 | 命令 |
| --- | --- |
| 注册 Worker | `worker register second` |
| 指定 Worker | `task run --worker second --socket PATH --spec FILE` |
| 使用 Writer | 在 `task run` 上加 `--writer` |
| 请求取消 | `task cancel TASK_ID` |
| 启用人工交互 | 在 `task run` 上加 `--interactive` |
| 查询提问或审批 | `task input-requests TASK_ID` 或 `task approvals TASK_ID` |
| 回答问题 | `input respond REQUEST_ID --answers-file FILE` |
| 回应审批 | `approval respond REQUEST_ID --decision accept\|decline` |

所有命令通过前台进程持有 App Server 连接，查询和回复在另一终端运行。答案文件以问题 ID 为键，例如 `{"format":{"answers":["JSON"]}}`。回复先排队，连接发送后标为 `sent`，App Server 确认请求关闭后标为 `sent_closed`。断线后旧请求不能补发。只读交互使用 Codex Plan 模式。没有阻塞输入能力的部署可由上层分两次提交任务，先获取选择，再带着答案提交下一项任务。

Writer 只结算隔离 worktree 中对 `help.txt` 和 `prompt.md` 的修改。成功后可用 `input_changeset` 复用产物。无法确认工具停止写入时，任务保留占用。审批可拒绝扩大权限的操作，只允许批准能绑定到指定文件的单次修改。

## 驻留 Runtime 与项目接入

在一个终端启动独立 Codex App Server。另一个终端使用同一个私有状态目录启动 Runtime。升级 SQLite 前，先停止使用该状态目录的旧前台执行进程。已有任务归入 `default`，原有 Task ID 和产物 ID 可继续查询。

以下配置把一个 Git 仓库接入为 `demo`。用实际绝对路径替换两处路径。示例约定基线有已跟踪的 `help.txt` 与 `prompt.md`，并已支持 `--format text|json`。可将 [CLI 样例](examples/fixtures/cli-rsi/) 复制到新仓库并提交，作为可重复的接入基线。

```toml
[runtime]
max_active_executions = 4
timeout_seconds = 180

[app_server]
socket_path = "/private/tmp/agent-cluster.example/app.sock"
history_namespace = "agent-cluster-local"

[projects.demo]
repositories = ["/path/to/repo"]

[projects.demo.workers.writer]
writer = true

[projects.demo.workers.reviewer]

[projects.demo.workers.interactive]
```

```sh
agent-cluster --state "$cluster_demo_dir/state" runtime serve --config runtime.toml
```

在调用方终端，`task submit` 在受理事务提交后立即返回 JSON。退出调用终端后，Runtime 负责排队、派发和结算。App Server 离线时已接受的任务留在队列。相同项目内，重复提交原请求返回同一个 Task ID。每个 Worker 同时执行一个任务，项目内入口和 Writer 权限以驻留 Runtime 的配置为准。

```sh
agent-cluster --state "$cluster_demo_dir/state" task submit \
  --config runtime.toml --project demo --worker writer --spec task.json
agent-cluster --state "$cluster_demo_dir/state" task list \
  --project demo --query format --status completed --limit 10
agent-cluster --state "$cluster_demo_dir/state" task execution TASK_ID
```

以 `next_cursor` 原值调用 `--cursor` 读取下一页，沿用其余筛选条件。时间筛选用 UTC 毫秒 `--submitted-from-ms` 和 `--submitted-before-ms`，分别包含下界和排除上界。任务、产物、问题和审批查询直接读本地 SQLite，App Server 退出后仍能读已登记数据。时间戳来自 Runtime 提交和观察，任务历时覆盖排队到结算。

### 查看生效配置与限制 Worker

`runtime check --config runtime.toml --project demo` 的 `effective_config` 显示该配置下次启动时采用的仓库、Worker 授权、模型和限额，并标明取值来源。App Server 离线时仍返回这些值及连接失败原因。实际模型以派发回执中的设置为准。

下面是可加入现有配置的字段。两份文本文件的相对路径从配置文件所在目录起算。

```toml
[runtime]
timeout_seconds = 180
recovery_timeout_seconds = 90

[app_server]
connect_timeout_seconds = 5

[projects.demo]
context_file = "project.md"

[projects.demo.workers.reviewer]
allowed_task_modes = ["repo_review"]
allow_interactive = false
instructions_file = "reviewer.md"
timeout_seconds = 120
```

`allowed_task_modes` 可使用 `cli_rsi`、`repo_change`、`repo_review`。省略任务模式和交互字段时沿用原授权。仓库、Writer 和写路径约束一起检查。规则收紧后，超出新授权的排队任务显示 `project_policy_changed`。

执行超时表示 Runtime 停止本次等待并开始对账原轮次。恢复超时限制单次自动对账，默认使用 Runtime 的执行超时值。连接超时可单独设置，省略时首次连接、预检和恢复分别使用原有的 3、5、30 秒。三个超时范围均为 1 到 3600 秒。

Runtime 启动时读取配置和上下文文件。重启后新派发使用更新后的设置，原轮次恢复沿用执行快照。`task execution` 的 `execution_policy` 显示当时的权限、超时及文本摘要。前台命令的等待仍由其 CLI 参数指定。

### 为 Leader、Worker 和 Subagent 选择模型

在 Runtime 的配置文件里为每个受管 Worker 设置 `codex`。Leader 由 Runtime 派发时，像下面这样添加一个独立的 Worker。外部 Leader 使用它自己的 Codex 配置。

```toml
[app_server.codex_defaults]
service_tier = "default"

[projects.demo.workers.leader.codex]
model = "gpt-6.2-sol"
reasoning_effort = "high"

[projects.demo.workers.leader.codex.subagents.change-review]
description = "审查变更并报告发现"
model = "gpt-6.2-sol"
reasoning_effort = "medium"
```

Worker 的设置逐字段覆盖 `app_server.codex_defaults`，未填写的字段由 Codex 自身配置决定。使用 `runtime check --config runtime.toml --project demo` 检查当前 App Server 模型目录，模型、推理强度和档位必须由该部署支持。

父 Agent 可以按名称委派给配置中的原生子角色。原生角色单独的 `service_tier` 只有在后端验证覆盖生效后才开放。当前没有通过验证的组合，显式填写会在预检和派发前报告不支持。需要独立指定档位的工作可以提交给单独的 Runtime Worker。

`task execution` 的 `codex_profile` 显示当时的主 Agent 请求参数、已确认的线程配置及子角色版本。重新启动 Runtime 后，新派发使用新配置，原轮次恢复沿用已有记录。前台 `task run` 使用 Codex 自身配置。

### 用公开 CLI 接续参考扩展

```sh
cargo run --locked --example cli_rsi -- --runtime "$(command -v agent-cluster)" \
  --state "$cluster_demo_dir/state" --config runtime.toml \
  --project demo --repo /path/to/repo --worker writer --run-id rsi-1 --stop-after-a
```

以相同参数重跑并省略 `--stop-after-a`，即可继续下一步。扩展把基线、提交键、Task ID 和评测决定保存到状态目录下的 `demo-runs/rsi-1`。遇到待答或待对账任务会返回 `pending`，处理后用原运行 ID 接续。

将上一条命令的 `--worker writer --run-id rsi-1 --stop-after-a` 换成 `--run-id parallel-1 --parallel-workers writer,reviewer,interactive`，可提交并查询三项独立工作。样例包含正常修改、故意返回空修改的失败步骤和等待人工选择的步骤。对失败项加 `--retry-failed TASK_ID` 可显式补交，并保留其余任务和产物。

### 补话与两任务选择

`task status TASK_ID` 返回当前 `turn_id`。把补话写入 UTF-8 文件，再用原轮次 ID 和本次补话的幂等键提交。

```sh
agent-cluster --state "$cluster_demo_dir/state" task steer TASK_ID \
  --expected-turn-id TURN_ID --input-file note.txt --idempotency-key note-1
```

`task execution TASK_ID` 展开补话回执。`acknowledged` 表示原轮次接受了补话，`delivery_unknown` 表示还需要读历史核对。原轮次结束后，用新 Task 追加工作。审批请求重连后使用重新核实的新请求 ID。

如果选择必须在执行前确定，可用两个 Task 交接。第一个 Task Spec 加入 `"choices": true`，让 Codex 输出问题和选项。任务完成后，用 `task artifacts` 和 `artifact read` 读取 `choices` 产物。第二个 Task Spec 通过以下字段选定同一项目中已登记的选项，再填写实际工作目标。

```json
{"selected_choice":{"artifact_id":"CHOICES_ARTIFACT_ID","option_id":"json"}}
```

### 备份、磁盘余量与显式回收

| 操作 | 命令 |
| --- | --- |
| 备份 SQLite 和已登记 Artifact | `runtime backup --out NEW_BACKUP_DIR` |
| 导入备份 | 对新的 `--state` 路径执行 `runtime restore --from BACKUP_DIR` |
| 从恢复副本查证原生轮次 | `runtime reconcile TASK_ID --config runtime.toml` |
| 查看执行占用和磁盘余量 | `runtime status --config runtime.toml` |
| 查看任务工作目录和回收记录 | `workspace inspect --task TASK_ID` |
| 回收可从 ChangeSet 重建的工作目录 | `workspace remove --task TASK_ID --confirm` |

任务停在创建会话或派发前时，可用 `task abandon-preparation TASK_ID` 显式退出。Runtime 核对隔离目录和派发记录后才释放 Worker。恢复副本处于只读隔离，可以查任务和产物，也可查证 App Server 历史。原状态目录、工作目录、App Server 历史和登录凭据由各自的保留策略管理。

`[runtime]` 中的 `min_settlement_free_bytes` 默认为 256 MiB。低于阈值的任务保持排队并显示 `disk_pressure`。取消和结算继续推进。部署时为可能持续增长的在途数据配置卷或系统配额，给结算留出空间。

回收前停止外部编辑，确认任务已经结算。Runtime 将当前目录与已登记 ChangeSet 核对，只有匹配才会移除受管 worktree。任务、原轮次和已登记产物仍可查询，ChangeSet 可继续作为下游输入。

### 交接真实仓库中的代码改动

使用驻留 Runtime。给项目下的 Writer 增加 `writer = true` 和 `writer_paths = ["src", "tests"]`。路径按目录组件匹配，任务的 `write_paths` 列出本次允许修改的文件。例如在原有 Task Spec 上增加：

```json
{
  "mode": "repo_change",
  "writer": true,
  "write_paths": ["src/output.rs", "tests/output.rs"],
  "context_paths": ["src/lib.rs"]
}
```

两类路径各最多 32 项，使用 Git 仓库相对路径。上下文总量上限为 64 KiB，补丁上限为 1 MiB。Writer 在专属 worktree 内通过 `apply_patch` 修改普通文本文件。沙箱约束可写目录，文件清单用于审批和结算。清单外修改会保留现场，并在任务中标明阻塞原因。

完成后，`task artifacts` 返回 `change_set` 补丁及 `change_set_manifest` 清单。审查任务用 `"mode": "repo_review"`，通过 `input_changeset` 指向补丁 ID，完成后登记与该版本绑定的 `review`。修复任务用 `repo_change`，同时传入相同的 `input_changeset`、`review` 产物 ID 和本轮允许的文件。修复从已物化的上游版本开始，输出对原始 Git 基线的累计补丁。

### 停派与接入验收

按项目暂停已经登记的 Worker 时，在途任务继续受控运行。解除暂停后，调度器继续检查容量和其他占用条件。

```sh
agent-cluster --state "$cluster_demo_dir/state" worker pause writer --project demo --reason '核对任务范围'
agent-cluster --state "$cluster_demo_dir/state" worker resume writer --project demo --reason '范围已确认'
```

接入时运行预检。命令返回 JSON，检查失败时也会保留对应检查项和原因。

```sh
agent-cluster --state "$cluster_demo_dir/state" runtime check --config runtime.toml --project demo
just verify
just verify-live
```

默认验收检查格式、运行 Clippy、单测和集成测试。真实验收需要已登录的 Codex CLI，会启动本机独立 App Server 和 Runtime，在临时目录中跑仓库交接与 RSI 场景。报告包含预检、版本、Task、Turn、Artifact ID，以及沙箱和离线审批的观测结果。审批矩阵仍有待核实时，报告的 `release_ready` 为 `false`。

## 日常开发

安装 `just` 后，在仓库根目录运行 `just` 查看可用命令。

| 命令 | 用途 |
| --- | --- |
| `just build` | 构建 CLI 和示例 |
| `just check` | 快速检查所有构建目标 |
| `just fmt` | 格式化 Rust 代码 |
| `just lint` | 运行 Clippy，警告视为错误 |
| `just test-unit` | 运行纯逻辑测试，例如 Writer 停写证据判断和 RSI 评测规则 |
| `just test-integration` | 运行真实 SQLite、Git 和 CLI 集成测试，Codex 协议使用本地 mock |
| `just test-e2e` | 单独运行少量真实场景，使用本机 Codex App Server 和已登录账号 |
| `just test` | 运行单测与集成测试 |
| `just verify` | 检查格式、运行 Clippy 和默认测试 |
| `just verify-live` | 完成默认验收后运行真实 Codex App Server 测试 |

## Rust 代码结构

```text
src/
├── main.rs           程序入口
├── cli.rs            CLI 参数、命令分发和输出
├── config.rs         项目配置与派发授权
├── runtime.rs        任务受理和首次派发
├── runtime/
│   ├── supervisor.rs 驻留调度和 Worker 占用
│   ├── task.rs       任务模式、输出约束和工作区准备
│   ├── turn.rs       处理轮次事件、审批和控制请求
│   ├── recovery.rs   核对历史并恢复原轮次
│   ├── repository.rs 构造仓库变更和审查产物
│   └── settlement.rs 校验终态并提交结果
├── contracts.rs      任务输入和可应用的文件修改
├── codex/
│   ├── mod.rs        创建 Thread 和启动 Turn
│   ├── recovery.rs   订阅原轮次并读取历史
│   ├── turn.rs       解码轮次事件并收集终态证据
│   └── rpc.rs        Unix socket、WebSocket 和 JSON-RPC 请求对应
├── store/
│   ├── mod.rs        SQLite 连接和执行锁
│   ├── schema.sql    持久化表与约束
│   ├── queue.rs      提交防重与领取
│   ├── queries.rs    项目查询和游标分页
│   ├── tasks.rs      任务记录和状态转换
│   └── artifacts.rs  产物写入、索引和内容校验
└── workspace.rs      Git worktree 和受限文件修改

examples/cli_rsi/
├── main.rs           两轮流程和接续记录
├── evaluation.rs     读取产物、评测和登记报告
├── parallel.rs       并行分工与失败项重试
└── fixture.rs        示例仓库和可信 CLI
```

任务完成时，任务状态与产物索引在同一个 SQLite 事务里提交。RSI 示例通过公开 CLI 运行和评测任务。

## 历史版本说明

以下内容记录此前的 Python 与 Herdr 版本。

Agent Cluster 是一个运行在前台的轻量 Leader Runtime。它让人类只与一个 Leader Codex 交互，由 Leader 通过 Herdr 创建和观察 Worker pane、下发结构化任务、收集证据、追问并综合结果。

它不是通用 Agent Orchestrator，也不重复实现终端管理和消息总线：

- **Herdr** 负责 pane、进程、终端观察和生命周期事件；
- **Agent Cluster** 负责任务/报告契约、Leader 决策边界、本地 inbox、运行恢复和安全清理；
- **Codex Worker** 负责有边界的探索、实现、Review 或实验。

## 项目能力

- 通过 Herdr Unix Socket 的 NDJSON API 创建 pane、启动 Codex、发送 prompt、读取输出和关闭 pane；
- 通过 `events.subscribe` 长连接接收状态通知，断线后重连，并用最新 `agent.list` 状态恢复运行状态；
- 使用 Leader Profile 定义行动宪章、允许的 Task Profile、决策权和消息确认策略；
- 使用 Task Profile 的 JSON Schema 校验任务输入，以固定 Markdown 章节约束 Worker 报告；
- 使用 `markdown-it-py` 按 CommonMark 解析报告，再用 JSON Schema 生成和校验结构化 JSON；
- 使用 folder + JSON 保存任务、Worker、prompt、报告和 inbox，不依赖数据库或后台 daemon；
- 原子写入、每个 run 的文件锁、Profile 快照和摘要保证状态可审计、可恢复；
- 只关闭本次 run 明确拥有的 pane，并在关闭前保存最终状态和 transcript。

> 当前验证过的 Herdr 0.9.1（protocol 22）没有 Worker result/inbox API。这里的 subscription 只是“状态可能变化”的通知信号；Runtime 收到信号后调用 `agent.list` / `agent.get` / `agent.read` 获取信息，再写入 Agent Cluster 自己的结构化 inbox。

## 使用场景

适合：

- 并行调查互不依赖的代码路径或技术假设；
- 单个 Worker 实现、另一个 Worker 独立 Review；
- 用小规模实验区分两个竞争假设；
- 需要保留任务契约、证据、报告和清理记录的本地 Agent 工作流。

不适合：

- 一个 Agent 很快就能完成的简单任务；
- 让多个 Writer 同时修改同一 checkout；
- 自动决定产品方向、原则冲突或不可逆操作；
- 自动 commit、merge、publish、deploy 或删除 Git worktree。

## 环境要求与安装

- macOS；
- Python 3.11+；
- `uv`；
- Herdr API protocol 19–22；当前实测版本为 Herdr 0.9.1（protocol 22）；
- 在包含 `HERDR_ENV=1`、`HERDR_PANE_ID` 的 Herdr Leader pane 中运行；
- Herdr 支持的交互式 Agent，目前默认是 `codex`。

创建 run 时会读取 `herdr api schema --json`，并校验 protocol、schema version、Runtime 使用的 API 方法，以及 `pane.closed`、`pane.exited`、`pane.agent_status_changed` 订阅类型。版本号接近不等于兼容；缺少所需 API surface 时会拒绝创建 run。

开发环境：

```bash
uv sync
uv run agent-cluster profile validate
uv run pytest -q
```

让 `herdr-leader` skill 可直接调用 CLI：

```bash
uv tool install .
agent-cluster --help
```

如果没有安装为 tool，可将下文的 `agent-cluster` 替换为 `uv run agent-cluster`。

## 快速开始

### 1. 定义 Leader 行动宪章

创建 `charter.json`：

```json
{
  "outcome": "确认认证失败如何跨越 API 边界，并给出最小修改建议",
  "non_goals": ["不修改代码", "不决定公共 API 方向"],
  "principles": ["源代码证据优先", "最小充分改变"],
  "invariants": ["Worker 只读当前 checkout"],
  "decision_rights": {
    "leader_can": ["运行本地只读检查", "追问缺失证据"],
    "human_must_decide": ["改变公共接口", "接受长期兼容成本"]
  },
  "success": ["结论包含路径和符号", "明确区分事实与推断"],
  "stop_conditions": ["关键行为取决于未定义的产品选择"],
  "cleanup": {
    "worker_panes": "close_after_test",
    "temporary_outputs": "捕获证据后删除",
    "worktrees": "未经批准不得删除"
  }
}
```

### 2. 创建 run

`--cleanup-policy` 必须与 charter 中的 `cleanup.worker_panes` 一致：

```bash
agent-cluster run create \
  --leader-profile software-delivery@1.0.0 \
  --charter charter.json \
  --workspace "$PWD" \
  --cleanup-policy close_after_test
```

记录输出中的 `run_id`。

### 3. 定义并派发任务

创建 `explore-task.json`：

```json
{
  "role": "只读代码探索者",
  "goal": "追踪认证错误从内部模块到 HTTP 响应的完整路径",
  "scope": ["src/auth", "src/api", "相关测试"],
  "forbidden": ["不得修改文件", "不得基于猜测描述行为"],
  "inputs": ["当前 checkout", "现有认证测试"],
  "context": "Leader 正在判断是否需要兼容层",
  "deliverable": "包含文件、符号和控制流的证据报告",
  "acceptance": ["引用源码位置", "区分已验证事实、推断和未知项"],
  "stop_and_report": ["需要人类决定公共 API 语义"]
}
```

派发 Worker：

```bash
agent-cluster task dispatch <run-id> \
  --task-profile explore@1.0.0 \
  --spec explore-task.json \
  --name auth-trace \
  --direction right
```

可以先派发多个互相独立的只读任务，再统一监听，从而真正并行。

### 4. 等待、检查和追问

```bash
agent-cluster run watch <run-id> --timeout 300
agent-cluster run show <run-id>
agent-cluster task show <run-id> <task-id>
agent-cluster inbox list <run-id>
```

报告缺少证据时，向原 Worker 发送窄范围追问：

```bash
agent-cluster task follow-up <run-id> <task-id> \
  --text "Evidence 缺少文件和符号位置；只补充这部分，不扩大范围。"
agent-cluster run watch <run-id> --timeout 180
```

Leader 综合结果后确认 inbox 消息：

```bash
agent-cluster inbox ack <run-id> <message-id> \
  --resolution "已纳入最终结论"
```

### 5. 测试后置清理

```bash
agent-cluster run cleanup <run-id>
```

清理会先把最终 Agent 状态和 transcript 保存到 `logs/`，再关闭 ownership ledger 中的 pane：

| 策略 | 行为 |
| --- | --- |
| `close_after_test` | 执行 cleanup 时无论成功、失败或超时都关闭，适合探针、实验和临时 Reviewer |
| `close_on_success` | 执行 cleanup 时只关闭成功任务，失败任务保留以便接管 |
| `retain_for_takeover` | 默认保留；只有明确执行 `run cleanup --force` 才关闭 |

Runtime 不会根据 pane 位置、cwd 或相似名称猜测所有权，也不会关闭 Leader 或预先存在的 pane。

## 内置 Profile

Leader Profile `software-delivery@1.0.0` 当前允许：

| Task Profile | 典型用途 | 核心报告内容 |
| --- | --- | --- |
| `explore@1.0.0` | 只读代码/文档调查 | 结论、证据、验证、未知项 |
| `implement@1.0.0` | 单 Writer 的边界明确修改 | 摘要、变更、验证、风险 |
| `review@1.0.0` | 独立审查 diff 或实现 | Findings、验证、残余风险 |
| `experiment@1.0.0` | 区分竞争假设的小实验 | 方法、观察、解释、风险 |

例如 `explore` Worker 必须返回按顺序排列的二级标题：

```markdown
## Conclusion
## Evidence
## Validation
## Unknowns
## Recommended next step
## Decision needed
## Artifacts
```

不适用的章节写 `None`，不能省略。代码 fence 或任意特殊字符不是通信协议；真正的协议是版本化 Profile、JSON Schema、稳定消息 envelope 和有序 Markdown 章节。

## 状态与 inbox

默认状态目录为 `$XDG_STATE_HOME/agent-cluster`，未设置时使用 `~/.local/state/agent-cluster`：

```text
runs/<run-id>/
├── run.json                  # run 状态、Herdr 兼容信息、清理策略
├── charter.json              # Leader 行动宪章
├── protocol/                 # Leader/Task Profile 快照和摘要
├── tasks/*.json              # 结构化任务状态
├── workers/*.json            # pane 所有权和 Worker 生命周期
├── prompts/*.md              # 初始及 follow-up prompt
├── reports/*.{md,json}       # Markdown 候选报告和规范化 JSON
├── inbox/{pending,processed} # 稳定消息 envelope
├── events/herdr.jsonl        # 原始 subscription 事件
└── logs/*                    # 清理前状态与 transcript
```

目录权限为 `0700`，文件为 `0600`；JSON 使用临时文件、`fsync` 和原子替换；事件采用 append-only JSONL。每个 run 使用非阻塞文件锁，避免两个前台进程同时修改同一状态。

`worker_started`、`worker_working` 等纯生命周期消息可以按 Leader Profile 自动归档；`result_ready` 等结果消息等待 Leader 综合后确认；`human_decision_required` 必须显式确认，不能被自动 ack。

## 扩展 Profile

Profile 全部是声明式 JSON，不加载 Python hook：

- Leader Profile：引用 charter schema，并声明允许的 Task Profile、决策权和 inbox 确认策略；
- Task Profile：引用 task/report schema，并声明 prompt 字段和有序报告章节。

自定义 Profile 可放在：

```text
$XDG_CONFIG_HOME/agent-cluster/profiles/
└── tasks/security-audit/1.0.0/
    ├── profile.json
    ├── task.schema.json
    └── report.schema.json
```

也可以通过 `--profile-dir <path>` 临时加载。所有来源中的 `kind + id + version` 必须唯一；Leader 引用的 Task Profile 必须存在。运行时会保存 Profile 内容摘要和完整快照，之后修改本地 Profile 不会静默改变既有 run 的协议。

```bash
agent-cluster profile list
agent-cluster profile show task explore@1.0.0
agent-cluster profile validate
agent-cluster contract render-task --profile explore@1.0.0 --spec explore-task.json
agent-cluster contract validate-report --profile explore@1.0.0 --file report.md
```

## 开发与验证

```bash
uv sync                         # 按 uv.lock 安装依赖
uv run pytest -q                # 单元与兼容测试
uv run agent-cluster profile validate
uv build                        # 构建 sdist 和 wheel
git diff --check                # 检查空白问题
```

Herdr 协议测试使用本地 Unix Socket fake；真实集成测试应只在 Herdr pane 中运行，并把关闭测试 Worker 作为成功、失败和超时路径共同的后置条件。

## 当前边界

当前版本仅支持 macOS 前台运行，没有 daemon、SQLite、HTTP 服务、Windows 支持、自由的 Worker 间聊天或可执行 Profile hook。它不会自动删除 worktree，也不会自动 commit、merge、publish 或 deploy。这些边界用于保留人的决策权并避免把一个本地 Leader 工作协议扩张成新的通用 Orchestrator。

面向长期运行、大量 Worker、持久化 Project 和故障恢复的新 Runtime 设计见 [design/index.md](design/index.md)。该目录描述目标架构，不代表当前 Python 实现已经具备这些能力。
