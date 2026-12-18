from pathlib import Path
import unittest


REPO_ROOT = Path(__file__).resolve().parent.parent


class ReleaseWorkflowParityTest(unittest.TestCase):
    def test_release_verify_job_matches_pr_gate_steps(self) -> None:
        release_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(
            encoding="utf-8"
        )
        verify_start = release_yml.index("\n  verify:")
        build_start = release_yml.index("\n  build:")
        verify_block = release_yml[verify_start:build_start]

        self.assertIn(
            "tesseract-ocr",
            verify_block,
            "release verify job must install tesseract-ocr",
        )
        self.assertIn(
            "tesseract-ocr-jpn",
            verify_block,
            "release verify job must install tesseract-ocr-jpn",
        )
        self.assertIn(
            "validate.sh --strict-fixtures",
            verify_block,
            "release verify job must run strict fixture validation",
        )
        self.assertIn(
            "cargo test -p waytrans-wayland --test e2e_multi_vn_pipeline",
            verify_block,
            "release verify job must run multi-VN e2e pipeline tests",
        )
        self.assertIn(
            "tests.test_live_recording_gate",
            verify_block,
            "release verify job must run live recording gate python tests",
        )


if __name__ == "__main__":
    unittest.main()
