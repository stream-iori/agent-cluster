#!/usr/bin/env python3

import io
import json
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

import contracts


VALID_SPEC = {
    "role": "read-only explorer",
    "goal": "Locate the source of a failing invariant",
    "scope": ["src", "relevant tests"],
    "forbidden": ["Do not edit files"],
    "inputs": ["Current checkout"],
    "deliverable": "Source-backed diagnosis",
    "acceptance": ["Cite paths", "Separate inference from fact"],
    "stop_and_report": ["A product choice is required"],
}


def complete_result() -> str:
    return "\n".join(f"## {section}\nNone\n" for section in contracts.RESULT_SECTIONS)


class ContractTests(unittest.TestCase):
    def test_render_task_contains_contract_and_all_result_sections(self):
        rendered = contracts.render_task(VALID_SPEC)
        self.assertIn("### Goal\n- Locate the source", rendered)
        for section in contracts.RESULT_SECTIONS:
            self.assertIn(f"## {section}\n", rendered)

    def test_render_task_rejects_missing_field(self):
        invalid = dict(VALID_SPEC)
        del invalid["acceptance"]
        with self.assertRaisesRegex(contracts.ContractError, "missing required.*acceptance"):
            contracts.render_task(invalid)

    def test_render_task_rejects_unknown_field(self):
        invalid = dict(VALID_SPEC, expected_answer="leaked")
        with self.assertRaisesRegex(contracts.ContractError, "unknown task fields"):
            contracts.render_task(invalid)

    def test_validate_complete_result(self):
        result = contracts.validate_result(complete_result())
        self.assertEqual(
            result,
            {
                "valid": True,
                "missing": [],
                "duplicates": [],
                "unexpected": [],
                "out_of_order": False,
                "empty": [],
            },
        )

    def test_validate_reports_missing_and_empty_sections(self):
        text = complete_result().replace("## Evidence\nNone\n", "").replace(
            "## Validation\nNone\n", "## Validation\n"
        )
        result = contracts.validate_result(text)
        self.assertFalse(result["valid"])
        self.assertIn("Evidence", result["missing"])
        self.assertIn("Validation", result["empty"])

    def test_validate_ignores_headings_in_code_fences(self):
        text = "```markdown\n## Evidence\nfake\n```\n" + complete_result()
        result = contracts.validate_result(text)
        self.assertTrue(result["valid"])

    def test_validate_does_not_close_fence_with_different_delimiter(self):
        fenced = "```text\n~~~\n" + complete_result() + "~~~\n```\n"
        result = contracts.validate_result(fenced)
        self.assertFalse(result["valid"])
        self.assertEqual(result["missing"], list(contracts.RESULT_SECTIONS))

    def test_validate_ignores_blockquoted_and_setext_headings(self):
        blockquoted = "\n".join(
            f"> ## {section}\n> None\n" for section in contracts.RESULT_SECTIONS
        )
        result = contracts.validate_result(blockquoted)
        self.assertFalse(result["valid"])
        self.assertEqual(result["missing"], list(contracts.RESULT_SECTIONS))

        setext = "\n".join(f"{section}\n---\nNone\n" for section in contracts.RESULT_SECTIONS)
        result = contracts.validate_result(setext)
        self.assertFalse(result["valid"])
        self.assertEqual(result["missing"], list(contracts.RESULT_SECTIONS))

    def test_validate_rejects_wrong_case_and_order(self):
        text = complete_result().replace("## Conclusion", "## conclusion")
        result = contracts.validate_result(text)
        self.assertFalse(result["valid"])
        self.assertIn("Conclusion", result["missing"])
        self.assertIn("conclusion", result["unexpected"])
        self.assertTrue(result["out_of_order"])

        sections = list(contracts.RESULT_SECTIONS)
        sections[0], sections[1] = sections[1], sections[0]
        reordered = "\n".join(f"## {section}\nNone\n" for section in sections)
        result = contracts.validate_result(reordered)
        self.assertFalse(result["valid"])
        self.assertTrue(result["out_of_order"])

    def test_validate_rejects_extra_heading_and_empty_preceding_section(self):
        text = complete_result().replace(
            "## Conclusion\nNone\n", "## Conclusion\n## Extra\nnot allowed\n"
        )
        result = contracts.validate_result(text)
        self.assertFalse(result["valid"])
        self.assertIn("Extra", result["unexpected"])
        self.assertIn("Conclusion", result["empty"])

    def test_cli_round_trip(self):
        with tempfile.TemporaryDirectory() as directory:
            spec_path = Path(directory) / "task.json"
            spec_path.write_text(json.dumps(VALID_SPEC), encoding="utf-8")
            prompt = io.StringIO()
            with redirect_stdout(prompt):
                self.assertEqual(contracts.main(["render-task", "--spec", str(spec_path)]), 0)
            self.assertIn("Work under this bounded task contract", prompt.getvalue())

            result_path = Path(directory) / "result.md"
            result_path.write_text(complete_result(), encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output), redirect_stderr(io.StringIO()):
                code = contracts.main(
                    ["validate-result", "--file", str(result_path), "--json"]
                )
            self.assertEqual(code, 0)
            self.assertTrue(json.loads(output.getvalue())["valid"])


if __name__ == "__main__":
    unittest.main()
