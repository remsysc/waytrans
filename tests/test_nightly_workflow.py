import pathlib
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
NIGHTLY_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "nightly.yml"


class NightlyWorkflowTest(unittest.TestCase):
    def test_nightly_workflow_exists_and_runs_full_gate_and_smoke(self) -> None:
        self.assertTrue(NIGHTLY_WORKFLOW.is_file(), "nightly.yml must exist")
        text = NIGHTLY_WORKFLOW.read_text(encoding="utf-8")

        self.assertIn("schedule:", text)
        self.assertIn("workflow_dispatch:", text)
        self.assertIn("ref: test", text)
        self.assertIn("tesseract-ocr", text)
        self.assertIn("tesseract-ocr-jpn", text)
        self.assertIn("validate.sh --strict-fixtures", text)
        self.assertIn("e2e_multi_vn_pipeline", text)
        self.assertIn("--version", text)
        self.assertIn("soak_replay", text)
        self.assertIn("nightly-smoke-report.txt", text)
        self.assertIn("actions/upload-artifact@v4", text)


if __name__ == "__main__":
    unittest.main()
