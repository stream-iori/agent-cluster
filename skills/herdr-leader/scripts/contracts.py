#!/usr/bin/env python3
"""Compatibility wrapper for the agent-cluster contract engine."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, TextIO

from agent_cluster.contracts import ContractError, parse_report, render_task as render_profile_task
from agent_cluster.profiles import ProfileRegistry


_PROFILE = ProfileRegistry().load().get("task", "explore@1.0.0")
RESULT_SECTIONS = tuple(section["heading"] for section in _PROFILE.manifest["report_sections"])


def render_task(spec: dict[str, Any]) -> str:
    return render_profile_task(_PROFILE, spec)


def validate_result(text: str) -> dict[str, Any]:
    _, diagnostics = parse_report(_PROFILE, text)
    return diagnostics


def _read(path: str, stdin: TextIO) -> str:
    return stdin.read() if path == "-" else Path(path).read_text(encoding="utf-8")


def main(argv: list[str] | None = None, stdin: TextIO = sys.stdin) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    render = commands.add_parser("render-task")
    render.add_argument("--spec", required=True)
    validate = commands.add_parser("validate-result")
    validate.add_argument("--file", required=True)
    validate.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    try:
        if args.command == "render-task":
            sys.stdout.write(render_task(json.loads(_read(args.spec, stdin))))
            return 0
        result = validate_result(_read(args.file, stdin))
        if args.json:
            print(json.dumps(result, ensure_ascii=False, sort_keys=True))
        elif result["valid"]:
            print("result contract: valid")
        else:
            print(json.dumps(result, ensure_ascii=False), file=sys.stderr)
        return 0 if result["valid"] else 1
    except (ContractError, json.JSONDecodeError, OSError) as error:
        print(f"contract error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
