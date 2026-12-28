---
name: verify-waytrans
description: >-
  Launch, doctor, drive, and verify user-facing behavior of waytrans on Linux Wayland
  (CLI flags, live HUD toggle and single-instance locking, mock LLM and glossary caching, and OCR fixtures).
  Use when asked to prove waytrans works end-to-end or before shipping behavioral changes.
---

# Verify waytrans

Drive the compiled `waytrans` binary in isolated XDG directories so verification runs never overwrite the user's `~/.cache/waytrans/translations.json` or collide with an active user live session.

## Launch

Set a unique `RUN_ID` for isolated scratch state (`RUN_DIR`) and durable proof artifacts (`EVIDENCE_DIR`), then build the debug binary.

```bash
export RUN_ID="$(date +%s)-$$"
export WAYTRANS_VERIFY_RUN_DIR="/tmp/waytrans-verify-$RUN_ID"
export WAYTRANS_VERIFY_EVIDENCE_DIR="/tmp/waytrans-evidence-$RUN_ID"
./.agents/skills/verify-waytrans/scripts/control-waytrans.sh build
```

For short-lived CLI checks, `control-waytrans.sh run-cli` launches `target/debug/waytrans` with `XDG_CACHE_HOME=$WAYTRANS_VERIFY_RUN_DIR/cache` and `XDG_CONFIG_HOME=$WAYTRANS_VERIFY_RUN_DIR/config`. For live HUD runs, `control-waytrans.sh start-live` already passes `--live --no-tray -V`; do not pass `--no-tray` again in extra args. It unsets ambient `RUST_LOG`, sets `WAYTRANS_CAPTURE_BACKEND=ext-copy` by default (explicit `--capture-backend` flags or `WAYTRANS_CAPTURE_BACKEND` overrides still win), and waits until `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` matches the spawned PID and `Live capture backend:` appears in the log.

## Doctor

Run the read-only health check before driving any journey, or whenever behavior looks wrong.

```bash
./.agents/skills/verify-waytrans/scripts/control-waytrans.sh doctor
```

Verify these signals in `doctor` output before running live HUD journeys.
- `binary: OK` reports the expected `CARGO_PKG_VERSION` and git build ID.
- `tool.python3` reports `OK` (`tool.grim` is additionally required for oneshot capture and `waytrans-shot`).
- `wayland: OK` confirms `WAYLAND_DISPLAY` and its runtime socket are reachable from this shell.
- `ext-copy: OK` confirms required Wayland `ext-image-copy-capture-v1` and `ext-foreign-toplevel-list-v1` globals are advertised (reported via `waytrans --doctor`).
- `tessdata: OK` points to a real `jpn.traineddata` file larger than 100 KB.
- `libtesseract: OK` confirms `libtesseract.so.5` or `libtesseract.so` is loadable for Tesseract OCR checks.
- `user_live_session: IDLE` confirms no personal `waytrans --live` session holds the screen.
- `doctor` exits non-zero only if `binary` or `python3` is missing. Always inspect the printed `wayland`, `ext-copy`, `tool.grim`, `tessdata`, `libtesseract`, and `user_live_session` lines.

## Drive

Read [the feature map](./features/README.md) first, then follow the exact recipe in the target feature file using `control-waytrans.sh`.

- Drive CLI flags, `--doctor`, `--list-windows`, and validation errors through `control-waytrans.sh run-cli --out <dir> -- <flags...>`.
- Drive delayed OpenAI or Ollama responses through `control-waytrans.sh mock-llm` pointed at `127.0.0.1:<port>`.
- Drive live HUD startup, `WAYTRANS_TRACE` recording verification (`scripts/check-recording-trace.py`), and shutdown through `control-waytrans.sh start-live` and `control-waytrans.sh stop-live`.
- Drive parallel headless GUI apps, isolated `waytrans --live` sidecars, and interactive keyboard/mouse playtests through `target/debug/waytrans-shot` (`cargo build -p waytrans-shot`; see [headless-parallel-live-playtest.md](./features/headless-parallel-live-playtest.md)).
- Drive OCR accuracy checks against `tests/fixtures/` through `./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench` or `cargo test -p waytrans-ocr --test fixtures_test`.

## Evidence

Save every proof artifact under `$WAYTRANS_VERIFY_EVIDENCE_DIR/<feature-id>/` and never inside `$WAYTRANS_VERIFY_RUN_DIR`.

- Record the exact command, stdout, stderr, and exit code for every CLI drive (`command.txt`, `stdout.txt`, `stderr.txt`, `exit_code.txt`).
- Capture debug logs (`-V`), mock HTTP request logs, and side-effect snapshots (`live.pid`, `translations.json`) alongside visible outputs.
- Drive the real user path instead of test-only endpoints, use `mock-llm` only at the external OpenAI HTTP boundary, and never claim a skipped entry point passed through a different path.

## Cleanup

Always run cleanup after finishing or after any failed attempt so no background `waytrans` or `mock-llm` processes remain stranded.

```bash
./.agents/skills/verify-waytrans/scripts/control-waytrans.sh cleanup
```

`cleanup` terminates only the PIDs recorded in `$WAYTRANS_VERIFY_RUN_DIR/*.pid`, deletes `$WAYTRANS_VERIFY_RUN_DIR`, and leaves `$WAYTRANS_VERIFY_EVIDENCE_DIR` intact. Never run `pkill waytrans` or touch `~/.cache/waytrans/`.

## Helpers

All operations run through [control-waytrans.sh](./scripts/control-waytrans.sh).

- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh build` compiles `target/debug/waytrans`.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh doctor` checks binary, tools, Wayland socket, `tessdata`, `libtesseract`, and user session state.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out <dir> -- <args...>` runs `waytrans` in isolated XDG dirs and records stdout, stderr, command, and exit code.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh mock-llm --port <port> --delay-ms <ms> --translation <text> --log <file>` serves local `/v1/chat/completions` JSON responses, matches `Lines to translate (N):` in the request body to return an N-element `translations` array, and logs every request.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh start-live --log <file> -- [args...]` starts an isolated live HUD process and waits for `live.pid` and `Live capture backend:`.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh stop-live --out <dir>` runs `waytrans --stop-live` in isolated XDG dirs and confirms process exit.
- `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh cleanup` terminates spawned PIDs and removes `$WAYTRANS_VERIFY_RUN_DIR`.
