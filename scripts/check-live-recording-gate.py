#!/usr/bin/env python3
"""Enforce live screen recording evidence on PRs that touch capture, OCR, or overlay rendering."""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from collections.abc import Callable
from pathlib import Path

SENSITIVE_PREFIXES = (
    "crates/waytrans-ocr/src/",
    "crates/waytrans-wayland/src/",
)
SENSITIVE_FILES = {
    "crates/waytrans-core/src/runtime.rs",
    "crates/waytrans-core/src/engine.rs",
    "crates/waytrans-core/src/settle.rs",
    "crates/waytrans-core/src/diff.rs",
    "crates/waytrans-core/src/tracking.rs",
    "crates/waytrans-core/src/layout.rs",
    "crates/waytrans-core/src/preprocess.rs",
}

FIX_SUBJECT_RE = re.compile(r"^fix(?:\([^)]*\))?!?:", re.IGNORECASE)
PREMISE_AUDIT_RE = re.compile(r"Premise audit:\s*(\S.{15,})", re.IGNORECASE)
RECORDING_URL_RE = re.compile(
    r"(https?://github\.com/user-attachments/assets/[A-Za-z0-9-]+|"
    r"https?://\S+\.(?:mp4|webm|mov|mkv|gif)(?:\?\S*)?|"
    r"<video\b[^>]*src=)",
    re.IGNORECASE,
)
CHECKED_RECORDING_BOX_RE = re.compile(
    r"^\s*-\s*\[[xX]\]\s*.*recording",
    re.IGNORECASE | re.MULTILINE,
)
NA_REASON_RE = re.compile(
    r"Live recording N/A:\s*(\S.{7,})",
    re.IGNORECASE,
)


def requires_live_recording(changed_files: list[str]) -> list[str]:
    matched: list[str] = []
    for raw in changed_files:
        path = raw.strip().lstrip("./")
        if not path:
            continue
        if path in SENSITIVE_FILES or path.startswith(SENSITIVE_PREFIXES):
            matched.append(path)
    return matched


def is_fix_pr(pr_title: str, head_ref: str) -> bool:
    if FIX_SUBJECT_RE.match(pr_title.strip()):
        return True
    ref = head_ref.strip().lower()
    return ref.startswith("fix/") or "/fix-" in ref or ref.startswith("fix-")


def recent_fix_commits_for_files(
    repo_root: Path,
    base_ref: str,
    files: list[str],
    limit: int = 10,
) -> list[tuple[str, str]]:
    if not base_ref or not files:
        return []
    command = [
        "git",
        "-C",
        str(repo_root),
        "log",
        "--no-merges",
        "-n",
        str(limit),
        "--format=%h%x1f%s",
        base_ref,
        "--",
        *files,
    ]
    try:
        result = subprocess.run(command, capture_output=True, text=True, check=False)
    except OSError:
        return []
    if result.returncode != 0:
        return []
    fix_commits: list[tuple[str, str]] = []
    for line in result.stdout.splitlines():
        if not line.strip():
            continue
        sha, separator, subject = line.partition("\x1f")
        if not separator:
            continue
        if FIX_SUBJECT_RE.match(subject.strip()):
            fix_commits.append((sha.strip(), subject.strip()))
    return fix_commits


def fetch_commit_pr_bodies(
    github_repo: str,
    sha: str,
    github_token: str = "",
) -> list[str] | None:
    url = f"https://api.github.com/repos/{github_repo}/commits/{sha}/pulls"
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "waytrans-live-recording-gate",
    }
    if github_token:
        headers["Authorization"] = f"Bearer {github_token}"
    request = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except (OSError, urllib.error.URLError, TimeoutError, ValueError):
        return None
    if not isinstance(payload, list):
        return None
    return [str(pr.get("body") or "") for pr in payload if isinstance(pr, dict)]


def commit_message_body(repo_root: Path, sha: str) -> str:
    try:
        result = subprocess.run(
            ["git", "-C", str(repo_root), "log", "-1", "--format=%B", sha],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return ""
    if result.returncode != 0:
        return ""
    return result.stdout


def find_waived_fix_commits(
    repo_root: Path,
    fix_commits: list[tuple[str, str]],
    github_repo: str = "",
    github_token: str = "",
    fetch_pr_bodies: Callable[[str], list[str] | None] | None = None,
) -> list[tuple[str, str]] | None:
    if not fix_commits:
        return []
    if fetch_pr_bodies is None and not github_repo:
        return None
    fetcher = fetch_pr_bodies or (
        lambda sha: fetch_commit_pr_bodies(github_repo, sha, github_token)
    )
    waived: list[tuple[str, str]] = []
    for sha, subject in fix_commits:
        if NA_REASON_RE.search(commit_message_body(repo_root, sha)):
            waived.append((sha, subject))
            continue
        bodies = fetcher(sha)
        if bodies is None:
            return None
        if any(NA_REASON_RE.search(body) for body in bodies):
            waived.append((sha, subject))
    return waived


def _matched_sample(matched: list[str]) -> str:
    sample = ", ".join(matched[:5])
    if len(matched) > 5:
        sample += f" (+{len(matched) - 5} more)"
    return sample


def _recent_fix_summary(recent_fixes: list[tuple[str, str]], limit: int = 4) -> str:
    lines = []
    for sha, subject in recent_fixes[:limit]:
        lines.append(f"  - {sha} {subject}")
    if len(recent_fixes) > limit:
        lines.append(f"  - (+{len(recent_fixes) - limit} more)")
    return "\n".join(lines)


def validate_pr_body(
    pr_body: str,
    changed_files: list[str],
    pr_title: str = "",
    head_ref: str = "",
    recent_fix_commits: list[tuple[str, str]] | None = None,
    recent_waived_commits: list[tuple[str, str]] | None = None,
) -> tuple[bool, str]:
    matched = requires_live_recording(changed_files)
    if not matched:
        return True, "No live capture, OCR, or overlay files changed; live recording gate skipped."

    recent_fixes = list(recent_fix_commits or [])
    fix_pr = is_fix_pr(pr_title, head_ref)
    sample = _matched_sample(matched)

    if fix_pr and len(recent_fixes) >= 2 and not PREMISE_AUDIT_RE.search(pr_body):
        return (
            False,
            f"PR touches live UI/capture/OCR paths ({sample}) and follows "
            f"{len(recent_fixes)} recent fix commit(s):\n"
            + _recent_fix_summary(recent_fixes)
            + "\nError: stop patching the same assumption and add "
            "'Premise audit: <shared premise tested and why this fixes the root cause>' "
            "to the PR body.",
        )

    na_match = NA_REASON_RE.search(pr_body)
    if na_match:
        waived_commits = (
            recent_fixes
            if recent_waived_commits is None
            else list(recent_waived_commits)
        )
        if fix_pr and len(waived_commits) >= 1:
            return (
                False,
                f"PR touches live UI/capture/OCR paths ({sample}) and follows "
                f"{len(waived_commits)} recent fix commit(s):\n"
                + _recent_fix_summary(waived_commits)
                + "\nError: consecutive 'Live recording N/A' waivers on bug fixes "
                "touching live capture/OCR/overlay files are blocked. Attach a live "
                "screen recording URL plus a checked '- [x] ... recording ...' box.",
            )
        return True, f"Live recording explicitly waived ({na_match.group(1).strip()})."

    has_url = bool(RECORDING_URL_RE.search(pr_body))
    has_checked_box = bool(CHECKED_RECORDING_BOX_RE.search(pr_body))

    missing: list[str] = []
    if not has_url:
        missing.append(
            "a live screen recording attachment/URL (.mp4/.webm/.mov/.gif or GitHub user-attachments asset)"
        )
    if not has_checked_box:
        missing.append("a checked '- [x] ... recording ...' verification box")

    if missing:
        return (
            False,
            f"PR touches live UI/capture/OCR paths ({sample}) but is missing "
            + " and ".join(missing)
            + ". Attach a live recording in the PR body or provide 'Live recording N/A: <reason>'.",
        )

    return True, f"Live recording verification satisfied for {len(matched)} UI/capture/OCR file(s)."


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="check-live-recording-gate.py",
        description="Verify PR body includes live recording evidence when capture/OCR/overlay files change.",
    )
    parser.add_argument(
        "--body-file",
        type=Path,
        required=True,
        help="Path to a file containing the PR description markdown.",
    )
    parser.add_argument(
        "--files-file",
        type=Path,
        required=True,
        help="Path to a newline-delimited list of changed repository file paths.",
    )
    parser.add_argument("--pr-title", default="", help="Pull request title.")
    parser.add_argument("--head-ref", default="", help="Pull request head branch name.")
    parser.add_argument("--base-ref", default="", help="Base git ref used to inspect recent fix commits.")
    parser.add_argument("--repo-root", type=Path, default=None, help="Repository root for git history lookup.")
    parser.add_argument("--github-repo", default="", help="GitHub repository slug for prior PR waiver lookup.")
    args = parser.parse_args()

    body = args.body_file.read_text(encoding="utf-8") if args.body_file.is_file() else ""
    files = (
        args.files_file.read_text(encoding="utf-8").splitlines()
        if args.files_file.is_file()
        else []
    )
    matched = requires_live_recording(files)
    recent_fixes: list[tuple[str, str]] | None = None
    recent_waived: list[tuple[str, str]] | None = None
    repo_root = args.repo_root or Path.cwd()
    if args.base_ref and matched:
        recent_fixes = recent_fix_commits_for_files(
            repo_root,
            args.base_ref,
            matched,
            limit=10,
        )
    if recent_fixes and args.github_repo:
        recent_waived = find_waived_fix_commits(
            repo_root,
            recent_fixes,
            github_repo=args.github_repo,
            github_token=os.environ.get("GITHUB_TOKEN", ""),
        )
    ok, message = validate_pr_body(
        body,
        files,
        pr_title=args.pr_title,
        head_ref=args.head_ref,
        recent_fix_commits=recent_fixes,
        recent_waived_commits=recent_waived,
    )
    stream = sys.stdout if ok else sys.stderr
    print(message, file=stream)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
