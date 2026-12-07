# 架构图绘图提示词

提示词用于以内置 ImageGen 绘制目标架构。设计依据见 [系统总览](index.md) 和 [Runtime 架构](06-runtime-architecture.md)。

## 系统总览

```text
Use case: infographic-diagram. Generate a polished, wide landscape Chinese software architecture figure for design documentation. Exact title “Agent Cluster 系统架构”, small subtitle “目标架构”. Clean white canvas, navy text, teal application boxes, warm-neutral storage boxes, purple independent backend, crisp uniform orthogonal arrows and large highly legible Chinese sans-serif. Main row, left to right: box “CLI / Leader / 上层流程”; teal process box “Rust / Tokio Runtime” with lines “任务调度与控制” and “恢复、结算与查询”; purple separate process boundary “独立 Codex App Server”. Two-way arrow client ↔ Runtime labeled “命令与查询”. Two-way arrow Runtime ↔ App Server labeled “Unix socket · JSON-RPC”. Inside the App Server boundary show two parallel native threads, “Worker A · thread” and “Worker B · thread”, and a smaller “原生 Subagent” child linked only from the first thread. In a separate tier below the Runtime show exactly three data cards reached by three separate branches from the Runtime: “SQLite WAL” with “任务状态、动作和证据引用”; “Git / Worktree” with “隔离工作目录”; “Artifact Store” with “结果、证据与 ChangeSet”. No other wiring to these cards. Use generous spacing and tasteful precise typography. Prioritize accurate text and arrow endpoints over ornament. No illustrations, brand logos, icons, or extraneous labels.
```

## Runtime 内部模块交互

[最终图](../architecture-components-v2.png)

### 初稿生成

```text
Use case: infographic-diagram. Create a polished wide landscape Chinese engineering diagram matching a white canvas, navy text, teal Runtime boxes, warm-neutral persistence boxes, purple Codex boxes. Exact title “Runtime 内部模块交互”, smaller subtitle “目标架构”. Use very legible large Chinese sans-serif, crisp arrows with visible heads, plenty of whitespace, diagram first. Use separate flow strips to prevent crossing; repeated boxes across strips represent the same module. Layout three stacked horizontal bands. First band “命令与唤醒”: solid chain “CLI / 上层” → “任务状态与命令” → “SQLite WAL” → “任务推进循环”. Put “短事务” on the write link, “读取最新状态” on the database-to-loop link. Add just one distinct dashed arc directly from “任务状态与命令” to “任务推进循环”, labeled “提交后唤醒 · Task ID”. Under the loop show “启动与周期扫描” as its fallback input. Second band “推进与执行”: one “任务推进循环” box fans out into three boxes “调度”, “轮次执行与恢复”, “结算”. Beneath each show exactly its handoff as short local text, respectively “条件认领额度与占用”, “提交原生观察”, “提交终态与产物引用”. To the right of this fan show a small explicit horizontal chain “轮次执行与恢复” ↔ “Codex 适配器” ↔ “独立 App Server”, labeled “控制与观察” on one link and “JSON-RPC” on the other. Third band “结算与查询”: first independent flow “结算” → “有界后台文件作业” → “Git / Worktree · Artifact Store”; label first link “捕获与落盘”. Second independent flow “只读查询” → “SQLite 与 Artifact 引用”. Footer with exactly “原生额度按停止证据归还” and “领域占用随 Task 结算释放”. Preserve the specified arrow directions and dashed versus solid distinction, and leave lanes I/O and query visually independent. No extra arrows, footer prose, stickers, branding, or tiny technical copy.
```

### 增补状态回写

以初稿为编辑输入。

```text
Use case: infographic-diagram. Edit this Runtime architecture diagram as a precise documentation revision. Preserve the original three bands and their existing readable Chinese text, connections, directions, and the project color palette. Add ONE new independent horizontal strip between “推进与执行” and “结算与查询”; expand canvas height slightly and add comfortable outer margins. Title the new strip “状态回写”. In this strip put a column of three small teal boxes: “调度 · 条件认领”, “轮次执行 · 原生观察”, “结算 · 终态与产物引用”. Run one short arrow from each box into a single merged junction followed by an arrow to “任务状态与命令” and one more arrow from that box to “SQLite WAL”. This shows all three operations use the same write entry. These are the only new arrows. Use large crisp Chinese sans-serif type. Keep the first band's dashed “提交后唤醒 · Task ID” arrow pointing from “任务状态与命令” into “任务推进循环”, preserve the “启动与周期扫描” fallback, and keep the last row's “只读查询” arrow towards its data sources. Preserve the footer and title verbatim. White background.
```
