import json
import shutil
import tempfile
import unittest
from pathlib import Path

from agent_cluster.contracts import ContractError, parse_report, render_task, report_candidates, validate_charter
from agent_cluster.profiles import ProfileError, ProfileRegistry, builtin_profile_root


SPEC = {
    "goal": "Review the current change",
    "scope": ["current diff"],
    "forbidden": ["Do not edit files"],
    "inputs": ["checkout"],
    "deliverable": "Actionable findings",
    "acceptance": ["Cite source locations"],
    "stop_and_report": ["The diff is missing"],
}


def complete_report(profile) -> str:
    return "\n".join(
        f"## {section['heading']}\nNone\n" for section in profile.manifest["report_sections"]
    )


class ProfileContractTests(unittest.TestCase):
    def setUp(self):
        self.registry = ProfileRegistry([]).load()

    def test_builtin_profiles_load(self):
        self.assertEqual(len(self.registry.all("leader")), 1)
        self.assertEqual(len(self.registry.all("task")), 4)

    def test_leader_profile_validates_its_charter(self):
        leader = self.registry.get("leader", "software-delivery@1.0.0")
        with self.assertRaises(ContractError):
            validate_charter(leader, {"outcome": "underspecified"})

    def test_profile_drives_prompt_and_report(self):
        review = self.registry.get("task", "review@1.0.0")
        prompt = render_task(review, SPEC)
        self.assertIn("## Findings", prompt)
        self.assertNotIn("## Observations", prompt)
        report, diagnostics = parse_report(review, complete_report(review))
        self.assertTrue(diagnostics["valid"])
        self.assertEqual(report["task_profile"], "review@1.0.0")
        self.assertIn("findings", report["sections"])

    def test_task_schema_rejects_unknown_fields(self):
        review = self.registry.get("task", "review@1.0.0")
        with self.assertRaises(ContractError):
            render_task(review, dict(SPEC, leaked_answer="yes"))

    def test_report_ignores_fenced_headings(self):
        review = self.registry.get("task", "review@1.0.0")
        report, diagnostics = parse_report(review, "```markdown\n" + complete_report(review) + "```\n")
        self.assertFalse(diagnostics["valid"])
        self.assertEqual(report["status"], "result_invalid")

    def test_report_candidates_select_latest_terminal_response(self):
        profile = self.registry.get("task", "explore@1.0.0")
        echoed_prompt = render_task(profile, SPEC)
        response = complete_report(profile).replace("## Conclusion", "• ## Conclusion", 1)
        response += "\n" + "─" * 20 + "\n\n› terminal prompt\n"
        candidates = report_candidates(profile, echoed_prompt + "\n" + response)
        report, diagnostics = parse_report(profile, candidates[0])
        self.assertTrue(diagnostics["valid"])
        self.assertEqual(report["sections"]["conclusion"], "None")
        self.assertEqual(report["sections"]["artifacts"], "None")

    def test_custom_declarative_profile_loads_without_code_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = builtin_profile_root() / "tasks/review/1.0.0"
            target = root / "tasks/custom-audit/1.0.0"
            shutil.copytree(source, target)
            manifest_path = target / "profile.json"
            manifest = json.loads(manifest_path.read_text())
            manifest["id"] = "custom-audit"
            manifest["report_sections"][1] = {"key": "audit_notes", "heading": "Audit notes"}
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            schema_path = target / "report.schema.json"
            schema = json.loads(schema_path.read_text())
            schema["properties"]["task_profile"]["const"] = "custom-audit@1.0.0"
            sections = schema["properties"]["sections"]
            sections["required"][1] = "audit_notes"
            sections["properties"]["audit_notes"] = sections["properties"].pop("findings")
            schema_path.write_text(json.dumps(schema), encoding="utf-8")
            registry = ProfileRegistry([root]).load()
            custom = registry.get("task", "custom-audit@1.0.0")
            self.assertIn("Audit notes", render_task(custom, SPEC))

    def test_duplicate_profile_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shutil.copytree(
                builtin_profile_root() / "tasks/review/1.0.0",
                root / "review/1.0.0",
            )
            with self.assertRaises(ProfileError):
                ProfileRegistry([root]).load()

    def test_leader_cannot_allow_unknown_task_profile(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = builtin_profile_root() / "leaders/software-delivery/1.0.0"
            target = root / "leaders/custom/1.0.0"
            shutil.copytree(source, target)
            manifest_path = target / "profile.json"
            manifest = json.loads(manifest_path.read_text())
            manifest["id"] = "custom"
            manifest["allowed_tasks"] = ["missing@1.0.0"]
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            with self.assertRaisesRegex(ProfileError, "unknown task profile"):
                ProfileRegistry([root]).load()


if __name__ == "__main__":
    unittest.main()
