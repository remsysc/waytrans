# OCR fixture accuracy

OCR fixture accuracy verifies that `waytrans-ocr` extracts expected Japanese dialogue, handles active overlay `mask_rects`, and returns zero blocks on empty rooms across real game screenshots.

## Sub-features

- `fixture-dialogue-banner` extracts speaker name and multi-line dialogue from `dialogue_banner.png`.
- `fixture-choice-menu` extracts menu choices and prompt text from `choices_second_selected.png`.
- `fixture-masked-choices` ignores active overlay pills via `mask_rects` in `choices_first_selected_sub.png` while preserving underlying Japanese text.
- `fixture-empty-room` extracts `0` blocks from `no_text_room.png`.
- `fixture-variety-show` extracts speaker name and multi-line dialogue (`max_blocks: 3`) from `dialogue_variety_show.png`.

## How to get to it (user POV)

- Run `cargo test -p waytrans-ocr --test fixtures_test` from the repository root with Japanese tessdata installed.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh doctor` reports `tessdata: OK`.
- `tests/fixtures/expected.json` and the five PNG fixtures exist under `tests/fixtures/`.

- **Run fixture suite with timing.** Run `mkdir -p "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures" && ./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench > "$WAYTRANS_VERIFY_EVIDENCE_DIR/ocr-fixtures/validate.log" 2>&1`. Exit code is `0`, `real_game_frames_match_expected_json ... ok` appears in `validate.log`, and `Fixture test elapsed:` prints the timing in milliseconds.

## Gotchas

- `fixtures_test` uses `TesseractOcr::new(true, true)` (`fast_mode = true`) through the raw-RGB `read_blocks_from_frame` seam, checking `WAYTRANS_TESSDATA_FAST_DIR` and `~/.local/share/tessdata_fast` before falling back to `~/.local/share/tessdata` or system `tessdata`.
- Without `--strict-fixtures`, `validate.sh` skips `fixtures_test` when `jpn.traineddata` is missing. Always pass `--strict-fixtures` when claiming OCR fixture coverage.
- Runtime `--ocr-engine onnx` selection (`DynamicOcr`) requires `libonnxruntime.so` and `det.onnx`, `rec.onnx`, and `dict.txt` (via `--onnx-model-dir` or default model path); `fixtures_test` covers the Tesseract backend only.
