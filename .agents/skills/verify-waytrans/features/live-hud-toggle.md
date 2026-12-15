# Live HUD toggle

Live HUD toggle lets a user start background screen monitoring with a single hotkey or CLI invocation and cleanly stop the running instance on a second toggle or `--stop-live`.

## Sub-features

- `live-start` acquires `live.pid.lock`, writes `live.pid`, opens the Wayland overlay surface, and enters the polling loop.
- `live-toggle-stop` detects the active lock from a second `waytrans --live` invocation, sends `SIGTERM`, and prints `"Live translation stopped."`.
- `live-explicit-stop` stops the running instance via `waytrans --stop-live` and removes `live.pid`.

## How to get to it (user POV)

- Press the compositor live-mode hotkey (such as `Super+Alt+L`) or run `waytrans --live`.
- Trigger the same hotkey or command a second time to toggle off.
- Run `waytrans --stop-live` in a terminal.

## Driving it with control-waytrans

Preconditions:

- Read the printed `doctor` lines explicitly: it exits `0` even on `wayland: WARNING`, `tessdata: MISSING`, or `user_live_session: ACTIVE`. For this journey, confirm `binary: OK`, `tool.grim: OK`, `wayland: OK`, `tessdata: OK`, and `user_live_session: IDLE`.

- **Start live session.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh start-live --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/live.log" -- --zone bottom`. `start-live` prints `start-live ready pid=<pid>`, `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` matches `<pid>`, and `live.log` records `Live capture backend: grim (captures_own_overlay=true)`.
- **Confirm running lock.** Inspect `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid.lock` and copy `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` into `$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/live.pid.snapshot` so side-effect state survives cleanup.
- **Toggle off via second --live.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/toggle-off" -- --live --no-tray`. `exit_code.txt` is `0`, `stdout.txt` contains `Live translation stopped.`, and the original live PID exits.
- **Alternate stop entry (--stop-live).** Start a fresh live session with `start-live`, then run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh stop-live --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/live-hud-toggle/stop-live"`. `exit_code.txt` is `0`, `stdout.txt` contains `Live translation stopped.`, and `live.pid` is removed.

## Gotchas

- If `doctor` prints `wayland: WARNING (... socket ... not accessible)`, `wayland: WARNING (WAYLAND_DISPLAY is unset)`, or `user_live_session: ACTIVE`, `waytrans --live` cannot bind `WaylandLayerOverlay` or should not overlap the user screen. Report the exact unmet precondition rather than mocking `WaylandLayerOverlay`.
- `waytrans --live` defaults to `--capture-backend auto`, which tries `PipeWirePortalCapture` first and opens an interactive XDG Desktop Portal ScreenCast picker when no `portal_restore_token` exists in the isolated cache directory. `control-waytrans.sh start-live` sets `WAYTRANS_CAPTURE_BACKEND=grim` by default for non-interactive runs; pass `--capture-backend portal` or `--capture-backend auto` explicitly only when testing portal capture.
- `control-waytrans.sh start-live` already passes `--live --no-tray -V`; do not pass `--no-tray` in its extra args because clap rejects the duplicate. Pass `--no-tray` only when invoking `run-cli -- --live --no-tray` directly.
- `start-live` unsets ambient `RUST_LOG` and waits for `live.pid` plus `Live capture backend:`; overlay font loading runs right after. `--stop-live` and a second `--live` send `SIGTERM` and remove `live.pid`; `live.pid.lock` remains on disk and is unlocked once the process exits.
