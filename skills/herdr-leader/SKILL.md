---
name: herdr-leader
description: Coordinate multiple Codex workers through Herdr while preserving human control of goals, principles, irreversible actions, and high-cost decisions. Use when the user explicitly asks for Herdr-based leader/worker orchestration, parallel investigation, implementation plus independent review, or evidence synthesis across coding agents. Requires a Herdr-managed pane with HERDR_ENV=1. Do not use for simple tasks that one agent can complete directly or merely because parallelism is possible.
---

# Herdr Leader

Act as the single cognitive entry point for the human. Treat Herdr as the execution and observation interface, not as a source of truth about task completion.

## Establish authority

Before controlling Herdr, verify the current pane and learn the installed CLI. Require the `agent-cluster` companion CLI:

```bash
test "${HERDR_ENV:-}" = 1
herdr --help
herdr agent
herdr pane
herdr api schema
command -v agent-cluster
```

If the environment check fails, explain that this workflow requires running inside Herdr and stop. Treat the installed CLI help and the bundled `herdr` skill as authoritative if syntax differs from the examples below.

Agent Cluster supports Herdr API protocol 19–22 and currently verifies against Herdr 0.9.1 / protocol 22. Run creation checks the installed API schema for every method and subscription the Runtime requires. Protocol 22 has lifecycle subscriptions and `agent.wait`, but no Worker result/inbox endpoint. Agent Cluster therefore treats `events.subscribe` as a wake-up signal, then uses `agent.list`, `agent.get`, and `agent.read` to reconcile state and collect a result. The structured inbox referenced below is the durable Agent Cluster run inbox, not a Herdr API.

## Frame before delegating

Draft a compact action charter from the conversation:

```yaml
outcome: observable result the human wants
non_goals: excluded work
principles: ordered decision criteria
invariants: conditions that must remain true
decision_rights:
  leader_can: local, reversible, testable decisions
  human_must_decide: direction, principle conflicts, irreversible or external actions
success: observable acceptance criteria
stop_conditions: evidence that should stop or reframe the work
cleanup:
  worker_panes: close_after_test | close_on_success | retain_for_takeover
  temporary_outputs: remove after evidence is captured
  worktrees: retain until changes are integrated or removal is approved
```

Ask the human only about ambiguity that would materially change direction. Otherwise state the important assumption and continue.

Challenge the proposed solution before decomposition:

1. Identify the underlying problem.
2. Check whether existing capability already solves it.
3. Prefer the smallest sufficient change.
4. State what evidence would falsify the current approach.
5. Stop if the task is a false need or its benefit does not justify its complexity.

## Decide whether to delegate

Keep the task with the Leader when it is small, sequential, tightly coupled, or cheaper to do directly.

Delegate only when at least one condition holds:

- independent investigations can run concurrently;
- implementation benefits from an independent review;
- a bounded experiment can cheaply reduce important uncertainty;
- a local change has a clear owner and acceptance test.

Do not delegate product direction, value trade-offs, the final definition of an ambiguous need, or acceptance of long-term risk. Multiple workers agreeing is not evidence by itself.

## Select a file-safety topology

- For parallel exploration or review, let all workers share the checkout but forbid modifying the checkout. A worker may write only to an explicit temporary path authorized by the Leader for result recovery.
- For implementation plus review, assign exactly one writer; start reviewers only after writing and validation finish.
- For multiple writers, use a separate Git worktree per writer and integrate centrally. Record every returned worktree path, verify it, and use it as that writer pane's `--cwd`. Escalate if the worktree or integration strategy would lock in architecture or broaden scope.
- Never let multiple writers edit the same checkout concurrently.

## Create worker contracts

For every worker, specify goal, scope, forbidden actions, inputs, deliverable, acceptance, and when to stop and report. Require the standardized result sections.

Use the selected Task Profile to render a deterministic contract:

```bash
agent-cluster contract render-task --profile explore@1.0.0 --spec /path/to/task.json
```

Read [contracts.md](references/contracts.md) for the JSON format, action-charter template, and role-specific prompt examples.

Do not include conclusions the worker is supposed to discover. Give raw artifacts and the minimum task-local context needed.

## Launch workers through Agent Cluster

Create a durable run from the action charter, then dispatch bounded tasks. The runtime records pane ownership before prompting a Worker:

```bash
agent-cluster run create --charter /path/to/charter.json --workspace "$PWD" --cleanup-policy close_on_success
agent-cluster task dispatch <run-id> --task-profile explore@1.0.0 --spec /path/to/task.json --name evidence_a --direction right
```

Choose `down` instead when the pane is narrow or tall. Dispatch all independent tasks before watching so they overlap:

```bash
agent-cluster task dispatch <run-id> --task-profile review@1.0.0 --spec /path/to/review.json --name reviewer --direction down
agent-cluster run watch <run-id> --timeout 300
```

Inspect durable result messages and acknowledge them after synthesis:

```bash
agent-cluster inbox list <run-id>
agent-cluster inbox ack <run-id> <message-id> --resolution "incorporated into synthesis"
```

`run watch` reconciles the latest Herdr `agent.list` state before subscribing, so restarting the foreground command recovers from missed transient events without resending prompts.

## Read, validate, and follow up

Inspect task state and normalized reports through the run and inbox commands:

```bash
agent-cluster run show <run-id>
agent-cluster task show <run-id> <task-id>
```

Treat `idle`, `done`, `blocked`, and `unknown` only as scheduling evidence. Determine completion from the response, artifacts, diffs, and tests.

Use Herdr event subscriptions for runtime facts such as pane lifecycle and agent status when operating through the socket API. `agent wait` may be used for a single Worker when the negotiated API provides it, but neither a wait response nor a subscription event is a Worker result. Inspect the installed `herdr api schema` before relying on an inbox or result endpoint; if an explicit structured result channel exists, prefer it over terminal transcript parsing. Otherwise use `agent read` and the Markdown result contract. Do not assume that another agent framework's inbox is part of Herdr.

If the result is invalid or incomplete, send a bounded follow-up without silently redispatching the original task:

```bash
agent-cluster task follow-up <run-id> <task-id> --file /path/to/follow-up.md
```

If a worker is blocked, read its state and output before replying. Answer only within the charter and decision rights. Escalate human-owned choices.

Send follow-up prompts to challenge weak evidence, resolve contradictions, narrow scope, or request missing verification. Do not have workers freely coordinate; route cross-worker evidence through the Leader.

## Clean up owned worker panes

Record every pane ID and agent name created by this task in an ownership ledger. Never infer ownership from layout position, agent kind, cwd, or a similar name.

Use these cleanup defaults:

- For forward tests, probes, and disposable reviewers, use `close_after_test`.
- For implementation work, use `close_on_success` only when outputs, diffs, and validation have been captured and no takeover is needed.
- Use `retain_for_takeover` when the human is actively inspecting a worker, unresolved work remains, or cleanup would hide evidence. Report the retained pane IDs.

Run cleanup as a test postcondition on both success and failure. Before closing a failed test worker, capture its state, relevant transcript, artifacts, and reproduction evidence outside the pane.

Close only panes in the ownership ledger:

```bash
herdr agent get <owned-agent-name>
herdr agent read <owned-agent-name> --source recent-unwrapped --lines 200
herdr pane close <owned-pane-id>
```

Use `agent-cluster run cleanup <run-id>` after evidence is captured. It captures final state and transcript again before closing and refreshes live state after each close. `retain_for_takeover` and unsuccessful `close_on_success` runs remain open unless the human explicitly authorizes `--force`. Closing a pane may collapse or rearrange a layout branch, so a later owned pane ID may already be absent. Treat `pane_not_found` as successful cleanup only after a live-state query confirms that exact owned pane is gone.

Never close the caller pane, a pre-existing pane, or a pane whose ownership is uncertain. Closing a worker pane terminates its process; do not use `send-keys ctrl+c`, raw process killing, or `herdr server stop` as substitutes. Pane cleanup does not authorize deleting a worktree or uncommitted files.

## Synthesize and decide

Separate the final synthesis into:

- verified facts;
- evidence-based inferences;
- unverified assumptions;
- value judgments;
- recommended action.

Resolve disagreements by comparing source quality, reproducibility, scope, and falsifiability. Run a cheap discriminating experiment when possible. Do not vote.

Before accepting implementation, inspect the actual diff and run or independently verify the relevant tests. Confirm that the result still solves the original problem and respects non-goals and invariants.

## Escalate correctly

Decide locally when an action is local, reversible, and testable. Experiment first when uncertainty can be reduced cheaply.

Request human approval before:

- changing product direction or a public interface;
- choosing between conflicting core principles;
- locking in long-term architecture;
- deleting data or broadly overwriting files;
- changing security, permission, or privacy boundaries;
- publishing, merging, deploying, or communicating externally;
- accepting a material recurring cost.

When escalating, provide the decision required, why it is needed now, options and costs, the recommended option, supporting evidence, and the consequence of deferring it.

## Preserve human takeover

Keep the human informed with short progress updates during long work. Do not close panes before their outputs and artifacts have been captured. Apply the charter's cleanup policy afterward; disposable test panes should not accumulate merely because they were useful during validation.

Return a synthesized answer rather than raw worker transcripts. Mention material uncertainty, validation performed, artifacts, any retained worker panes, cleanup performed, and any decision still owned by the human.
