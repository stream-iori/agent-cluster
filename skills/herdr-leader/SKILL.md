---
name: herdr-leader
description: Coordinate multiple Codex workers through Herdr while preserving human control of goals, principles, irreversible actions, and high-cost decisions. Use when the user explicitly asks for Herdr-based leader/worker orchestration, parallel investigation, implementation plus independent review, or evidence synthesis across coding agents. Requires a Herdr-managed pane with HERDR_ENV=1. Do not use for simple tasks that one agent can complete directly or merely because parallelism is possible.
---

# Herdr Leader

Act as the single cognitive entry point for the human. Treat Herdr as the execution and observation interface, not as a source of truth about task completion.

## Establish authority

Before controlling Herdr, verify the current pane and learn the installed CLI:

```bash
test "${HERDR_ENV:-}" = 1
herdr --help
herdr agent
herdr pane
herdr api schema
```

If the environment check fails, explain that this workflow requires running inside Herdr and stop. Treat the installed CLI help and the bundled `herdr` skill as authoritative if syntax differs from the examples below.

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

Use the deterministic helper when a contract is non-trivial. Run it through the skill's locked uv project so Markdown parsing dependencies remain reproducible:

```bash
uv run --project <skill-dir> --frozen python <skill-dir>/scripts/contracts.py render-task --spec /path/to/task.json
```

Read [contracts.md](references/contracts.md) for the JSON format, action-charter template, and role-specific prompt examples.

Do not include conclusions the worker is supposed to discover. Give raw artifacts and the minimum task-local context needed.

## Launch workers through Herdr

Inspect the current layout and preserve the caller's focus and working directory:

```bash
herdr pane layout --pane "$HERDR_PANE_ID"
herdr pane split --current --direction right --cwd "$PWD" --no-focus
```

Choose `down` instead when the pane is narrow or tall. Parse each returned pane ID from JSON. Create all required panes and start supported agents with unique task-oriented names:

```bash
herdr agent start evidence_a --kind codex --pane <pane-id>
```

Submit independent prompts with submission-linked waits running concurrently so work actually overlaps. Create a temporary run directory for wait results, launch every submission, and then join every CLI process:

```bash
leader_run_dir="$(mktemp -d)"
herdr agent prompt evidence_a "$(uv run --project <skill-dir> --frozen python <skill-dir>/scripts/contracts.py render-task --spec /tmp/evidence-a.json)" --wait --timeout 120000 >"$leader_run_dir/evidence_a.wait.json" &
leader_pid_a=$!
herdr agent prompt evidence_b "$(uv run --project <skill-dir> --frozen python <skill-dir>/scripts/contracts.py render-task --spec /tmp/evidence-b.json)" --wait --timeout 120000 >"$leader_run_dir/evidence_b.wait.json" &
leader_pid_b=$!
wait "$leader_pid_a"
leader_status_a=$?
wait "$leader_pid_b"
leader_status_b=$?
```

Inspect every exit status and wait-result file before reading workers. Do not use `prompt --wait` serially for independent workers, and do not pair fire-and-forget prompts with standalone waits because a standalone wait is not linked to a particular submission. For one worker, a foreground `prompt --wait` is acceptable.

## Read, validate, and follow up

After each wait, inspect lifecycle state and read the transcript:

```bash
herdr agent get evidence_a
herdr agent read evidence_a --source recent-unwrapped --lines 160
```

Treat `idle`, `done`, `blocked`, and `unknown` only as scheduling evidence. Determine completion from the response, artifacts, diffs, and tests.

Use Herdr event subscriptions for runtime facts such as pane lifecycle, output matches, layout changes, and agent status when operating through the socket API. Do not treat a subscription event as a Worker result. Inspect the installed `herdr api schema` before relying on an inbox or result endpoint; if an explicit structured result channel exists, prefer it over terminal transcript parsing. Otherwise use `agent read` and the Markdown result contract. Do not assume that another agent framework's inbox is part of Herdr.

If the full result is not recoverable from the terminal, create or select a temporary path outside the checkout, authorize that exact path, and ask the worker to write the complete result there and reply only with the path. Do not override a filesystem-wide no-write contract. Validate a saved result with:

```bash
uv run --project <skill-dir> --frozen python <skill-dir>/scripts/contracts.py validate-result --file /path/to/result.md --json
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

After every close, refresh `herdr pane layout`, `herdr pane list`, and the remaining ownership ledger before issuing another close. Closing a pane may collapse or rearrange a layout branch, so a later owned pane ID may already be absent. Treat `pane_not_found` as successful cleanup only after a live-state query confirms that exact owned pane is gone.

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
