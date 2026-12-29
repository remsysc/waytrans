# Live HUD toggle

Live HUD toggle lets a user start background screen monitoring with a single hotkey or CLI invocation, optionally target a specific window or trace commits via `WAYTRANS_TRACE`, and cleanly stop the running instance on a second toggle or `--stop-live`.

## Sub-features

- `live-start` acquires `live.pid.lock`, writes `live.pid`, opens an isolated capture backend (`ext-copy` or `portal`, or quarantined `composited` with `--allow-composited`), creates the Wayland overlay surface, and enters the live loop.
- `live-toggle-stop` detects the active lock from a second `waytrans --live` invocation, sends `SIGTERM`, and prints `"Live translation stopped."`.
- `live-explicit-stop` stops the running instance via `waytrans --stop-live` and removes `live.pid`.
- `live-trace-verify` records hash-only `WAYTRANS_TRACE` JSONL events (`plan_emitted`, `overlay_commit`, `ocr_observed`, `translation_requested`, `translation_completed`, `slot_evicted`) and checks them with `scripts/check-recording-trace.py`.

## How to get to it (user POV)

- Press the compositor live-mode hotkey (such as `Super+Alt+L`) or run `waytrans --live` (optionally with `--window <id|app_id|title>` or `--manual-scan`).
- Trigger the same hotkey or command a second time to toggle off.
- Run `waytrans --stop-live` in a terminal.

## Driving it with control-waytrans

Preconditions:

- Read the printed `control-waytrans.sh doctor` lines explicitly: the wrapper exits `0` even on `wayland: WARNING`, `ext-copy: FAIL`, `tessdata: MISSING`, or `user_live_session: ACTIVE` (whereas `waytrans --doctor` itself prints `wayland: OK|FAIL`, `ext-copy: OK|FAIL`, `hyprland-ipc:`, `hyprland-events:`, and `ocr:`). For this journey, confirm `binary: OK`, `wayland: OK`, `ext-copy: OK`, `tessdata: OK`, `user_live_session: IDLE`, and at least one open toplevel window in `waytrans --list-windows`.

- **Start live session.** Run `WAYTRANS_TRACE="$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/trace.jsonl" ./.agents/skills/verify-waytrans/scripts/control-waytrans.sh start-live --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/live.log" -- --zone bottom`. `start-live` prints `start-live ready pid=<pid>`, `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` matches `<pid>`, and `live.log` records `Live capture backend: ext-copy (trust=Isolated)`.
- **Confirm running lock.** Inspect `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid.lock` and copy `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` into `$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/live.pid.snapshot` so side-effect state survives cleanup.
- **Toggle off via second --live.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/toggle-off" -- --live --no-tray`. `exit_code.txt` is `0`, `stdout.txt` contains `Live translation stopped.`, and the original live PID exits.
- **Alternate stop entry (--stop-live).** Start a fresh live session with `start-live`, then run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh stop-live --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/stop-live"`. `exit_code.txt` is `0`, `stdout.txt` contains `Live translation stopped.`, and `live.pid` is removed.
- **Validate trace (when written).** If `trace.jsonl` is non-empty, run `python3 scripts/check-recording-trace.py --trace "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/trace.jsonl" --json` and confirm `"ok": true`.
- **Negative check (composited quarantine).** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/composited-denied" -- --live --no-tray --capture-backend composited --zone all`. `exit_code.txt` is `1` and `stderr.txt` mentions `--allow-composited`.

## Gotchas

- If `control-waytrans.sh doctor` prints `wayland: WARNING`, `ext-copy: FAIL`, or `user_live_session: ACTIVE`, `waytrans --live` cannot bind `ext-copy` / `WaylandLayerOverlay` or should not overlap the user screen. Report the exact unmet precondition rather than mocking `WaylandLayerOverlay`.
- `waytrans --live` defaults to `--capture-backend auto`, which tries `ext-copy` first and falls back to window-only `portal` (never silently to `composited`). `control-waytrans.sh start-live` sets `WAYTRANS_CAPTURE_BACKEND=ext-copy` by default for non-interactive runs; pass `--capture-backend portal`, `--capture-backend auto`, or `--capture-backend composited --allow-composited` together with a valid safety mode (`--no-overlay`, `--manual-scan`, or `--non-overlapping` with `--zone bottom`/`--region`) when testing those backends.
- When `--window` is omitted, `ext-copy` prioritizes the currently focused window over background profile-matched windows. Pass `--window <identifier|app_id|title>` to pin a specific window.
- `control-waytrans.sh start-live` already passes `--live --no-tray -V`; do not pass `--no-tray` in its extra args because clap rejects the duplicate. Pass `--no-tray` only when invoking `run-cli -- --live --no-tray` directly.
- `start-live` unsets ambient `RUST_LOG` and waits for `live.pid` plus `Live capture backend:`; overlay font loading runs right after. `--stop-live` and a second `--live` send `SIGTERM` and remove `live.pid`; `live.pid.lock` remains on disk and is unlocked once the process exits.
