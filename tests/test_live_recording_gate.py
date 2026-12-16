import importlib.util
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent.parent / "scripts" / "check-live-recording-gate.py"
SPEC = importlib.util.spec_from_file_location("check_live_recording_gate", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)


class LiveRecordingGateTests(unittest.TestCase):
    def test_skips_non_visual_files(self) -> None:
        ok, msg = gate.validate_pr_body("Docs update only.", ["docs/README.md", "CHANGELOG.md"])
        self.assertTrue(ok, msg)

    def test_rejects_ui_change_without_recording_or_waiver(self) -> None:
        ok, msg = gate.validate_pr_body(
            "## Summary\nFixed overlay ghosting.\n- [ ] Attached live screen recording",
            ["crates/waytrans-core/src/live.rs", "crates/waytrans-wayland/src/overlay.rs"],
        )
        self.assertFalse(ok)
        self.assertIn("live screen recording", msg)
        self.assertIn("checked", msg)

    def test_accepts_ui_change_with_video_tag_and_checked_box(self) -> None:
        body = (
            "## Live Recording Verification\n"
            "- [x] Attached live screen recording exercising Persona 4 choice toggles\n"
            '<video src="persona4_toggle_check.mp4"></video>\n'
        )
        ok, msg = gate.validate_pr_body(body, ["crates/waytrans-wayland/src/overlay.rs"])
        self.assertTrue(ok, msg)

    def test_accepts_ui_change_with_github_asset_and_checked_box(self) -> None:
        asset_ref = "https://" + "github.com" + "/user-attachments/assets/12345678-abcd-ef00-1234-567890abcdef"
        body = (
            "## Live Recording Verification\n"
            "- [x] Attached live screen recording\n"
            f"{asset_ref}\n"
        )
        ok, msg = gate.validate_pr_body(body, ["crates/waytrans-core/src/diff.rs"])
        self.assertTrue(ok, msg)

    def test_accepts_explicit_non_visual_waiver(self) -> None:
        body = "## Live Recording Verification\nLive recording N/A: pure comment cleanup with zero runtime changes\n"
        ok, msg = gate.validate_pr_body(body, ["crates/waytrans-ocr/src/onnx.rs"])
        self.assertTrue(ok, msg)

    def test_rejects_short_waiver_reason(self) -> None:
        body = "## Live Recording Verification\nLive recording N/A: none\n"
        ok, _ = gate.validate_pr_body(body, ["crates/waytrans-ocr/src/onnx.rs"])
        self.assertFalse(ok)


if __name__ == "__main__":
    unittest.main()
