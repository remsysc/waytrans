import importlib.util
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent.parent / "scripts" / "bump-version.py"
SPEC = importlib.util.spec_from_file_location("bump_version", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
bump_version = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bump_version)


class BumpVersionTests(unittest.TestCase):
    def test_extract_release_notes(self) -> None:
        changelog = "## [Unreleased]\n\n## [1.2.3] - 2026-01-01\n\n### Added\n- Feature\n\n## [1.2.2]\n- Previous\n"
        self.assertEqual(
            bump_version.extract_release_notes(changelog, "1.2.3"),
            "### Added\n- Feature",
        )
        self.assertEqual(bump_version.extract_release_notes(changelog, "9.9.9"), "")

    def test_check_tag_sync(self) -> None:
        cargo = '[workspace.package]\nversion = "1.2.3"\n'
        changelog = "## [1.2.3] - 2026-01-01\n\n- Released\n"
        self.assertEqual(bump_version.check_tag_sync("v1.2.3", cargo, changelog), "1.2.3")
        with self.assertRaises(ValueError):
            bump_version.check_tag_sync("1.2.3", cargo, changelog)
        with self.assertRaises(ValueError):
            bump_version.check_tag_sync("v1.2.4", cargo, changelog)

    def test_has_unreleased_entries(self) -> None:
        self.assertTrue(bump_version.has_unreleased_entries("## [Unreleased]\n\n- Change\n"))
        self.assertFalse(bump_version.has_unreleased_entries("## [Unreleased]\n\n## [1.0.0]\n"))

    def test_computes_prerelease_and_stable_transitions(self) -> None:
        alpha2 = bump_version.parse_semver("1.0.0-alpha.2")
        self.assertEqual(str(bump_version.compute_next(alpha2, "prerelease")), "1.0.0-alpha.3")
        self.assertEqual(str(bump_version.compute_next(alpha2, "release")), "1.0.0")
        self.assertEqual(str(bump_version.compute_next(alpha2, "1.0.0-beta.1")), "1.0.0-beta.1")

        stable = bump_version.parse_semver("1.0.0")
        self.assertEqual(str(bump_version.compute_next(stable, "patch")), "1.0.1")
        self.assertEqual(str(bump_version.compute_next(stable, "minor")), "1.1.0")
        self.assertEqual(str(bump_version.compute_next(stable, "major")), "2.0.0")
        self.assertEqual(str(bump_version.compute_next(stable, "prerelease")), "1.0.1-alpha.1")

    def test_rejects_downgrade_or_release_from_stable(self) -> None:
        alpha2 = bump_version.parse_semver("1.0.0-alpha.2")
        with self.assertRaises(ValueError):
            bump_version.compute_next(alpha2, "1.0.0-alpha.2")
        with self.assertRaises(ValueError):
            bump_version.compute_next(alpha2, "1.0.0-alpha.1")

        stable = bump_version.parse_semver("1.0.0")
        with self.assertRaises(ValueError):
            bump_version.compute_next(stable, "release")

    def test_updates_cargo_toml_and_changelog_and_prd(self) -> None:
        cargo = '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "1.0.0-alpha.2"\nedition = "2021"\n'
        self.assertEqual(bump_version.read_workspace_version(cargo), "1.0.0-alpha.2")
        updated_cargo = bump_version.update_cargo_toml_text(cargo, "1.0.0-alpha.3")
        self.assertEqual(bump_version.read_workspace_version(updated_cargo), "1.0.0-alpha.3")

        changelog = "# Changelog\n\n## [Unreleased]\n\n- Added feature\n"
        updated_log = bump_version.update_changelog_text(changelog, "1.0.0-alpha.3", "2026-12-12")
        self.assertIn("## [Unreleased]\n\n## [1.0.0-alpha.3] - 2026-12-12", updated_log)

        prd = "- **Status:** Active (aligned with Rust v2 workspace `1.0.0-alpha.2`)\n"
        updated_prd = bump_version.update_prd_text(prd, "1.0.0-alpha.3")
        self.assertIn("Rust v2 workspace `1.0.0-alpha.3`", updated_prd)


if __name__ == "__main__":
    unittest.main()
