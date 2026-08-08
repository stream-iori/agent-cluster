from __future__ import annotations

from typing import Any

from jsonschema import Draft202012Validator
from markdown_it import MarkdownIt

from .profiles import Profile


MARKDOWN = MarkdownIt("commonmark")


class ContractError(ValueError):
    pass


def _validate(schema: dict[str, Any], value: Any, label: str) -> None:
    errors = sorted(Draft202012Validator(schema).iter_errors(value), key=lambda item: list(item.path))
    if errors:
        details = "; ".join(
            f"{'/'.join(str(part) for part in error.path) or '<root>'}: {error.message}"
            for error in errors
        )
        raise ContractError(f"invalid {label}: {details}")


def render_task(profile: Profile, spec: dict[str, Any]) -> str:
    if profile.kind != "task" or profile.task_schema is None:
        raise ContractError("render_task requires a task profile")
    _validate(profile.task_schema, spec, "task")
    lines = [profile.manifest.get("prompt_intro", "Work under this bounded task contract."), ""]
    for field in profile.manifest["task_fields"]:
        key = field["key"]
        if key not in spec:
            continue
        value = spec[key]
        items = value if isinstance(value, list) else [value]
        lines.append(f"### {field['label']}")
        lines.extend(f"- {item}" for item in items)
        lines.append("")
    instructions = profile.manifest.get("result_instructions")
    if instructions:
        lines.extend((instructions, ""))
    for section in profile.manifest["report_sections"]:
        lines.extend((f"## {section['heading']}", ""))
    return "\n".join(lines).rstrip() + "\n"


def validate_charter(profile: Profile, charter: dict[str, Any]) -> None:
    if profile.kind != "leader" or profile.charter_schema is None:
        raise ContractError("validate_charter requires a leader profile")
    _validate(profile.charter_schema, charter, "charter")


def _headings(text: str) -> list[tuple[str, int, int]]:
    headings: list[tuple[str, int, int]] = []
    tokens = MARKDOWN.parse(text)
    for index, token in enumerate(tokens):
        if (
            token.type == "heading_open"
            and token.tag == "h2"
            and token.level == 0
            and token.markup == "##"
            and token.map is not None
            and index + 1 < len(tokens)
            and tokens[index + 1].type == "inline"
        ):
            headings.append((tokens[index + 1].content.strip(), token.map[0], token.map[1]))
    return headings


def report_candidates(profile: Profile, transcript: str) -> list[str]:
    """Return newest-first report-shaped suffixes from a terminal transcript.

    Herdr returns terminal presentation text rather than a Worker message body.
    Codex prefixes the first line of a response with a presentation bullet, so
    normalize only that heading decoration and let the CommonMark parser locate
    candidate boundaries. This avoids treating Markdown fences or arbitrary
    punctuation as a transport protocol.
    """
    first_heading = profile.manifest["report_sections"][0]["heading"]
    normalized_lines: list[str] = []
    for line in transcript.splitlines():
        stripped = line.lstrip()
        decorated_heading = f"• ## {first_heading}"
        if stripped.startswith(decorated_heading):
            indentation = line[: len(line) - len(stripped)]
            line = indentation + stripped[2:]
        normalized_lines.append(line)
    normalized = "\n".join(normalized_lines)
    starts = [start for name, start, _ in _headings(normalized) if name == first_heading]
    candidates = [_trim_terminal_chrome(normalized_lines[start:]) for start in reversed(starts)]
    return candidates or [normalized]


def _trim_terminal_chrome(lines: list[str]) -> str:
    for index, line in enumerate(lines):
        stripped = line.strip()
        if len(stripped) >= 8 and len(set(stripped)) == 1 and stripped[0] in {"─", "━"}:
            return "\n".join(lines[:index]).rstrip()
    return "\n".join(lines)


def parse_report(profile: Profile, text: str) -> tuple[dict[str, Any], dict[str, Any]]:
    if profile.kind != "task" or profile.report_schema is None:
        raise ContractError("parse_report requires a task profile")
    expected = profile.manifest["report_sections"]
    expected_names = [section["heading"] for section in expected]
    headings = _headings(text)
    actual_names = [name for name, _, _ in headings]
    lines = text.splitlines()
    sections: dict[str, str] = {}
    duplicates = sorted({name for name in actual_names if actual_names.count(name) > 1})
    missing = [name for name in expected_names if name not in actual_names]
    unexpected = [name for name in actual_names if name not in expected_names]
    empty: list[str] = []
    definition = {section["heading"]: section for section in expected}
    for index, (heading, _, body_start) in enumerate(headings):
        body_end = headings[index + 1][1] if index + 1 < len(headings) else len(lines)
        body = "\n".join(lines[body_start:body_end]).strip()
        if heading in definition and actual_names.count(heading) == 1:
            sections[definition[heading]["key"]] = body
            if definition[heading].get("required", True) and not body:
                empty.append(heading)
    diagnostics = {
        "valid": not missing and not duplicates and not unexpected and actual_names == expected_names and not empty,
        "missing": missing,
        "duplicates": duplicates,
        "unexpected": unexpected,
        "out_of_order": actual_names != expected_names,
        "empty": empty,
    }
    report = {
        "report_version": 1,
        "task_profile": str(profile.ref),
        "status": "completed" if diagnostics["valid"] else "result_invalid",
        "sections": sections,
    }
    if diagnostics["valid"]:
        try:
            _validate(profile.report_schema, report, "report")
        except ContractError as error:
            diagnostics["valid"] = False
            diagnostics["schema_errors"] = [str(error)]
            report["status"] = "result_invalid"
    return report, diagnostics


def decision_requested(profile: Profile, report: dict[str, Any]) -> bool:
    key = profile.manifest.get("decision_section")
    if not key:
        return False
    value = str(report.get("sections", {}).get(key, "")).strip()
    return bool(value and value.casefold() not in {"none", "n/a", "no"})
