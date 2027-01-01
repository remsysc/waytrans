from pathlib import Path
import re
import unittest


REPO_ROOT = Path(__file__).resolve().parent.parent


class CiGatesParityTest(unittest.TestCase):
    def test_pr_ci_uses_discovery_and_covers_binary_cli_crate(self) -> None:
        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn(
            'python3 -m unittest discover -s tests -p "test_*.py"',
            ci_yml,
            "ci.yml must discover all Python gate tests instead of listing a subset",
        )
        self.assertIn(
            "cargo test -p waytrans-cli",
            ci_yml,
            "ci.yml must run waytrans-cli contract and policy tests on PRs",
        )
        self.assertIn(
            "validate.sh --strict-fixtures",
            ci_yml,
            "ci.yml must run strict workspace validation",
        )

    def test_validate_script_enforces_dead_code_and_binary_crate_tests(self) -> None:
        script = (
            REPO_ROOT
            / ".agents"
            / "skills"
            / "validate-waytrans"
            / "scripts"
            / "validate.sh"
        ).read_text(encoding="utf-8")
        self.assertIn(
            'RUSTFLAGS="-D dead_code" cargo check --workspace --bins --lib',
            script,
            "validate.sh must deny dead_code on non-test builds",
        )
        self.assertIn(
            "cargo test --workspace --lib --bins",
            script,
            "validate.sh must test binary crates alongside libraries",
        )
        self.assertIsNone(
            re.search(r"cargo test --workspace --lib\s*$", script, flags=re.MULTILINE),
            "validate.sh must not run --lib without --bins",
        )

    def test_verify_gates_fails_closed_on_zero_tests_and_idle_cpu(self) -> None:
        script = (REPO_ROOT / "scripts" / "verify_gates.sh").read_text(encoding="utf-8")
        self.assertNotIn(
            "drops_3000ms_delayed_translation_after_scene_clear_under_250ms",
            script,
            "verify_gates.sh must not keep zero-match test filters",
        )
        self.assertIn(
            "test result: ok\\. [1-9][0-9]* passed",
            script,
            "verify_gates.sh must assert non-zero executed tests",
        )
        self.assertIn(
            "if cpu_pct >= 2.0:",
            script,
            "verify_gates.sh must enforce the documented 2.0% idle CPU limit",
        )

    def test_all_crates_are_registered_in_workspace(self) -> None:
        cargo_toml = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
        disk_crates = sorted(
            p.name for p in (REPO_ROOT / "crates").iterdir() if (p / "Cargo.toml").is_file()
        )
        self.assertTrue(disk_crates, "expected workspace crates under crates/")
        for crate in disk_crates:
            self.assertIn(
                f'"crates/{crate}"',
                cargo_toml,
                f"crates/{crate} must be listed in workspace members",
            )


if __name__ == "__main__":
    unittest.main()
