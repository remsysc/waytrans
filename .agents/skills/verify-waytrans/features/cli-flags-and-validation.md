# CLI flags and validation

CLI flags and validation let a user inspect build metadata and help, fail fast on out-of-range numeric flags, and query stop behavior when no live session exists.

## Sub-features

- `cli-version` prints the semantic version and git build stamp.
- `cli-help` prints all supported flags and defaults.
- `cli-bounds-interval` rejects `--interval` below `0.05` with exit code `2`.
- `cli-bounds-psm` rejects `--psm` outside `0..=13` with exit code `2`.
- `cli-stop-idle` prints `"No active live translation session found."` and exits `0` when no live PID exists.

## How to get to it (user POV)

- Run `waytrans -v` or `waytrans --version` in a terminal.
- Run `waytrans -h` or `waytrans --help` in a terminal.
- Run `waytrans --interval <value>` or `waytrans --psm <value>` with invalid numbers.
- Run `waytrans --stop-live` when no live HUD process is active.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh build` succeeded and `control-waytrans.sh doctor` reports `binary: OK`.
- No live session exists inside `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid`.

- **Version output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/version" -- --version`. `exit_code.txt` is `0` and `stdout.txt` matches `waytrans <version> (<sha-or-date>)`.
- **Help output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/help" -- --help`. `exit_code.txt` is `0` and `stdout.txt` includes `--live`, `--engine`, `--style`, `--zone`, `--font-family`, and `--profile`.
- **Invalid interval.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-interval" -- --interval 0.01`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --interval must be at least 0.05 seconds.`.
- **Invalid PSM.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-psm" -- --psm 99`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --psm must be between 0 and 13.`.
- **Idle stop-live.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/stop-idle" -- --stop-live`. `exit_code.txt` is `0` and `stdout.txt` contains `No active live translation session found.`.

## Gotchas

- `waytrans` validates `--interval` and `--psm` before checking Wayland or Tesseract availability, so invalid-flag checks work even without a compositor socket.
- Clap exits before `main` body for unparseable types (for example `--psm abc`), whereas range checks (`< 0.05` and `!(0..=13)`) emit the custom error strings above with exit code `2`.
