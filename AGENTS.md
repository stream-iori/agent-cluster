# Repository Guidelines

## Project Structure & Module Organization

The installable Python package lives in `src/agent_cluster/`. Keep Herdr transport code in `herdr.py`, orchestration in `runtime.py`, durable state operations in `store.py`, Markdown contracts in `contracts.py`, and profile loading in `profiles.py`. Declarative Leader and Task Profiles belong under `src/agent_cluster/builtin_profiles/<kind>/<id>/<version>/` with their JSON Schemas.

Tests live in `tests/`. The `skills/herdr-leader/` directory contains the Codex skill, reference documentation, and a compatibility wrapper. `thinking.md` records the product rationale; `README.md` documents user-facing behavior.

## Build, Test, and Development Commands

- `uv sync`: create or update the locked development environment.
- `uv run agent-cluster profile validate`: validate every built-in and configured profile.
- `uv run pytest -q`: run the complete unit and compatibility test suite.
- `uv build`: build the source distribution and wheel, including bundled profile JSON files.
- `uv run agent-cluster --help`: inspect CLI groups and local usage.

Run Herdr integration tests only from a Herdr-managed pane with `HERDR_ENV=1`. Always close test-owned Worker panes afterward.

## Coding Style & Naming Conventions

Use Python 3.11+ with four-space indentation, type annotations, `pathlib.Path`, and small single-purpose functions. Use `snake_case` for functions and modules, `PascalCase` for classes, and stable lowercase profile IDs such as `software-delivery@1.0.0`. Keep profiles declarative; do not add executable profile hooks. No formatter or linter is currently enforced, so match surrounding code and run `git diff --check` before submission.

## Testing Guidelines

Tests use `pytest` and may be written with `unittest`. Name files `test_*.py` and methods `test_<behavior>`. Add focused tests for schema failures, state transitions, inbox acknowledgement, reconnect behavior, and cleanup safety. Mock the Unix socket for protocol tests; reserve live Herdr tests for final integration verification. Cleanup must run on success, failure, and timeout.

## Commit & Pull Request Guidelines

Prefer short, imperative Conventional Commit messages, for example `feat: add profile validation` or `fix: reconcile pending agent launch`. Keep commits scoped and include updated tests and documentation with behavioral changes.

Pull requests should explain the problem, design choice, compatibility impact, and validation performed. Link relevant issues when available. Include terminal output for CLI changes and screenshots only when pane layout or other visual behavior changes. Never commit runtime state, transcripts, `.venv`, credentials, or Herdr socket paths.

## Safety & Configuration

Treat `$XDG_STATE_HOME/agent-cluster` as private runtime data. Close only panes recorded as owned by the run. Do not delete worktrees, publish changes, or perform external actions as part of automatic cleanup.
