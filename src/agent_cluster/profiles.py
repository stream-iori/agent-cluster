from __future__ import annotations

import json
import os
from dataclasses import dataclass
from importlib.resources import files
from pathlib import Path
from typing import Any, Iterable

from jsonschema import Draft202012Validator

from .models import canonical_hash


class ProfileError(ValueError):
    pass


@dataclass(frozen=True)
class ProfileRef:
    profile_id: str
    version: str

    @classmethod
    def parse(cls, value: str) -> "ProfileRef":
        profile_id, separator, version = value.partition("@")
        if not separator or not profile_id or not version:
            raise ProfileError(f"profile must use id@version: {value}")
        return cls(profile_id, version)

    def __str__(self) -> str:
        return f"{self.profile_id}@{self.version}"


@dataclass(frozen=True)
class Profile:
    kind: str
    ref: ProfileRef
    root: Path
    manifest: dict[str, Any]
    charter_schema: dict[str, Any] | None
    task_schema: dict[str, Any] | None
    report_schema: dict[str, Any] | None
    digest: str

    def snapshot(self) -> dict[str, Any]:
        return {
            "kind": self.kind,
            "id": self.ref.profile_id,
            "version": self.ref.version,
            "digest": self.digest,
            "manifest": self.manifest,
            "charter_schema": self.charter_schema,
            "task_schema": self.task_schema,
            "report_schema": self.report_schema,
        }


def default_config_profile_root() -> Path:
    root = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config"))
    return root / "agent-cluster" / "profiles"


def builtin_profile_root() -> Path:
    return Path(str(files("agent_cluster").joinpath("builtin_profiles")))


class ProfileRegistry:
    def __init__(self, extra_roots: Iterable[Path] = ()) -> None:
        self.roots = [builtin_profile_root(), default_config_profile_root(), *extra_roots]
        self._profiles: dict[tuple[str, str, str], Profile] = {}

    def load(self) -> "ProfileRegistry":
        self._profiles = {}
        for root in self.roots:
            if not root.exists():
                continue
            for manifest_path in sorted(root.glob("**/profile.json")):
                profile = self._load_profile(manifest_path)
                key = (profile.kind, profile.ref.profile_id, profile.ref.version)
                if key in self._profiles:
                    raise ProfileError(
                        f"duplicate profile {profile.kind}:{profile.ref} in "
                        f"{self._profiles[key].root} and {profile.root}"
                    )
                self._profiles[key] = profile
        for leader in self.all("leader"):
            for reference in leader.manifest["allowed_tasks"]:
                ref = ProfileRef.parse(reference)
                if ("task", ref.profile_id, ref.version) not in self._profiles:
                    raise ProfileError(f"leader {leader.ref} allows unknown task profile: {reference}")
        return self

    def all(self, kind: str | None = None) -> list[Profile]:
        values = self._profiles.values()
        if kind:
            values = (profile for profile in values if profile.kind == kind)
        return sorted(values, key=lambda item: (item.kind, item.ref.profile_id, item.ref.version))

    def get(self, kind: str, reference: str | ProfileRef) -> Profile:
        ref = ProfileRef.parse(reference) if isinstance(reference, str) else reference
        try:
            return self._profiles[(kind, ref.profile_id, ref.version)]
        except KeyError as error:
            raise ProfileError(f"unknown {kind} profile: {ref}") from error

    def _load_profile(self, manifest_path: Path) -> Profile:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        kind = manifest.get("kind")
        profile_id = manifest.get("id")
        version = manifest.get("version")
        if kind not in {"leader", "task"} or not isinstance(profile_id, str) or not isinstance(version, str):
            raise ProfileError(f"invalid profile identity: {manifest_path}")
        charter_schema = self._load_schema(manifest_path.parent, manifest.get("charter_schema"))
        task_schema = self._load_schema(manifest_path.parent, manifest.get("task_schema"))
        report_schema = self._load_schema(manifest_path.parent, manifest.get("report_schema"))
        if kind == "leader":
            if charter_schema is None:
                raise ProfileError(f"leader profile requires charter_schema: {manifest_path}")
            allowed = manifest.get("allowed_tasks")
            policy = manifest.get("message_policy")
            if not isinstance(allowed, list) or not all(isinstance(item, str) for item in allowed):
                raise ProfileError(f"leader profile requires allowed_tasks: {manifest_path}")
            if not isinstance(policy, dict):
                raise ProfileError(f"leader profile requires message_policy: {manifest_path}")
            for key in ("automatic_ack_kinds", "explicit_ack_kinds"):
                values = policy.get(key)
                if not isinstance(values, list) or not all(isinstance(item, str) for item in values):
                    raise ProfileError(f"leader message_policy requires {key}: {manifest_path}")
        else:
            if task_schema is None or report_schema is None:
                raise ProfileError(f"task profile requires task_schema and report_schema: {manifest_path}")
            sections = manifest.get("report_sections")
            fields = manifest.get("task_fields")
            if not isinstance(sections, list) or not sections or not isinstance(fields, list) or not fields:
                raise ProfileError(f"task profile requires declarative fields and sections: {manifest_path}")
            field_keys = _declarative_pairs(fields, "key", "label", manifest_path)
            section_keys = _declarative_pairs(sections, "key", "heading", manifest_path)
            if len(set(field_keys)) != len(field_keys) or len(set(section_keys)) != len(section_keys):
                raise ProfileError(f"task profile keys must be unique: {manifest_path}")
            headings = [section["heading"] for section in sections]
            if len(set(headings)) != len(headings):
                raise ProfileError(f"task profile headings must be unique: {manifest_path}")
            decision_section = manifest.get("decision_section")
            if decision_section is not None and decision_section not in section_keys:
                raise ProfileError(f"unknown decision_section {decision_section}: {manifest_path}")
        snapshot = {
            "manifest": manifest,
            "charter_schema": charter_schema,
            "task_schema": task_schema,
            "report_schema": report_schema,
        }
        return Profile(
            kind=kind,
            ref=ProfileRef(profile_id, version),
            root=manifest_path.parent,
            manifest=manifest,
            charter_schema=charter_schema,
            task_schema=task_schema,
            report_schema=report_schema,
            digest=canonical_hash(snapshot),
        )

    @staticmethod
    def _load_schema(root: Path, relative: Any) -> dict[str, Any] | None:
        if relative is None:
            return None
        if not isinstance(relative, str):
            raise ProfileError(f"schema path must be a string in {root}")
        path = (root / relative).resolve()
        try:
            path.relative_to(root.resolve())
        except ValueError as error:
            raise ProfileError(f"schema escapes profile directory: {relative}") from error
        schema = json.loads(path.read_text(encoding="utf-8"))
        Draft202012Validator.check_schema(schema)
        return schema


def _declarative_pairs(
    values: list[Any], key_name: str, label_name: str, manifest_path: Path
) -> list[str]:
    keys: list[str] = []
    for value in values:
        if not isinstance(value, dict):
            raise ProfileError(f"profile declarations must be objects: {manifest_path}")
        key = value.get(key_name)
        label = value.get(label_name)
        if not isinstance(key, str) or not key or not isinstance(label, str) or not label:
            raise ProfileError(
                f"profile declarations require non-empty {key_name} and {label_name}: {manifest_path}"
            )
        keys.append(key)
    return keys
