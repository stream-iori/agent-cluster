#!/usr/bin/env python3
"""Render Herdr worker task contracts and validate worker result contracts."""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any, TextIO


REQUIRED_TASK_FIELDS = (
    "goal",
    "scope",
    "forbidden",
    "inputs",
    "deliverable",
    "acceptance",
    "stop_and_report",
)
OPTIONAL_TASK_FIELDS = ("role", "context")
RESULT_SECTIONS = (
    "Conclusion",
    "Evidence",
    "Changes",
    "Validation",
    "Risks and unknowns",
    "Recommended next step",
    "Decision needed",
    "Artifacts",
)


class ContractError(ValueError):
    """Raised when a task or result violates its contract."""


def _read_text(path: str, stdin: TextIO) -> str:
    if path == "-":
        return stdin.read()
    return Path(path).read_text(encoding="utf-8")


def _normalize_items(value: Any, field: str) -> list[str]:
    if isinstance(value, str):
        items = [value.strip()]
    elif isinstance(value, list) and all(isinstance(item, str) for item in value):
        items = [item.strip() for item in value]
    else:
        raise ContractError(f"{field} must be a string or list of strings")
    if not items or any(not item for item in items):
        raise ContractError(f"{field} must contain non-empty text")
    return items


def validate_task_spec(spec: Any) -> dict[str, list[str]]:
    if not isinstance(spec, dict):
        raise ContractError("task spec must be a JSON object")
    missing = [field for field in REQUIRED_TASK_FIELDS if field not in spec]
    if missing:
        raise ContractError("missing required task fields: " + ", ".join(missing))
    unknown = sorted(set(spec) - set(REQUIRED_TASK_FIELDS) - set(OPTIONAL_TASK_FIELDS))
    if unknown:
        raise ContractError("unknown task fields: " + ", ".join(unknown))
    normalized = {
        field: _normalize_items(spec[field], field) for field in REQUIRED_TASK_FIELDS
    }
    for field in OPTIONAL_TASK_FIELDS:
        if field in spec:
            normalized[field] = _normalize_items(spec[field], field)
    return normalized


def render_task(spec: Any) -> str:
    normalized = validate_task_spec(spec)
    labels = (
        ("Role", "role"),
        ("Goal", "goal"),
        ("Scope", "scope"),
        ("Forbidden actions", "forbidden"),
        ("Inputs", "inputs"),
        ("Context", "context"),
        ("Expected deliverable", "deliverable"),
        ("Acceptance", "acceptance"),
        ("Stop and report when", "stop_and_report"),
    )
    lines = ["Work under this bounded task contract.", ""]
    for label, field in labels:
        if field not in normalized:
            continue
        lines.append(f"### {label}")
        lines.extend(f"- {item}" for item in normalized[field])
        lines.append("")
    lines.extend(
        [
            "Return Markdown using every exact level-two heading below. "
            "Write `None` when a section does not apply. Separate verified facts, "
            "inferences, and unknowns; do not treat agent agreement as evidence.",
            "",
        ]
    )
    for section in RESULT_SECTIONS:
        lines.extend((f"## {section}", ""))
    return "\n".join(lines).rstrip() + "\n"


def _headings_outside_fences(text: str) -> list[tuple[str, int, int]]:
    headings: list[tuple[str, int, int]] = []
    fence_char: str | None = None
    fence_length = 0
    offset = 0
    for line in text.splitlines(keepends=True):
        content = line.rstrip("\r\n")
        if fence_char is not None:
            closing = rf"^[ \t]{{0,3}}{re.escape(fence_char)}{{{fence_length},}}[ \t]*$"
            if re.fullmatch(closing, content):
                fence_char = None
                fence_length = 0
        else:
            opening = re.match(r"^[ \t]{0,3}(`{3,}|~{3,})", content)
            if opening:
                token = opening.group(1)
                fence_char = token[0]
                fence_length = len(token)
            else:
                match = re.match(r"^##[ \t]+(.+?)[ \t]*#*[ \t]*(?:\r?\n)?$", line)
                if match:
                    headings.append((match.group(1).strip(), offset, offset + len(line)))
        offset += len(line)
    return headings


def validate_result(text: str) -> dict[str, Any]:
    headings = _headings_outside_fences(text)
    positions: dict[str, list[tuple[int, int]]] = {section: [] for section in RESULT_SECTIONS}
    for name, start, end in headings:
        if name in positions:
            positions[name].append((start, end))

    missing = [section for section, found in positions.items() if not found]
    duplicates = [section for section, found in positions.items() if len(found) > 1]
    unexpected = list(dict.fromkeys(name for name, _, _ in headings if name not in positions))
    actual_order = [name for name, _, _ in headings]
    out_of_order = actual_order != list(RESULT_SECTIONS)
    empty: list[str] = []
    for index, (section, _, body_start) in enumerate(headings):
        if section not in positions or len(positions[section]) != 1:
            continue
        body_end = headings[index + 1][1] if index + 1 < len(headings) else len(text)
        if not text[body_start:body_end].strip():
            empty.append(section)

    valid = not missing and not duplicates and not unexpected and not out_of_order and not empty
    return {
        "valid": valid,
        "missing": missing,
        "duplicates": duplicates,
        "unexpected": unexpected,
        "out_of_order": out_of_order,
        "empty": empty,
    }


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    render = subparsers.add_parser("render-task", help="validate JSON and render a worker prompt")
    render.add_argument("--spec", required=True, help="JSON file, or - for stdin")
    validate = subparsers.add_parser("validate-result", help="validate a worker Markdown result")
    validate.add_argument("--file", required=True, help="Markdown file, or - for stdin")
    validate.add_argument("--json", action="store_true", help="emit machine-readable diagnostics")
    return parser


def main(argv: list[str] | None = None, stdin: TextIO = sys.stdin) -> int:
    args = _parser().parse_args(argv)
    try:
        if args.command == "render-task":
            spec = json.loads(_read_text(args.spec, stdin))
            sys.stdout.write(render_task(spec))
            return 0
        result = validate_result(_read_text(args.file, stdin))
        if args.json:
            print(json.dumps(result, ensure_ascii=False, sort_keys=True))
        elif result["valid"]:
            print("result contract: valid")
        else:
            for field in ("missing", "duplicates", "unexpected", "empty"):
                if result[field]:
                    print(f"{field}: {', '.join(result[field])}", file=sys.stderr)
            if result["out_of_order"]:
                print("out_of_order: result headings do not match the required order", file=sys.stderr)
        return 0 if result["valid"] else 1
    except (ContractError, json.JSONDecodeError, OSError) as error:
        print(f"contract error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
