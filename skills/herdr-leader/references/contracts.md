# Contracts

## Action charter

Use this compact template internally. Show it to the human when its assumptions or decision boundaries matter.

```yaml
outcome: ""
non_goals: []
principles: []
invariants: []
decision_rights:
  leader_can: []
  human_must_decide: []
success: []
stop_conditions: []
cleanup:
  worker_panes: "close_after_test"
  temporary_outputs: "remove after evidence is captured"
  worktrees: "retain until changes are integrated or removal is approved"
```

## Worker task JSON

`agent-cluster contract render-task --profile <task-profile>@<version> --spec <file>` accepts a JSON object. Each declarative Task Profile supplies its own JSON Schema, prompt fields, report sections, and report schema.

Required fields:

- `goal`: one bounded outcome;
- `scope`: files, modules, questions, or boundaries included;
- `forbidden`: mutations or decisions the worker must not make;
- `inputs`: source artifacts and known context;
- `deliverable`: expected output or artifact;
- `acceptance`: observable verification criteria;
- `stop_and_report`: conditions requiring the worker to stop and return evidence.

Optional fields:

- `role`: a short role label such as `read-only explorer`, `single writer`, or `reviewer`;
- `context`: facts needed to interpret the input, excluding the expected conclusion.

Example:

```json
{
  "role": "read-only explorer",
  "goal": "Determine how authentication errors cross the API boundary",
  "scope": ["src/api", "src/auth", "tests covering those modules"],
  "forbidden": ["Do not edit files", "Do not infer behavior without source evidence"],
  "inputs": ["Current checkout", "Issue statement supplied in the parent prompt"],
  "context": "The Leader is deciding whether a compatibility shim is needed.",
  "deliverable": "A source-backed control-flow map and the smallest relevant test surface",
  "acceptance": ["Cite file paths and symbols", "Distinguish observed behavior from inference"],
  "stop_and_report": ["Required behavior depends on an undocumented product choice", "Relevant source is absent"]
}
```

The rendered prompt requires the selected profile's exact ordered level-two result headings. Built-in profiles use:

- `explore@1.0.0`: Conclusion, Evidence, Validation, Unknowns, Recommended next step, Decision needed, Artifacts.
- `implement@1.0.0`: Summary, Changes, Validation, Risks, Decision needed, Artifacts.
- `review@1.0.0`: Conclusion, Findings, Validation, Residual risks, Decision needed, Artifacts.
- `experiment@1.0.0`: Conclusion, Method, Observations, Interpretation, Risks, Decision needed, Artifacts.

Write `None` when a section does not apply. Do not omit it.

Result validation parses Markdown with `markdown-it-py` in CommonMark mode. It accepts only the selected Task Profile's top-level ATX `##` headings, ignores headings inside fenced code blocks or block quotes, and rejects Setext headings, missing or duplicate sections, extra level-two sections, wrong order, and empty bodies. Code fences and arbitrary punctuation are not the transport protocol. When the transcript includes an echoed task template, Agent Cluster uses parsed heading boundaries to select the newest complete report candidate and removes known terminal presentation chrome before JSON normalization.

## Herdr transport boundary

Use Herdr subscriptions to observe runtime events such as pane lifecycle, matched output, layout updates, and agent status changes. These events help the Leader schedule work but do not contain the Worker's complete structured result.

Before reading a terminal transcript, inspect the installed `herdr api schema`. Prefer an explicit result or inbox endpoint if the installed Herdr version provides one. Otherwise read the pane transcript and validate the Markdown result. Do not assume that an inbox exposed by Codex, another agent runtime, or a future Herdr release exists in the current Herdr socket API.

## Role-specific prompt guidance

### Read-only explorer

Ask one falsifiable question. Bound the source areas. Forbid checkout modifications and external actions. Permit only an explicit Leader-provided temporary output path when transcript recovery may be needed. Require file paths, symbols, commands, or captured output as evidence.

### Single writer

State the exact checkout or verified worktree path, use that path as the pane's working directory, and list authorized files, invariants, and the test command. Forbid scope expansion, commits, pushes, merges, deployments, and destructive cleanup unless individually authorized.

### Reviewer

Give the raw diff or commit and acceptance criteria, not the writer's conclusion. Ask for actionable findings ordered by impact, then residual risk and missing tests. Forbid edits unless the Leader explicitly changes the role.

### Discriminating experiment

State the competing hypotheses, the smallest safe experiment, expected observable outcomes, cleanup boundary, and stop conditions. Do not ask for broad exploration when one measurement can distinguish the hypotheses.

## Follow-up prompts

Use narrow follow-ups such as:

- `Your Evidence section names behavior but no source location. Add file paths and symbols; do not broaden scope.`
- `Worker B found contradictory output in <artifact>. Reconcile only that contradiction and state which observation is reproducible.`
- `Validation is empty. Run the acceptance command if it is in scope; otherwise state the precise blocker.`
- `This requires a human-owned product choice. Stop implementation and return the options, costs, and evidence.`

## Forward-test teardown checklist

Apply this checklist after every forward test, whether it passes, fails, blocks, or times out:

1. Read the worker's final lifecycle state and transcript.
2. Capture the result, commands, exit codes, and any adversarial input needed to reproduce a failure.
3. Confirm the pane ID appears in the Leader's ownership ledger.
4. Close that exact pane with `herdr pane close <pane-id>`.
5. Refresh live pane and agent state before closing another owned pane.
6. Confirm the caller pane and all pre-existing panes remain live.
7. Report retained panes only when the cleanup policy intentionally keeps them for takeover.

Do not extend pane teardown into worktree deletion. A worktree may contain material changes and requires a separate cleanliness check and removal decision.
