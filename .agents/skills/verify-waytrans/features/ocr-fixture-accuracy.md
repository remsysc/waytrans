# OCR fixture accuracy

OCR fixture accuracy verifies that `waytrans-ocr` extracts expected Japanese dialogue across Tesseract, ONNX, and Meiki backends, handles active overlay `mask_rects`, masks leading narration cursors, preserves dense kanji, and returns zero blocks on empty rooms across real game screenshots.

## Sub-features

- `fixture-expected-json` verifies all 10 entries in `tests/fixtures/expected.json` (`contains`, `mask_rects`, `max_blocks`, including `0` blocks on `no_text_room.png`) via `real_game_frames_match_expected_json`.
- `fixture-isolated-zero-extra-renders` verifies zero extra renders, zero visibility blinks, and clean eviction on `no_text_room.png` via `LiveSession` with `CaptureTrust::Isolated` (`real_persona4_fixture_stays_zero_extra_renders_and_clears_on_room`).
- `fixture-choice-and-cursor` verifies VN choice separation (`smart_vn_pipeline_never_merges_persona4_choices`) and leading `>` cursor masking (`real_narration_fixture_sweeps_leading_cursor_in_background_patch`).
- `fixture-engine-benchmark` benchmarks `tesseract`, `onnx`, and `meiki` against the fixtures (`ab_benchmark_ocr_engines_on_fixtures`, `avg_cer < 0.12`).
- `fixture-vn-manifest-and-kanji` checks `tests/fixtures/vn/manifest.json` integrity plus `OcrBackendKind::Auto` accuracy (`vn_bug_manifest_is_valid_and_raw_references_match_expectations`, `cer < 0.15`) and dense kanji preservation (`raw_variety_show_fixture_preserves_dense_kanji_on_dialogue_background`, `cer < 0.05`).

## How to get to it (user POV)

- Run `cargo test -p waytrans-ocr --test fixtures_test` or `./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench` from the repository root with Japanese tessdata installed (and `ORT_DYLIB_PATH` / `WAYTRANS_ORT_DYLIB_PATH` set when exercising ONNX and Meiki engines).

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh doctor` reports `tessdata: OK` and `libtesseract: OK`.
- `tests/fixtures/expected.json` with all 10 PNG fixtures under `tests/fixtures/` and `tests/fixtures/vn/manifest.json` with its 10 PNG fixtures exist.

- **Run fixture suite with timing.** Run `mkdir -p "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures" && ORT_DYLIB_PATH=/usr/lib/libonnxruntime.so ./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench > "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures/validate.log" 2>&1`. Exit code is `0`, all 7 tests in `fixtures_test` report `ok` (including `real_game_frames_match_expected_json` and `real_persona4_fixture_stays_zero_extra_renders_and_clears_on_room`), `Fixture test elapsed:` appears, and no `Skipping `, `skipping its assertion`, or unexpected `[ocr-bench] ... skipped` lines appear in `validate.log`.
- **Run unit and pipeline companion suites.** Run `cargo test -p waytrans-ocr --lib`, `cargo test -p waytrans-core --test blink_repro`, and `cargo test -p waytrans-wayland --test e2e_multi_vn_pipeline`. All tests pass, covering `DynamicOcr` fallback (`meiki` -> `onnx` -> `tesseract`), choice transitions under `CaptureTrust::Isolated`, and multi-VN rendering parity.

## Gotchas

- `real_game_frames_match_expected_json` uses `TesseractOcr::new(true, true)` (`fast_mode = true`, `horizontal_only = true`; `"ja"` maps to `"jpn"` only) through `read_blocks_from_frame`. It checks `WAYTRANS_TESSDATA_FAST_DIR`, `WAYTRANS_TESSDATA_DIR`, and `~/.local/share/tessdata_fast` before falling back to `~/.local/share/tessdata`, `TESSDATA_PREFIX`, and system `tessdata` paths.
- `--strict-fixtures` checks only `jpn.traineddata` (> 100 KB). `real_game_frames_match_expected_json` and `vn_bug_manifest_is_valid_and_raw_references_match_expectations` assert fixture PNGs exist, whereas `real_persona4_fixture_stays_zero_extra_renders_and_clears_on_room` skips on missing PNGs and `ab_benchmark_ocr_engines_on_fixtures` prints `[ocr-bench] <engine>: skipped` when ORT or neural models are absent; inspect `validate.log` to confirm every expected engine ran.
- Runtime `--ocr-engine onnx` and `--ocr-engine meiki` resolve `WAYTRANS_ORT_DYLIB_PATH` then `ORT_DYLIB_PATH` (or system `libonnxruntime.so`), plus `WAYTRANS_ONNX_MODEL_DIR` and `WAYTRANS_MEIKI_MODEL_DIR` (or `--onnx-model-dir` / `--setup-models`).
