#!/usr/bin/env python3
"""Enforce live screen recording evidence on PRs that touch capture, OCR, or overlay rendering."""
from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

SENSITIVE_PREFIXES = (
    "crates/waytrans-ocr/src/",
    "crates/waytrans-wayland/src/",
    "crates/waytrans-windows/src/",
)
SENSITIVE_FILES = {
    "crates/waytrans-core/src/live.rs",
    "crates/waytrans-core/src/diff.rs",
    "crates/waytrans-core/src/tracking.rs",
    "crates/waytrans-core/src/layout.rs",
    "crates/waytrans-core/src/preprocess.rs",
}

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


def validate_pr_body(pr_body: str, changed_files: list[str]) -> tuple[bool, str]:
    matched = requires_live_recording(changed_files)
    if not matched:
        return True, "No live capture, OCR, or overlay files changed; live recording gate skipped."

    na_match = NA_REASON_RE.search(pr_body)
    if na_match:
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
        sample = ", ".join(matched[:5])
        if len(matched) > 5:
            sample += f" (+{len(matched) - 5} more)"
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
    args = parser.parse_args()

    body = args.body_file.read_text(encoding="utf-8") if args.body_file.is_file() else ""
    files = (
        args.files_file.read_text(encoding="utf-8").splitlines()
        if args.files_file.is_file()
        else []
    )
    ok, message = validate_pr_body(body, files)
    stream = sys.stdout if ok else sys.stderr
    print(message, file=stream)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
