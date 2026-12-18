# CLI flags and validation

CLI flags and validation let a user inspect build metadata and help, fail fast on out-of-range numeric flags, and query stop behavior when no live session exists.

## Sub-features

- `cli-version` prints the semantic version and git build stamp.
- `cli-help` prints all supported flags and defaults.
- `cli-bounds-interval` rejects `--interval` below `0.05` with exit code `2`.
- `cli-bounds-psm` rejects `--psm` outside `0..=13` with exit code `2`.
- `cli-appearance-validation` rejects out-of-range `--font-scale` (`0.5..=2.5`), malformed `--outline-color` (expected `RRGGBB` or `RRGGBBAA`, with an optional leading `#`), invalid JSON in `--config` or the default `config.json`, or missing `--config` files with exit code `1` and an `Appearance config error:` message. Fail-fast applies in `--live` mode; oneshot mode falls back to defaults.
- `cli-ocr-engine-unavailable` rejects `--ocr-engine onnx` when `libonnxruntime.so` or required ONNX models are missing with exit code `1` and an `OCR engine 'onnx' unavailable:` message.
- `cli-stop-idle` prints `"No active live translation session found."` and exits `0` when no live PID exists.

## How to get to it (user POV)

- Run `waytrans -v` or `waytrans --version` in a terminal.
- Run `waytrans -h` or `waytrans --help` in a terminal.
- Run `waytrans --interval <value>` or `waytrans --psm <value>` with invalid numbers.
- Run `waytrans --live --no-tray --capture-backend grim` with invalid `--font-scale`, `--outline-color`, `--config`, or unavailable `--ocr-engine onnx`.
- Run `waytrans --stop-live` when no live HUD process is active.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh build` succeeded and `control-waytrans.sh doctor` reports `binary: OK`.
- `doctor` reports `tool.grim: OK` and `libtesseract: OK` for `cli-appearance-validation`.
- No live session exists inside `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` or `live.pid.lock`.

- **Version output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/version" -- --version`. `exit_code.txt` is `0` and `stdout.txt` matches `waytrans <version> (<sha-or-date>)`.
- **Help output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/help" -- --help`. `exit_code.txt` is `0` and `stdout.txt` includes `--live`, `--engine`, `--zone`, `--font-family`, `--font-scale`, `--outline-color`, `--contrast`, `--config`, `--profile`, `--capture-backend`, `--input`, `--settle-frames`, `--ocr-engine`, `--onnx-model-dir`, and `--setup-models` (and does not list removed `--style`).
- **Invalid interval.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-interval" -- --interval 0.01`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --interval must be at least 0.05 seconds.`.
- **Invalid PSM.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-psm" -- --psm 99`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --psm must be between 0 and 13.`.
- **Invalid appearance config / flags.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-font-scale" -- --live --no-tray --capture-backend grim --font-scale 3.5` (and optionally `--outline-color not-hex` or `--config /tmp/does-not-exist-waytrans.json`). `exit_code.txt` is `1` and `stderr.txt` starts with `Appearance config error:`.
- **Unavailable ONNX OCR engine.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/onnx-missing-models" -- --live --no-tray --capture-backend grim --ocr-engine onnx --onnx-model-dir /tmp/does-not-exist-onnx`. When ONNX Runtime or models are absent, `exit_code.txt` is `1` and `stderr.txt` starts with `OCR engine 'onnx' unavailable:`.
- **Idle stop-live.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/stop-idle" -- --stop-live`. `exit_code.txt` is `0` and `stdout.txt` contains `No active live translation session found.`.

## Gotchas

- `waytrans` validates `--interval` and `--psm` in `main` before checking Wayland or Tesseract availability (exit code `2`). `ocr.check_available()` runs first, followed immediately by `resolve_overlay_appearance()` before `WaylandCapture::open()`, `WaylandLayerOverlay::new()`, or `notify_fallback("Game HUD Mode Active", ...)`. Because appearance validation runs before capture opens, `cli-appearance-validation` requires `libtesseract` (when using `--ocr-engine tesseract`), emits a `"Config Error"` notification (or stdout fallback) plus `Appearance config error:` on stderr, and exits `1` without emitting `"Game HUD Mode Active"`. Passing `--capture-backend grim` remains a defensive guard if validation were to pass.
- Clap exits before `main` body for unparseable types (for example `--psm abc`), whereas range checks (`< 0.05` and `!(0..=13)`) emit the custom error strings above with exit code `2`.
- Ambient `WAYTRANS_*` environment variables bind to CLI flags in clap; keep them unset unless testing environment variable overrides.
