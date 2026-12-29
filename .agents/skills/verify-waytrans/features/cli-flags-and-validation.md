# CLI flags and validation

CLI flags and validation let a user inspect build metadata, help, live protocol health, and available windows, fail fast on out-of-range numeric flags or invalid capture contracts, and query stop behavior when no live session exists.

## Sub-features

- `cli-version` prints the semantic version and git build stamp.
- `cli-help` prints all supported flags, environment bindings, and defaults.
- `cli-doctor` prints Wayland, `ext-copy`, Hyprland IPC, and tool availability (`grim`, `slurp`, `hyprctl`) and exits `0`.
- `cli-list-windows` enumerates capturable `ext_foreign_toplevel_list_v1` windows with identifier, `app_id`, title, geometry, monitor, focus, and fullscreen state.
- `cli-bounds-interval` rejects `--interval` below `0.05` with exit code `2`.
- `cli-bounds-psm` rejects `--psm` outside `0..=13` with exit code `2`.
- `cli-composited-contract` rejects `--capture-backend composited` unless `--allow-composited` and a safe mode (`--no-overlay`, `--manual-scan`, or `--non-overlapping` with `--region`/`--zone bottom`) are passed, exiting `1` with `Capture contract error:`.
- `cli-appearance-validation` rejects out-of-range `--font-scale` (`0.5..=2.5`), malformed `--outline-color` (expected `RRGGBB` or `RRGGBBAA`, with an optional leading `#`), invalid JSON in `--config` or the default `config.json`, or missing `--config` files with exit code `1` and an `Appearance config error:` message. Fail-fast applies in `--live` mode; oneshot mode falls back to defaults.
- `cli-ocr-engine-unavailable` rejects `--ocr-engine onnx` or `--ocr-engine meiki` when `libonnxruntime.so` or required models are missing with exit code `1` and an `OCR engine '<name>' unavailable:` message.
- `cli-stop-idle` prints `"No active live translation session found."` and exits `0` when no live PID exists.

## How to get to it (user POV)

- Run `waytrans -v` or `waytrans --version` in a terminal.
- Run `waytrans -h` or `waytrans --help` in a terminal.
- Run `waytrans --doctor` or `waytrans --list-windows` in a terminal.
- Run `waytrans --interval <value>` or `waytrans --psm <value>` with invalid numbers.
- Run `waytrans --live --no-tray --capture-backend composited` without `--allow-composited`, or run `waytrans --live --no-tray --capture-backend ext-copy` with invalid `--font-scale`, `--outline-color`, `--config`, or unavailable `--ocr-engine onnx`.
- Run `waytrans --stop-live` when no live HUD process is active.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh build` succeeded and `control-waytrans.sh doctor` reports `binary: OK` and `tool.python3: OK`.
- At least one OCR backend is available (`libtesseract: OK` or ONNX/Meiki runtime) when testing `cli-appearance-validation`.
- No live session exists inside `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/live.pid` or `live.pid.lock`.

- **Version output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/version" -- --version`. `exit_code.txt` is `0` and `stdout.txt` matches `waytrans <version> (<sha-or-date>)`.
- **Help output.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/help" -- --help`. `exit_code.txt` is `0` and `stdout.txt` includes `--live`, `--engine`, `--zone`, `--window`, `--list-windows`, `--doctor`, `--capture-backend`, `--allow-composited`, `--non-overlapping`, `--manual-scan`, `--overlay-occlusion`, `--font-family`, `--font-scale`, `--outline-color`, `--contrast`, `--config`, `--profile`, `--input`, `--settle-frames`, `--ocr-engine`, `--onnx-model-dir`, and `--setup-models` (and does not list removed `--style`).
- **Doctor and window listing.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/doctor" -- --doctor` and `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/list-windows" -- --list-windows`. `--doctor` exits `0` and prints `wayland:`, the five Wayland protocol globals (`ext_foreign_toplevel_list_v1`, `ext_foreign_toplevel_image_capture_source_manager_v1`, `ext_image_copy_capture_manager_v1`, `wl_shm`, `zwlr_foreign_toplevel_manager_v1`), `ext-copy:`, `hyprland-ipc:`, `hyprland-events:`, `grim:`, `slurp:`, `hyprctl:`, and `ocr:`; `--list-windows` exits `0` when `ext_foreign_toplevel_list_v1` is available.
- **Invalid interval.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-interval" -- --interval 0.01`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --interval must be at least 0.05 seconds.`.
- **Invalid PSM.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-psm" -- --psm 99`. `exit_code.txt` is `2` and `stderr.txt` contains `error: --psm must be between 0 and 13.`.
- **Composited capture quarantine.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/composited-denied" -- --live --no-tray --capture-backend composited`. `exit_code.txt` is `1` and `stderr.txt` starts with `Capture contract error:`. Also verify `--capture-backend composited --allow-composited --non-overlapping --zone all` exits `1` with `Capture contract error:`.
- **Invalid appearance config / flags.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/bad-font-scale" -- --live --no-tray --capture-backend ext-copy --font-scale 3.5` (and optionally `--outline-color not-hex` or `--config /tmp/does-not-exist-waytrans.json`). `exit_code.txt` is `1` and `stderr.txt` starts with `Appearance config error:`.
- **Unavailable ONNX OCR engine.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/onnx-missing-models" -- --live --no-tray --capture-backend ext-copy --ocr-engine onnx --onnx-model-dir /tmp/does-not-exist-onnx`. When ONNX Runtime or models are absent, `exit_code.txt` is `1` and `stderr.txt` starts with `OCR engine 'onnx' unavailable:`.
- **Idle stop-live.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh run-cli --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/cli-flags/stop-idle" -- --stop-live`. `exit_code.txt` is `0` and `stdout.txt` contains `No active live translation session found.`.

## Gotchas

- `waytrans` runs `--list-windows` and `--doctor` before `--interval` and `--psm` range checks (`exit 2`). In `run_live_loop`, non-vision modes (`--input clipboard` and `--input stdin`) return early into `run_text_pipe_loop`, which runs `resolve_overlay_appearance()` and skips composited and OCR gates. For `--input vision`, pre-capture gates execute in this order before `WaylandCapture::open_with_options()` and `WaylandLayerOverlay::new_for_output()`: `validate_composited_live_contract` -> `check_slurp_dependency` (when `--region`) -> `ocr.check_available()` (`auto` tries `meiki` -> `onnx` -> `tesseract`) -> `resolve_overlay_appearance()`.
- `--capture-backend` accepts `auto`, `ext-copy`, `portal`, or `composited`; removed value `grim` fails clap argument parsing with exit code `2` before reaching live gates.
- Clap exits before `main` body for unparseable types (for example `--psm abc`), whereas range checks (`< 0.05` and `!(0..=13)`) emit the custom error strings above with exit code `2`.
- Ambient `WAYTRANS_*` environment variables bind to CLI flags in clap; keep them unset unless testing environment variable overrides.
