#!/usr/bin/env python3
"""Bump waytrans workspace SemVer in Cargo.toml, CHANGELOG.md, and docs/PRD.md."""
from __future__ import annotations

import argparse
import datetime
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CARGO_TOML = ROOT / "Cargo.toml"
CHANGELOG_FILE = ROOT / "CHANGELOG.md"
PRD_FILE = ROOT / "docs" / "PRD.md"

SEMVER_RE = re.compile(
    r"^(\d+)\.(\d+)\.(\d+)(?:-([a-zA-Z]+)\.(\d+))?$"
)
WORKSPACE_VERSION_RE = re.compile(
    r'(\[workspace\.package\][^\[]*?^version\s*=\s*")([^"]+)(")',
    re.MULTILINE | re.DOTALL,
)
PRD_VERSION_RE = re.compile(r"(Rust v2 workspace `)([^`]+)(`)")


class SemVer:
    def __init__(
        self,
        major: int,
        minor: int,
        patch: int,
        pre_label: str | None = None,
        pre_num: int | None = None,
    ) -> None:
        self.major = major
        self.minor = minor
        self.patch = patch
        self.pre_label = pre_label
        self.pre_num = pre_num

    def __str__(self) -> str:
        base = f"{self.major}.{self.minor}.{self.patch}"
        if self.pre_label is not None and self.pre_num is not None:
            return f"{base}-{self.pre_label}.{self.pre_num}"
        return base

    def sort_key(self) -> tuple[int, int, int, int, str, int]:
        is_release = 1 if self.pre_label is None else 0
        return (
            self.major,
            self.minor,
            self.patch,
            is_release,
            self.pre_label or "",
            self.pre_num or 0,
        )

    def __le__(self, other: SemVer) -> bool:
        return self.sort_key() <= other.sort_key()

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, SemVer):
            return NotImplemented
        return self.sort_key() == other.sort_key()


def parse_semver(raw: str) -> SemVer:
    match = SEMVER_RE.match(raw.strip())
    if not match:
        raise ValueError(
            f"invalid SemVer '{raw}'; expected MAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH-label.N"
        )
    major, minor, patch = int(match.group(1)), int(match.group(2)), int(match.group(3))
    pre_label = match.group(4)
    pre_num = int(match.group(5)) if match.group(5) is not None else None
    return SemVer(major, minor, patch, pre_label, pre_num)


def compute_next(current: SemVer, target: str) -> SemVer:
    if target == "prerelease":
        if current.pre_label is not None and current.pre_num is not None:
            return SemVer(
                current.major,
                current.minor,
                current.patch,
                current.pre_label,
                current.pre_num + 1,
            )
        return SemVer(current.major, current.minor, current.patch + 1, "alpha", 1)
    if target == "release":
        if current.pre_label is None:
            raise ValueError(f"version {current} is already a stable release")
        return SemVer(current.major, current.minor, current.patch)
    if target == "patch":
        return SemVer(current.major, current.minor, current.patch + 1)
    if target == "minor":
        return SemVer(current.major, current.minor + 1, 0)
    if target == "major":
        return SemVer(current.major + 1, 0, 0)

    parsed = parse_semver(target)
    if parsed <= current:
        raise ValueError(
            f"target version {parsed} must be greater than current version {current}"
        )
    return parsed


def read_workspace_version(cargo_text: str) -> str:
    match = WORKSPACE_VERSION_RE.search(cargo_text)
    if not match:
        raise ValueError("Cargo.toml is missing [workspace.package] version")
    return match.group(2)


def update_cargo_toml_text(cargo_text: str, new_version: str) -> str:
    if not WORKSPACE_VERSION_RE.search(cargo_text):
        raise ValueError("Cargo.toml is missing [workspace.package] version")
    return WORKSPACE_VERSION_RE.sub(rf"\g<1>{new_version}\g<3>", cargo_text, count=1)


def update_changelog_text(text: str, new_version: str, release_date: str) -> str:
    marker = "## [Unreleased]"
    if marker not in text:
        raise ValueError("CHANGELOG.md is missing an '## [Unreleased]' section")
    if f"## [{new_version}]" in text:
        raise ValueError(f"CHANGELOG.md already contains version {new_version}")
    replacement = f"{marker}\n\n## [{new_version}] - {release_date}"
    return text.replace(marker, replacement, 1)


def extract_release_notes(changelog_text: str, version: str) -> str:
    match = re.search(
        rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|\Z)",
        changelog_text,
        re.MULTILINE | re.DOTALL,
    )
    return match.group(1).strip() if match else ""


def has_unreleased_entries(changelog_text: str) -> bool:
    match = re.search(
        r"^## \[Unreleased\][^\n]*\n(.*?)(?=^## \[|\Z)",
        changelog_text,
        re.MULTILINE | re.DOTALL,
    )
    return bool(match and match.group(1).strip())


def check_tag_sync(tag: str, cargo_text: str, changelog_text: str) -> str:
    if not tag.startswith("v"):
        raise ValueError(f"tag '{tag}' must start with 'v'")
    version = tag[1:]
    parse_semver(version)
    if version != read_workspace_version(cargo_text):
        raise ValueError(
            f"tag version {version} does not match Cargo.toml version {read_workspace_version(cargo_text)}"
        )
    if not extract_release_notes(changelog_text, version):
        raise ValueError(f"CHANGELOG.md is missing a non-empty section for {version}")
    return version


def update_prd_text(text: str, new_version: str) -> str:
    return PRD_VERSION_RE.sub(rf"\g<1>{new_version}\g<3>", text, count=1)


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="bump-version.py",
        description="Bump workspace version in Cargo.toml, promote [Unreleased] in CHANGELOG.md, and sync docs/PRD.md.",
    )
    parser.add_argument(
        "target",
        nargs="?",
        help="Bump type (prerelease, release, patch, minor, major) or explicit SemVer (X.Y.Z or X.Y.Z-alpha.N)",
    )
    utility = parser.add_mutually_exclusive_group()
    utility.add_argument("--check-tag", metavar="TAG")
    utility.add_argument("--extract-notes", metavar="VERSION")
    parser.add_argument("--allow-empty-changelog", action="store_true")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned version change without modifying files or creating tags",
    )
    parser.add_argument(
        "--tag",
        action="store_true",
        help="Create an annotated git tag v<version> after updating files",
    )
    args = parser.parse_args()

    if args.check_tag or args.extract_notes:
        if args.target:
            parser.error("utility modes cannot be combined with a bump target")
        try:
            changelog_text = CHANGELOG_FILE.read_text(encoding="utf-8")
            if args.check_tag:
                version = check_tag_sync(
                    args.check_tag,
                    CARGO_TOML.read_text(encoding="utf-8"),
                    changelog_text,
                )
                print(version)
            else:
                notes = extract_release_notes(changelog_text, args.extract_notes)
                if not notes:
                    raise ValueError(
                        f"CHANGELOG.md is missing a non-empty section for {args.extract_notes}"
                    )
                print(notes)
        except (OSError, ValueError) as exc:
            print(f"error: {exc}", file=sys.stderr)
            sys.exit(1)
        return

    if not args.target:
        parser.error("target is required unless using --check-tag or --extract-notes")

    try:
        cargo_text = CARGO_TOML.read_text(encoding="utf-8")
        current_str = read_workspace_version(cargo_text)
        current_ver = parse_semver(current_str)
        next_ver = compute_next(current_ver, args.target)
        next_str = str(next_ver)
        today = datetime.date.today().isoformat()
        new_cargo = update_cargo_toml_text(cargo_text, next_str)
        changelog_text = CHANGELOG_FILE.read_text(encoding="utf-8")
        if not args.allow_empty_changelog and not has_unreleased_entries(changelog_text):
            raise ValueError(
                "CHANGELOG.md [Unreleased] section is empty; add entries or pass --allow-empty-changelog"
            )
        new_changelog = update_changelog_text(changelog_text, next_str, today)
        new_prd = (
            update_prd_text(PRD_FILE.read_text(encoding="utf-8"), next_str)
            if PRD_FILE.is_file()
            else None
        )
    except (OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        sys.exit(1)

    if args.dry_run:
        print(f"dry-run: {current_str} -> {next_str} ({today})")
        return

    CARGO_TOML.write_text(new_cargo, encoding="utf-8")
    CHANGELOG_FILE.write_text(new_changelog, encoding="utf-8")
    if new_prd is not None:
        PRD_FILE.write_text(new_prd, encoding="utf-8")
    print(f"bumped {current_str} -> {next_str}")

    if args.tag:
        tag_name = f"v{next_str}"
        res = subprocess.run(
            ["git", "tag", "-a", tag_name, "-m", f"Release {tag_name}"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            print(
                f"error: failed to create tag {tag_name}: {res.stderr.strip()}",
                file=sys.stderr,
            )
            sys.exit(1)
        print(f"created git tag {tag_name}")


if __name__ == "__main__":
    main()
