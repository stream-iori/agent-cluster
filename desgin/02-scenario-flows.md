# 场景动线

状态以[生命周期](04-lifecycles.md)为准，原生能力以[协议对齐](08-codex-app-server-contract.md)为准。

## 1. 正向动线

### 1.1 打开 Project 与实例化 Worker

读取并验证配置，在 SQLite 中登记 Project 和逻辑 Worker。配置删除 Worker 只更新 desired_enabled，保留已有归属和历史。Runtime 启动时先核对状态，由原有 Project 授权决定是否派发。

### 1.2 单 Task 执行与验收

```mermaid
sequenceDiagram
    actor Leader
    participant R as Rust Runtime
    participant DB as SQLite
    participant C as 独立 Codex App Server
    participant F as Artifact Store
    Leader->>R: task.submit
    R->>DB: Task 和输入版本
    R->>DB: assignment、Attempt、目录占用和意图
    R->>C: thread/start
    C-->>R: threadId
    R->>DB: 登记 thread 归属
    R->>F: 保存不可变 prompt
    R->>DB: Turn、dispatch 和 outbox
    R->>C: turn/start
    C-->>R: turnId 和轮次/工具事件
    R->>F: 捕获结果与版本证据
    R->>DB: 结果有效后 awaiting_review
    Leader->>R: task.accept 指定结果版本
    R->>DB: completed，静止确证后释放占用
    Note over DB,C: 保留会话历史、worktree 和证据
```

派发前校验实际生效的沙箱权限。创建响应结果不明时先核对 thread 归属。已验收且静止的任务可结束订阅并保留会话历史。

### 1.3 Writer 与 Review/修复

1. 根据 Task 输入 ChangeSet/base 创建独立 worktree。
2. 获取规范化路径的 write access，保存基线与物化记录。
3. 执行、捕获响应、确认静止点。
4. 保存不可变 ChangeSet、测试和 Result。
5. Review 绑定这个版本，在独立只读物化目录或其他稳定目标中审查。
6. 修复 Task 在自己的新 worktree 物化相同输入版本，输出新 ChangeSet。
7. 原目录与旧版本保留，不自动 commit/merge。

```mermaid
flowchart LR
    Implement[实现 Task A] --> WA[独立目录 A]
    WA --> C1[ChangeSet C1]
    C1 --> Review[Review Task 绑定 C1]
    Review --> Findings[C1 的问题清单]
    C1 --> WB[修复 Task B 的独立目录]
    Findings --> WB
    WB --> C2[ChangeSet C2]
    C2 --> Recheck[针对 C2 验证]
```

通过 ChangeSet 将未提交修改交给下一个独立 worktree。关键文件缺失、快照漂移、物化冲突都应暂停，不改用其他基线。

### 1.4 补话、追问与下一个 Task

| 前提 | 动作 |
| --- | --- |
| 当前轮次还在运行 | 人通过 `task.steer` 补话，指定预期 turn，不创建新轮次。 |
| 当前轮次已结算，Task 未验收且策略相同 | 记录授权。Writer 还须核实上一轮相关写入已静止，才通过 `task.follow_up` 在同一 thread 开新轮次。 |
| 未验收，显式选择新会话或环境 | 先结算旧 Attempt，建立新 Attempt 和新 thread。 |
| 原 Task 已验收 | 创建关联新 Task 和新 thread，显式引用旧结果、上下文或 ChangeSet。 |

## 2. 逆向动线

### 2.1 等待人类与接管当前会话

App Server 发起审批或询问。Runtime 记录请求，暂停相关 Worker 的新自动派发，显示待决定内容和当前会话。人处理仍有效的审批，也可查看历史、给正在运行的轮次补话、继续等待或请求取消。记录结束介入的选择，只解除本次 Hold。

### 2.2 取消 Writer

Runtime 先冻结派发并处理尚未开始的 outbox。已经开始的请求可能迟到，须先核对目标 thread、turn 和发送证据。已确认的活跃轮次通过 `turn/interrupt` 中断。终态事件和目录写入静止均已核实、最近证据已保存后，提交 canceled 并释放占用。worktree、历史及结果继续保留。

### 2.3 Project 完成与资源回收

Project 完成前展示未结算 Task，记录人对这些任务的明确决定。已保留的 worktree 只有在占用结算、路径确认且人授权后才回收。归档、删除目录和任务验收分别审计。

## 3. 异常与恢复

| 场景 | 行为 |
| --- | --- |
| 创建 thread 的响应丢失 | 暂停发送 prompt。能证明从未派发轮次且创建侧无未结算副作用时，按[准备阶段放弃条件](04-lifecycles.md#abandon-preparation)释放占用。 |
| 派发结果未知 | 按原 thread 查轮次、历史、动作和目录观察。没有充分证据时维持未知，排除迟到后才允许再次派发。 |
| Runtime 断线或重启 | 独立 App Server 继续运行已提交且可继续的轮次。Rust 重连后按已知 ID 接回在途轮次或补收已完成的结果，再恢复新派发。 |
| App Server 自己退出或重启 | 按历史核对原轮次。暂时无法确定停止或交付的执行继续占用，交给恢复流程。 |
| 从旧 SQLite 备份恢复 | 隔离旧待发送项和审批，先只读核对外部事实，再逐项开放派发。 |
| 出现外部输入 | 记录未知归属的原生输入、工具或轮次，冻结受影响的自动派发，等待人确认现场。 |
| 结果格式错误或证据不匹配 | 保存候选结果和理由，按授权追问。捕获期间工作目录变化时标记不稳定。 |
| 磁盘满或 Artifact 登记失败 | 冻结依赖该证据的新副作用，保留占用，展示受阻原因。恢复后按原动作对账。 |
| Worker unhealthy | 保留原 assignment 和工作证据。恢复时先核对原 Task 和 Hold。 |

新分配受活跃轮次、待结算占用和磁盘配额约束。容量不足期间暂停新派发，优先保留取消和结算的持久化空间。[容量设计](06-runtime-architecture.md)

## 4. 场景索引

| 场景 | 规则 |
| --- | --- |
| [S1](07-scenario-walkthroughs.md#s1) | 同一任务的追问与已验收后的追加 |
| [S2](07-scenario-walkthroughs.md#s2) | 未提交代码跨 worktree 交接 |
| [S3](07-scenario-walkthroughs.md#s3) | 人工介入、补话与审批 |
| [S4](07-scenario-walkthroughs.md#s4) | 发送、取消、完成的竞态 |
| [S5](07-scenario-walkthroughs.md#s5) | Runtime 重启时轮次续跑 |
| [S6](07-scenario-walkthroughs.md#s6) | 创建或派发归属不明 |
| [S7](07-scenario-walkthroughs.md#s7) | 结果无效、拒绝与继续执行 |
| [S8](07-scenario-walkthroughs.md#s8) | 活跃、待结算和保留容量 |
