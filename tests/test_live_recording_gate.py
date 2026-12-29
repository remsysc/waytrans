import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent.parent / "scripts" / "check-live-recording-gate.py"
SPEC = importlib.util.spec_from_file_location("check_live_recording_gate", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

SENSITIVE_FILE = "crates/waytrans-core/src/runtime.rs"
VALID_RECORDING_BODY = (
    "## Live Recording Verification\n"
    "- [x] Attached live screen recording exercising capture path\n"
    '<video src="capture_check.mp4"></video>\n'
)
WAIVER_BODY = (
    "## Live Recording Verification\n"
    "Live recording N/A: pure comment cleanup with zero runtime changes\n"
)


class LiveRecordingGateTests(unittest.TestCase):
    def test_skips_non_visual_files(self) -> None:
        ok, msg = gate.validate_pr_body("Docs update only.", ["docs/README.md", "CHANGELOG.md"])
        self.assertTrue(ok, msg)

    def test_requires_live_recording_tracks_runtime_engine_settle(self) -> None:
        for path in (
            "crates/waytrans-core/src/runtime.rs",
            "crates/waytrans-core/src/engine.rs",
            "crates/waytrans-core/src/settle.rs",
        ):
            self.assertIn(path, gate.SENSITIVE_FILES)
            self.assertEqual(gate.requires_live_recording([path]), [path])
        self.assertNotIn("crates/waytrans-core/src/live.rs", gate.SENSITIVE_FILES)
        self.assertEqual(gate.requires_live_recording(["crates/waytrans-core/src/live.rs"]), [])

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
        ok, msg = gate.validate_pr_body(WAIVER_BODY, ["crates/waytrans-ocr/src/onnx.rs"])
        self.assertTrue(ok, msg)

    def test_rejects_short_waiver_reason(self) -> None:
        body = "## Live Recording Verification\nLive recording N/A: none\n"
        ok, _ = gate.validate_pr_body(body, ["crates/waytrans-ocr/src/onnx.rs"])
        self.assertFalse(ok)

    def test_is_fix_pr_detects_fix_titles(self) -> None:
        self.assertTrue(gate.is_fix_pr("fix: overlay ghosting", ""))
        self.assertTrue(gate.is_fix_pr("Fix(ui): overlay ghosting", ""))
        self.assertTrue(gate.is_fix_pr("fix(capture)!: stale frame", ""))
        self.assertTrue(gate.is_fix_pr("  FIX: overlay ghosting  ", ""))
        self.assertFalse(gate.is_fix_pr("refactor: overlay internals", ""))
        self.assertFalse(gate.is_fix_pr("feat: add overlay option", ""))
        self.assertFalse(gate.is_fix_pr("docs: document overlay", ""))
        self.assertFalse(gate.is_fix_pr("fixup: amend overlay", ""))

    def test_is_fix_pr_detects_fix_branches(self) -> None:
        self.assertTrue(gate.is_fix_pr("chore: cleanup", "fix/overlay-ghost"))
        self.assertTrue(gate.is_fix_pr("chore: cleanup", "alice/fix-capture-race"))
        self.assertTrue(gate.is_fix_pr("chore: cleanup", "fix-123"))
        self.assertTrue(gate.is_fix_pr("chore: cleanup", "team/FIX-gate"))
        self.assertFalse(gate.is_fix_pr("chore: cleanup", "feat/overlay"))
        self.assertFalse(gate.is_fix_pr("chore: cleanup", "chore/fixes"))
        self.assertFalse(gate.is_fix_pr("chore: cleanup", "prefix/overlay"))
        self.assertFalse(gate.is_fix_pr("chore: cleanup", "fixes/overlay"))

    def test_rejects_consecutive_waiver_on_fix_pr(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: ignore stale frames",
            recent_fix_commits=[("abc1234", "fix: previous stale frame patch")],
        )
        self.assertFalse(ok)
        self.assertIn("Live recording N/A", msg)
        self.assertIn("abc1234", msg)
        self.assertIn("live screen recording URL", msg)
        self.assertIn("recording", msg)

    def test_rejects_consecutive_waiver_on_fix_branch(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="chore: tweak live capture",
            head_ref="fix/live-capture",
            recent_fix_commits=[("abc1234", "fix: previous live capture patch")],
        )
        self.assertFalse(ok)
        self.assertIn("Error: consecutive 'Live recording N/A' waivers", msg)

    def test_allows_first_fix_pr_waiver(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: first capture correction",
            head_ref="fix/capture-correction",
            recent_fix_commits=[],
        )
        self.assertTrue(ok, msg)

    def test_allows_fix_pr_waiver_without_prior_waivers(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: capture correction",
            head_ref="fix/capture-correction",
            recent_fix_commits=[("abc1234", "fix: previous capture patch")],
            recent_waived_commits=[],
        )
        self.assertTrue(ok, msg)

    def test_blocks_fix_pr_waiver_with_prior_waived_commit(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: capture correction",
            head_ref="fix/capture-correction",
            recent_fix_commits=[("abc1234", "fix: previous capture patch")],
            recent_waived_commits=[("abc1234", "fix: previous capture patch")],
        )
        self.assertFalse(ok)
        self.assertIn("consecutive 'Live recording N/A' waivers", msg)
        self.assertIn("abc1234", msg)

    def test_blocks_fix_pr_waiver_when_waiver_history_unknown(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: capture correction",
            head_ref="fix/capture-correction",
            recent_fix_commits=[("abc1234", "fix: previous capture patch")],
            recent_waived_commits=None,
        )
        self.assertFalse(ok)
        self.assertIn("consecutive 'Live recording N/A' waivers", msg)

    def test_two_strike_premise_audit_required_without_prior_waivers(self) -> None:
        ok, msg = gate.validate_pr_body(
            VALID_RECORDING_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: guard stale frame",
            recent_fix_commits=[
                ("abc1234", "fix: first patch"),
                ("def5678", "fix: second patch"),
            ],
            recent_waived_commits=[],
        )
        self.assertFalse(ok)
        self.assertIn("Premise audit:", msg)

    def test_allows_non_fix_pr_waiver_with_recent_fixes(self) -> None:
        ok, msg = gate.validate_pr_body(
            WAIVER_BODY,
            [SENSITIVE_FILE],
            pr_title="refactor: extract capture helper",
            head_ref="refactor/capture-helper",
            recent_fix_commits=[
                ("abc1234", "fix: first patch"),
                ("def5678", "fix: second patch"),
            ],
        )
        self.assertTrue(ok, msg)

    def test_two_strike_premise_audit_required_without_audit(self) -> None:
        ok, msg = gate.validate_pr_body(
            VALID_RECORDING_BODY,
            [SENSITIVE_FILE],
            pr_title="fix: guard stale frame",
            recent_fix_commits=[
                ("abc1234", "fix: patch stale frame in capture"),
                ("def5678", "fix: patch stale frame in overlay"),
            ],
        )
        self.assertFalse(ok)
        self.assertIn(SENSITIVE_FILE, msg)
        self.assertIn("abc1234", msg)
        self.assertIn("def5678", msg)
        self.assertIn("Premise audit:", msg)
        self.assertIn("shared premise tested and why this fixes the root cause", msg)

    def test_two_strike_premise_audit_passes_with_audit(self) -> None:
        body = (
            VALID_RECORDING_BODY
            + "Premise audit: shared stale frame cache premise is fixed at the source\n"
        )
        ok, msg = gate.validate_pr_body(
            body,
            [SENSITIVE_FILE],
            pr_title="fix: guard stale frame",
            recent_fix_commits=[
                ("abc1234", "fix: patch stale frame in capture"),
                ("def5678", "fix: patch stale frame in overlay"),
            ],
        )
        self.assertTrue(ok, msg)

    def test_two_strike_premise_audit_rejects_short_audit(self) -> None:
        body = VALID_RECORDING_BODY + "Premise audit: too short\n"
        ok, msg = gate.validate_pr_body(
            body,
            [SENSITIVE_FILE],
            pr_title="fix: guard stale frame",
            recent_fix_commits=[
                ("abc1234", "fix: patch stale frame in capture"),
                ("def5678", "fix: patch stale frame in overlay"),
            ],
        )
        self.assertFalse(ok)
        self.assertIn("Premise audit:", msg)

    def _make_git_repo(self, root: Path, message: str) -> tuple[Path, str]:
        repo = root / "repo"
        repo.mkdir()

        def run_git(*args: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                ["git", "-C", str(repo), *args],
                check=True,
                capture_output=True,
                text=True,
            )

        run_git("init")
        run_git("config", "user.email", "test@example.com")
        run_git("config", "user.name", "Test User")
        run_git("checkout", "-b", "main")
        target = repo / SENSITIVE_FILE
        target.parent.mkdir(parents=True)
        target.write_text("v1\n", encoding="utf-8")
        run_git("add", ".")
        run_git("commit", "-m", message)
        sha = run_git("rev-parse", "--short", "HEAD").stdout.strip()
        return repo, sha

    def test_find_waived_fix_commits_detects_pr_body_waiver(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, sha = self._make_git_repo(Path(tmp), "fix: previous capture patch")
            waived = gate.find_waived_fix_commits(
                repo,
                [(sha, "fix: previous capture patch")],
                fetch_pr_bodies=lambda commit: [WAIVER_BODY] if commit == sha else [],
            )
            self.assertEqual(waived, [(sha, "fix: previous capture patch")])

    def test_find_waived_fix_commits_detects_commit_message_waiver(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            message = (
                "fix: previous capture patch\n\n"
                "Live recording N/A: pure comment cleanup with zero runtime changes"
            )
            repo, sha = self._make_git_repo(Path(tmp), message)

            def fail_lookup(commit: str) -> list[str] | None:
                raise AssertionError("commit message waiver should skip PR lookup")

            waived = gate.find_waived_fix_commits(
                repo,
                [(sha, "fix: previous capture patch")],
                fetch_pr_bodies=fail_lookup,
            )
            self.assertEqual(waived, [(sha, "fix: previous capture patch")])

    def test_find_waived_fix_commits_returns_empty_without_waivers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, sha = self._make_git_repo(Path(tmp), "fix: previous capture patch")
            waived = gate.find_waived_fix_commits(
                repo,
                [(sha, "fix: previous capture patch")],
                fetch_pr_bodies=lambda commit: ["## Summary\nNo waiver referenced here.\n"],
            )
            self.assertEqual(waived, [])

    def test_find_waived_fix_commits_fails_closed_on_lookup_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, sha = self._make_git_repo(Path(tmp), "fix: previous capture patch")
            waived = gate.find_waived_fix_commits(
                repo,
                [(sha, "fix: previous capture patch")],
                fetch_pr_bodies=lambda commit: None,
            )
            self.assertIsNone(waived)

    def test_find_waived_fix_commits_fails_closed_without_github_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, sha = self._make_git_repo(Path(tmp), "fix: previous capture patch")
            waived = gate.find_waived_fix_commits(
                repo,
                [(sha, "fix: previous capture patch")],
                github_repo="",
            )
            self.assertIsNone(waived)

    def test_recent_fix_commits_and_cli_integration(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()

            def run_git(*args: str) -> subprocess.CompletedProcess[str]:
                return subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            run_git("init")
            run_git("config", "user.email", "test@example.com")
            run_git("config", "user.name", "Test User")
            run_git("checkout", "-b", "main")
            live = repo / SENSITIVE_FILE
            live.parent.mkdir(parents=True)
            live.write_text("v1\n", encoding="utf-8")
            run_git("add", ".")
            run_git("commit", "-m", "feat: initial live capture")
            live.write_text("v2\n", encoding="utf-8")
            run_git("commit", "-am", "fix: correct capture assumption")
            live.write_text("v3\n", encoding="utf-8")
            run_git("commit", "-am", "fix(capture): remove stale frame")
            live.write_text("v4\n", encoding="utf-8")
            run_git("commit", "-am", "docs: annotate capture path")
            live.write_text("v5\n", encoding="utf-8")
            run_git("commit", "-am", "fix: guard capture race")
            run_git("tag", "base")

            commits = gate.recent_fix_commits_for_files(repo, "base", [SENSITIVE_FILE], limit=10)
            subjects = [subject for _, subject in commits]
            self.assertEqual(
                subjects,
                [
                    "fix: guard capture race",
                    "fix(capture): remove stale frame",
                    "fix: correct capture assumption",
                ],
            )
            for sha, _subject in commits:
                self.assertRegex(sha, r"^[0-9a-f]+$")

            self.assertEqual(
                gate.recent_fix_commits_for_files(repo, "missing-ref", [SENSITIVE_FILE]),
                [],
            )

            body_file = root / "pr_body.md"
            files_file = root / "changed_files.txt"
            files_file.write_text(SENSITIVE_FILE + "\n", encoding="utf-8")
            body_file.write_text(VALID_RECORDING_BODY, encoding="utf-8")

            failing = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--body-file",
                    str(body_file),
                    "--files-file",
                    str(files_file),
                    "--pr-title",
                    "fix: guard capture race",
                    "--head-ref",
                    "fix/guard-capture-race",
                    "--base-ref",
                    "base",
                    "--repo-root",
                    str(repo),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(failing.returncode, 1, failing.stderr)
            self.assertIn("Premise audit:", failing.stderr)

            body_file.write_text(
                VALID_RECORDING_BODY
                + "Premise audit: shared stale frame cache premise is fixed at the source\n",
                encoding="utf-8",
            )
            passing = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--body-file",
                    str(body_file),
                    "--files-file",
                    str(files_file),
                    "--pr-title",
                    "fix: guard capture race",
                    "--head-ref",
                    "fix/guard-capture-race",
                    "--base-ref",
                    "base",
                    "--repo-root",
                    str(repo),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(passing.returncode, 0, passing.stderr)
            self.assertIn("Live recording verification satisfied", passing.stdout)


if __name__ == "__main__":
    unittest.main()
