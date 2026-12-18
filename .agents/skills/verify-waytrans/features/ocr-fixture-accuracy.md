# OCR fixture accuracy

OCR fixture accuracy verifies that `waytrans-ocr` extracts expected Japanese dialogue, handles active overlay `mask_rects`, and returns zero blocks on empty rooms across real game screenshots.

## Sub-features

- `fixture-dialogue-banner` extracts speaker name and multi-line dialogue from `dialogue_banner.png`.
- `fixture-choice-menu` extracts menu choices and prompt text from `choices_second_selected.png`.
- `fixture-masked-choices` ignores active overlay pills via `mask_rects` in `choices_first_selected_sub.png` while preserving underlying Japanese text.
- `fixture-empty-room` extracts `0` blocks from `no_text_room.png`.
- `fixture-variety-show` extracts speaker name and multi-line dialogue (`max_blocks: 3`) from `dialogue_variety_show.png`.
- `fixture-self-capture-zero-blink` verifies zero-blink self-capturing in-place `LiveSession` behavior across `choices_second_selected.png` and `no_text_room.png` (`real_persona4_fixture_stays_zero_blink_with_self_capturing_inplace_overlay`).

## How to get to it (user POV)

- Run `cargo test -p waytrans-ocr --test fixtures_test` from the repository root with Japanese tessdata installed.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh doctor` reports `tessdata: OK`, `tool.grim: OK`, and `libtesseract: OK`.
- `tests/fixtures/expected.json` and the five PNG fixtures exist under `tests/fixtures/`.

- **Run fixture suite with timing.** Run `mkdir -p "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures" && ./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench > "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures/validate.log" 2>&1`. Exit code is `0`, `real_game_frames_match_expected_json ... ok` appears in `validate.log`, `real_persona4_fixture_stays_zero_blink_with_self_capturing_inplace_overlay ... ok` and `Fixture test elapsed:` appear, and no `Skipping ` lines appear in `validate.log`.
- **Run choice-transition and multi-VN pipeline suites.** Run `cargo test -p waytrans-core --test blink_repro` and `cargo test -p waytrans-wayland --test e2e_multi_vn_pipeline`. All tests pass, covering choice highlight movement across both self-capturing and non-self-capturing (`captures_own_overlay=false`) backends and multi-VN rendering parity.

## Gotchas

- `fixtures_test` uses `TesseractOcr::new(true, true)` (`fast_mode = true`, `horizontal_only = true`; `"ja"` maps to `"jpn"` only) through the raw-RGB `read_blocks_from_frame` seam. It checks `WAYTRANS_TESSDATA_FAST_DIR`, `WAYTRANS_TESSDATA_DIR`, and `~/.local/share/tessdata_fast` (with an automatic HTTP download attempt if absent) before falling back to `~/.local/share/tessdata`, `TESSDATA_PREFIX`, and system `tessdata` paths.
- `--strict-fixtures` checks only `jpn.traineddata` (> 100 KB). If `libtesseract.so.5`/`libtesseract.so` or fixture PNGs are missing, `fixtures_test` prints `Skipping ...` and still exits `0`; verify `validate.log` has no `Skipping ` lines.
- Runtime `--ocr-engine onnx` and `--ocr-engine meiki` load `libonnxruntime.so.1`/`libonnxruntime.so` and their respective ONNX models (`det.onnx`/`rec.onnx`/`dict.txt` or MeikiOCR models via `--setup-models` / `--onnx-model-dir`). `fixtures_test` covers Tesseract only, while `waytrans-ocr` unit tests cover ONNX/Meiki preprocessing, CTC decoding, and missing-runtime/model error reporting.
