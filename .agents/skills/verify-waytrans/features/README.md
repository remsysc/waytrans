# Waytrans verification map

This directory is the maintained source for verifying the user-facing behavior of `waytrans`. Read this index before driving the app, then follow the matching feature file.

## Baseline preconditions

- Set `RUN_ID`, `WAYTRANS_VERIFY_RUN_DIR=/tmp/waytrans-verify-$RUN_ID`, and `WAYTRANS_VERIFY_EVIDENCE_DIR=/tmp/waytrans-evidence-$RUN_ID`.
- Build `target/debug/waytrans` with `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh build`.
- Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh doctor` and confirm `binary: OK` and `tool.python3: OK` (plus `wayland: OK` and `ext-copy: OK` for live `ext-copy` drives, or `tool.grim: OK` for oneshot and `waytrans-shot`).
- Never drive a user live instance in `~/.cache/waytrans/live.pid`. If `doctor` reports `user_live_session: ACTIVE`, stop and report that precondition instead of killing the user process.

## Driving conventions

- Start each recipe from a clean `WAYTRANS_VERIFY_RUN_DIR`.
- Treat every command and flag as literal.
- Run CLI commands through `control-waytrans.sh run-cli`.
- Run live HUD sessions through `control-waytrans.sh start-live` and `control-waytrans.sh stop-live`.
- Run `control-waytrans.sh cleanup` after every pass or failure. Never delete `WAYTRANS_VERIFY_EVIDENCE_DIR` during cleanup.

## Proof and skip reporting

- Capture the command, stdout, stderr, and exit code for every CLI invocation.
- Capture debug logs (`-V`), side-effect files (`live.pid`, `translations.json`), and mock HTTP request logs where applicable.
- Record the feature ID and entry point alongside every artifact under `$WAYTRANS_VERIFY_EVIDENCE_DIR`.
- Report any blocked entry point (such as an unreachable Wayland socket in a sandbox) with the exact command and unmet precondition. Never report a skipped path as verified through another path.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses four H2 sections in this order.

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with control-waytrans` starts with `Preconditions:` and uses labeled bullets pairing each action with an exact command and observable result.
4. `Gotchas` lists traps that can invalidate a run.

## Features

- [CLI flags and validation](./cli-flags-and-validation.md) covers version, help, invalid argument bounds, and idle `--stop-live` behavior.
- [Live HUD toggle](./live-hud-toggle.md) covers starting `--live`, single-instance lock enforcement, and toggling off cleanly.
- [Async LLM and glossary](./async-llm-and-glossary.md) covers non-blocking delayed OpenAI/Ollama translation, glossary injection, and cache persistence.
- [OCR fixture accuracy](./ocr-fixture-accuracy.md) covers Japanese line extraction, masking, and blank-room rejection across game PNG fixtures.
- [Headless parallel live playtest](./headless-parallel-live-playtest.md) covers running apps and isolated `waytrans --live` sidecars in parallel on headless Hyprland outputs with keyboard/mouse input, layer-shell inspection, and screenshot capture via `waytrans-shot`.
