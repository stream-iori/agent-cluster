from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

from .contracts import ContractError, parse_report, render_task
from .herdr import HerdrClient, HerdrError
from .profiles import ProfileError, ProfileRegistry
from .runtime import LeaderRuntime
from .store import StateStore, StoreError, read_json


def _json_file(path: str) -> dict[str, Any]:
    if path == "-":
        value = json.load(sys.stdin)
    else:
        value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object: {path}")
    return value


def _print(value: Any) -> None:
    print(json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True))


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="agent-cluster", description="Extensible Herdr leader runtime")
    parser.add_argument("--state-dir", type=Path)
    parser.add_argument("--socket", type=Path)
    parser.add_argument("--profile-dir", type=Path, action="append", default=[])
    groups = parser.add_subparsers(dest="group", required=True)

    profile = groups.add_parser("profile")
    profile_commands = profile.add_subparsers(dest="command", required=True)
    profile_list = profile_commands.add_parser("list")
    profile_list.add_argument("--kind", choices=("leader", "task"))
    profile_show = profile_commands.add_parser("show")
    profile_show.add_argument("kind", choices=("leader", "task"))
    profile_show.add_argument("reference")
    profile_commands.add_parser("validate")

    run = groups.add_parser("run")
    run_commands = run.add_subparsers(dest="command", required=True)
    run_create = run_commands.add_parser("create")
    run_create.add_argument("--leader-profile", default="software-delivery@1.0.0")
    run_create.add_argument("--charter", required=True)
    run_create.add_argument("--workspace", type=Path, default=Path.cwd())
    run_create.add_argument("--cleanup-policy", choices=("close_after_test", "close_on_success", "retain_for_takeover"), default="close_on_success")
    run_commands.add_parser("list")
    for command in ("show", "cleanup"):
        item = run_commands.add_parser(command)
        item.add_argument("run_id")
        if command == "cleanup":
            item.add_argument("--force", action="store_true")
    run_watch = run_commands.add_parser("watch")
    run_watch.add_argument("run_id")
    run_watch.add_argument("--timeout", type=float, default=300.0)

    task = groups.add_parser("task")
    task_commands = task.add_subparsers(dest="command", required=True)
    dispatch = task_commands.add_parser("dispatch")
    dispatch.add_argument("run_id")
    dispatch.add_argument("--task-profile", required=True)
    dispatch.add_argument("--spec", required=True)
    dispatch.add_argument("--name", required=True)
    dispatch.add_argument("--direction", choices=("right", "down"), default="right")
    dispatch.add_argument("--kind", default="codex")
    task_show = task_commands.add_parser("show")
    task_show.add_argument("run_id")
    task_show.add_argument("task_id")
    follow_up = task_commands.add_parser("follow-up")
    follow_up.add_argument("run_id")
    follow_up.add_argument("task_id")
    source = follow_up.add_mutually_exclusive_group(required=True)
    source.add_argument("--text")
    source.add_argument("--file", type=Path)

    inbox = groups.add_parser("inbox")
    inbox_commands = inbox.add_subparsers(dest="command", required=True)
    inbox_list = inbox_commands.add_parser("list")
    inbox_list.add_argument("run_id")
    inbox_list.add_argument("--processed", action="store_true")
    inbox_show = inbox_commands.add_parser("show")
    inbox_show.add_argument("run_id")
    inbox_show.add_argument("message_id")
    inbox_ack = inbox_commands.add_parser("ack")
    inbox_ack.add_argument("run_id")
    inbox_ack.add_argument("message_id")
    inbox_ack.add_argument("--resolution")

    contract = groups.add_parser("contract")
    contract_commands = contract.add_subparsers(dest="command", required=True)
    render = contract_commands.add_parser("render-task")
    render.add_argument("--profile", required=True)
    render.add_argument("--spec", required=True)
    validate = contract_commands.add_parser("validate-report")
    validate.add_argument("--profile", required=True)
    validate.add_argument("--file", required=True)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)
    try:
        profiles = ProfileRegistry(args.profile_dir).load()
        if args.group == "profile":
            return _profile_command(profiles, args)
        if args.group == "contract":
            return _contract_command(profiles, args)
        state = StateStore(args.state_dir)
        if args.group == "inbox":
            return _inbox_command(state, args)
        if args.group == "run" and args.command in {"list", "show"}:
            if args.command == "list":
                _print(state.list_runs())
            else:
                _print(LeaderRuntime(state=state, profiles=profiles, herdr=_client(args)).summary(state.open_run(args.run_id)))
            return 0
        runtime = LeaderRuntime(state=state, profiles=profiles, herdr=_client(args))
        if args.group == "run":
            return _run_command(runtime, state, args)
        if args.group == "task":
            return _task_command(runtime, state, args)
        parser.error("unhandled command")
    except (ContractError, HerdrError, ProfileError, StoreError, ValueError, OSError, json.JSONDecodeError) as error:
        print(json.dumps({"error": {"type": type(error).__name__, "message": str(error)}}, ensure_ascii=False), file=sys.stderr)
        return 1
    return 0


def _client(args: argparse.Namespace) -> HerdrClient:
    return HerdrClient(args.socket)


def _profile_command(profiles: ProfileRegistry, args: argparse.Namespace) -> int:
    if args.command == "list":
        _print([{"kind": item.kind, "ref": str(item.ref), "digest": item.digest, "description": item.manifest.get("description")} for item in profiles.all(args.kind)])
    elif args.command == "show":
        _print(profiles.get(args.kind, args.reference).snapshot())
    else:
        _print({"valid": True, "profiles": len(profiles.all())})
    return 0


def _contract_command(profiles: ProfileRegistry, args: argparse.Namespace) -> int:
    profile = profiles.get("task", args.profile)
    if args.command == "render-task":
        sys.stdout.write(render_task(profile, _json_file(args.spec)))
        return 0
    text = sys.stdin.read() if args.file == "-" else Path(args.file).read_text(encoding="utf-8")
    report, diagnostics = parse_report(profile, text)
    _print({"report": report, "validation": diagnostics})
    return 0 if diagnostics["valid"] else 1


def _run_command(runtime: LeaderRuntime, state: StateStore, args: argparse.Namespace) -> int:
    if args.command == "create":
        run = runtime.create_run(
            leader_profile=args.leader_profile,
            charter=_json_file(args.charter),
            workspace=args.workspace,
            cleanup_policy=args.cleanup_policy,
        )
        _print(run.run())
    elif args.command == "watch":
        _print(runtime.watch(state.open_run(args.run_id), args.timeout))
    elif args.command == "cleanup":
        _print(runtime.cleanup(state.open_run(args.run_id), force=args.force))
    else:
        raise ValueError(f"unsupported run command: {args.command}")
    return 0


def _task_command(runtime: LeaderRuntime, state: StateStore, args: argparse.Namespace) -> int:
    run = state.open_run(args.run_id)
    if args.command == "dispatch":
        _print(runtime.dispatch_task(run=run, task_profile=args.task_profile, spec=_json_file(args.spec), name=args.name, direction=args.direction, kind=args.kind))
    elif args.command == "show":
        _print(run.task(args.task_id))
    else:
        text = args.text if args.text is not None else args.file.read_text(encoding="utf-8")
        _print(runtime.follow_up(run, args.task_id, text))
    return 0


def _inbox_command(state: StateStore, args: argparse.Namespace) -> int:
    run = state.open_run(args.run_id)
    if args.command == "list":
        _print(run.messages(pending=not args.processed))
    elif args.command == "show":
        pending = run.path / "inbox/pending" / f"{args.message_id}.json"
        processed = run.path / "inbox/processed" / f"{args.message_id}.json"
        _print(read_json(pending if pending.exists() else processed))
    else:
        with run.lock():
            _print(run.ack_message(args.message_id, resolution=args.resolution, automatic=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
