# Agent Cluster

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
