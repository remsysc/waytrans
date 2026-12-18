# Waytrans architecture

`waytrans` separates platform-agnostic OCR, image processing, layout, tracking, and translation logic from OS capture and overlay backends. The codebase is organized as a five-crate Rust workspace (`edition = "2021"`, `version = "1.0.0-alpha.2"`) in [Cargo.toml](../Cargo.toml).

## Workspace boundaries and core traits

Platform crates implement three `Send` or `Send + Sync` traits defined in [crates/waytrans-core/src/types.rs](../crates/waytrans-core/src/types.rs#L186-L224) so the pipeline in `waytrans-cli` stays decoupled from Wayland or Windows APIs.

- `ScreenCapture` exposes `capture()`, `scan_geometry()`, `monitor_geometry()`, and `captures_own_overlay()`.
- `OcrEngine` exposes `read_lines(...)` over raw RGB `Frame` plus `mask_rects` (`TesseractOcr` handles preprocessing internally; `OnnxOcr` runs DBNet/CRNN directly on RGB).
- `OverlayRenderer` exposes `update_subtitles(...)` (returning rendered mask rectangles in scan coordinates), `set_visible(visible)`, and `shutdown()`.

Core data moves across those boundaries through `Frame`, `Rect`, `OcrLine`, `DialogueBlock`, `OverlayItem`, `DialogueTurn`, and `WaytransError`.

```mermaid
flowchart LR
	CLI["waytrans-cli\n(CLI, live loop, tray)"] --> CORE["waytrans-core\n(diff, palette, layout, tracking, async translator)"]
	CLI --> OCR["waytrans-ocr\n(ONNX scene OCR + libtesseract FFI)"]
	CLI --> WL["waytrans-wayland\n(PipeWire portal, OutputHandler, layer-shell)"]
	CLI -. "Windows target" .-> WIN["waytrans-windows\n(WGC + WDA_EXCLUDEFROMCAPTURE overlay)"]

	OCR --> CORE
	WL --> CORE
	WIN --> CORE

	OCR --> ORT["ONNX Runtime (ort) + DBNet/CRNN models"]
	OCR --> TESS["libtesseract.so.5 / tesseract*.dll"]
	WL --> PORTAL["xdg-desktop-portal + PipeWire (120Hz preferred)"]
	WL --> SYSBIN["grim (fallback), slurp, wl-copy, notify-send"]
	WL --> WAYLAND["Wayland compositor\n(zwlr_layer_shell_v1, wl_shm)"]
	CLI --> DBUS["StatusNotifierItem D-Bus (ksni)"]
	CORE --> APIS["Google Translate, OpenAI/Ollama, Gemini HTTP"]
	CORE --> DISK["translations.json, glossary/profiles, live.pid*"]
```

## Live HUD frame pipeline

In live mode (`LiveSession::tick` in [crates/waytrans-core/src/live.rs](../crates/waytrans-core/src/live.rs)), each iteration polls on `--interval` (default `0.05` seconds; `8` ms fast-poll, `16` ms while `Inplace` subtitles are active) and short-circuits early unless the frame changed or a follow-up scan is pending.

- **Self-capture gating.** When the capture backend reports `captures_own_overlay() == false` (Windows WGC or Wayland portal `SourceType::WINDOW`), overlay masking, border-ring peeks, and post-render settle delays are skipped.
- **Zero-hide cached highlight swaps.** When `captures_own_overlay() == true` (Wayland monitor capture or `grim`), each `StickySubtitle` keeps a 2-slot `SurfacePalette` (`Dark` / `Light`). Once both choice highlight polarities are observed, subsequent toggles swap `bg_patch`, `bg_rgba`, and `text_style` directly from cache with zero hides and zero OCR calls.
- **Async translation and commit-time verification.** Translation runs off-thread via `TranslationWorker` keyed by a monotonic `scene_gen: u64` so scene clears drop stale replies immediately. On response arrival, `LiveSession` checks the live frame and re-samples `bg_patch` and `text_style` if the surface polarity flipped mid-flight.
- **Non-poisoning settle.** `settle_after_render` waits `32` ms after commit and verifies same-geometry border polarity before recording new signatures; if the screen flipped mid-render, it aborts without poisoning `border_sig` or arming cooldown and schedules an immediate retry.

```mermaid
flowchart TD
	CAP["ScreenCapture::capture\n(PipeWire portal, WGC, or grim)"] --> DIFF["compute_image_signature\n(160x90 masked luma)"]
	DIFF --> GATE{"has_significant_change\n(450, 12, 8) or must_scan?"}
	GATE -- "No" --> SLEEP["Sleep next_poll_delay"]
	GATE -- "Yes" --> PAL{"Inplace polarity flip\nand SurfacePalette hit?"}
	PAL -- "Yes" --> RENDER["OverlayRenderer::update_subtitles\n(zero-hide, zero-OCR swap)"]
	PAL -- "No" --> PEEK{"captures_own_overlay\nand dirty border?"}
	PEEK -- "Yes" --> UNMASK["Selective or full reveal\n(strict Option<Frame>)"]
	PEEK -- "No" --> OCR["OcrEngine::read_lines\n(ONNX scene OCR or Tesseract)"]
	UNMASK --> OCR
	OCR --> CLUST["cluster_text_lines\n(row cluster + paragraph merge)"]
	CLUST --> TRACK["StableReadTracker::update\n+ SubtitleReconciler::reconcile"]
	TRACK --> NEWCHECK{"rec.new_blocks\nnon-empty?"}
	NEWCHECK -- "Yes" --> TRANS["TranslationWorker::submit\n(async, keyed by scene_gen)"]
	NEWCHECK -- "No" --> RENDER
	TRANS --> RENDER
	RENDER --> SNAP["settle_after_render (32ms)\nnon-poisoning polarity check"]
```

### Frame diffing and change gating

`diff.rs` in [crates/waytrans-core/src/diff.rs](../crates/waytrans-core/src/diff.rs) does not use perceptual bit-hashes (Observed). It computes downsampled BT.601 luma thumbnails and L1 pixel deltas across three scopes.

1. `compute_image_signature` samples a `160x90` luma grid and writes neutral gray `128` over active `mask_rects` so the overlay does not trigger self-updates.
2. `region_patch_signature` samples a `16x16` luma patch over an individual subtitle `src_rect`.
3. `border_ring_signature` samples a `48x24` grid expanded around `src_rect` while masking both the interior and nearby `mask_rects` to `128`.
4. `has_significant_change` returns `true` if any signature length differs, if at least `min_changed_cells` exceed `cell_delta`, or if the sum of absolute cell deltas exceeds `threshold`.

### Image preprocessing and dual-polarity binarization

`preprocess_frame` in [crates/waytrans-core/src/preprocess.rs](../crates/waytrans-core/src/preprocess.rs#L188-L358) turns raw RGB24 frames into dark-on-white grayscale buffers (`0` foreground, `255` background) for Tesseract.

1. Frames wider than `500` px and taller than `90` px downscale by `min(0.75, 1440.0 / max(w, h))`. Smaller frames stay at `coord_scale = 1.0`.
2. Resampling records `gray` (BT.601 luma), `max_rgb` (per-pixel channel maximum), and an `orange_mask` (`r > 200`, `105 < g < 185`, `b < 60`).
3. Coarse grids detect solid white pill boxes (`min_filter_3x3` + horizontal runs above `225`) and orange speaker banners (`max_filter_3x3` + horizontal runs above `220`).
4. Before thresholding, `erase_rect` fills `mask_rects` (scaled and padded by 2 px) with `90` in `gray` and `max_rgb`, and `255` in `raw_gray`.
5. Integral-image `box_blur_u8` (`radius = 24`) drives dual-polarity local binarization. It marks bright or colored text on dark backgrounds (`max_rgb - local_max_bg > 24 && max_rgb > 110`) and dark text inside light cards (`local_bg - gray > 28 && local_bg > 160 && gray < 145`).
6. Detected white pills and orange banners are cleared and re-thresholded directly against `raw_gray` (`< 165` for white pills, `< 120` for orange banners), then `mask_rects` are wiped to `255`.

### Persistent Tesseract FFI and TSV filtering

[crates/waytrans-ocr/src/tesseract.rs](../crates/waytrans-ocr/src/tesseract.rs) loads `libtesseract` dynamically via `libloading` and stores nine C function pointers in a process-wide `OnceLock<TessApi>`. Each `TesseractOcr` holds a `Mutex<Option<TessHandle>>` (with RAII `Drop` calling `TessBaseAPIEnd` and `TessBaseAPIDelete`) so the initialized `TessBaseAPI` stays resident across frames and only re-initializes if `datapath` or `lang` changes.

- **Foreground cropping.** `crop_foreground_gray` scans for pixels `< 255`, pads by 16 px, and crops when the bounding area is under 85% of the frame.
- **Language mapping.** Live HUD mode uses `horizontal_only = true`, mapping `"ja"`, `"jp"`, or `"jpn"` to `"jpn"`. One-shot mode uses `"jpn+jpn_vert"`.
- **TSV filtering and gutter splitting.** `parse_tesseract_tsv` discards words below `min_confidence` or outside size bounds (`height < 8`, `width < 3`, `height > 160`, or thin single-character horizontal noise), filters CJK vs Latin noise, splits wide horizontal gaps into separate `OcrLine` segments, checks `min_line_confidence`, collapses inter-CJK whitespace, and rescales coordinates by `1.0 / coord_scale`.
- **Models.** Live mode sets `fast_mode = true` and auto-downloads `tessdata_fast` Japanese models if missing (`WAYTRANS_TESSDATA_FAST_DIR` or `~/.local/share/tessdata_fast`). `--setup-models` downloads `tessdata_best` Japanese models to `WAYTRANS_TESSDATA_DIR` or `~/.local/share/tessdata`.

### ONNX scene-text OCR

[crates/waytrans-ocr/src/onnx.rs](../crates/waytrans-ocr/src/onnx.rs) is selected through `DynamicOcr` with `--ocr-engine onnx` (or `WAYTRANS_OCR_ENGINE=onnx`). `OnnxOcr` loads `det.onnx` (DBNet), `rec.onnx` (CRNN), and `dict.txt` from `--onnx-model-dir`, `WAYTRANS_ONNX_MODEL_DIR`, or `~/.local/share/waytrans/models/onnx`, runs detection and recognition directly on raw RGB frames with mask rectangles zeroed, and decodes CTC logits into `OcrLine` values. `waytrans --setup-models --ocr-engine onnx` downloads the Japanese PP-OCR models and dictionary.

### Dialogue validation, clustering, and collision layout

[crates/waytrans-ocr/src/lib.rs](../crates/waytrans-ocr/src/lib.rs#L13-L54) runs `read_blocks_from_frame`, filtering lines before and after `cluster_text_lines` in [crates/waytrans-core/src/layout.rs](../crates/waytrans-core/src/layout.rs).

- **Line validation.** `is_valid_japanese_dialogue` rejects clock or date HUD strings, unbalanced brackets, stray numbers or glitches, Latin-dominant lines, invalid leading kana or yoon, and known OCR hallucination tokens.
- **Clustering.** `cluster_text_lines` groups words into rows by center-Y distance, vertical overlap, and horizontal cap (`<= 240` px for tall text, `<= 85` px for small text). `can_merge_paragraph_rows` merges consecutive rows into one `DialogueBlock` only when line heights match (`0.75..=1.33`), left edges align, the upper line is not short, and the upper line does not end with sentence-final punctuation (`。`, `！`, `？`, `!`, `?`).
- **Placement and collision avoidance.** `compute_smart_placement` sizes `Inplace` pills against the source block and places `Above` captions 5 px above (flipping 5 px below if near the top edge). During render, `compute_inplace_wrap_width` stops horizontal expansion before adjacent columns or obstacles, and `resolve_subtitle_collisions` walks vertically clear positions (trimming upper `Inplace` height when stacked rows meet, or clamping shift to `<= 16` px to avoid cascading menu rows).

### Multi-frame tracking and sticky reconciliation

[crates/waytrans-core/src/tracking.rs](../crates/waytrans-core/src/tracking.rs) prevents flickering and partial typewriter reads from triggering redundant translations.

- `StableReadTracker` (configured with `required = 2` frames and `min_similarity = 0.85` LCS ratio in `main.rs`) requires two consistent reads at the same position (`<= 40` px) before emitting a block, unless the text is at least 4 chars and already cached (fast-track), and resets if typewriter text grows (`starts_with`).
- `SubtitleReconciler` (`miss_limit = 2`) keeps or evicts active `StickySubtitle` entries across six checks: unchanged `Inplace` border, raw-block match without growth, grown-sentence eviction, `source_patch_unchanged` lock, replacement by different stable text, and `miss_count` eviction when the source patch changed or misses reach `miss_limit`.
- **VN scene grounding (`settle.rs`, `vn_layout.rs`, `text_pipe.rs`, `meiki.rs`).** On overlay-excluded vision backends (`captures_own_overlay() == false`), `PixelSettleGate` in [crates/waytrans-core/src/settle.rs](../crates/waytrans-core/src/settle.rs) waits `--settle-frames` quiet frames before triggering OCR. `StaticHudFilter` removes persistent HUD chrome while preserving short dialogue interjections, and `VnLayoutTracker` in [crates/waytrans-core/src/vn_layout.rs](../crates/waytrans-core/src/vn_layout.rs) classifies scenes into `AdvDialogue`, `ChoiceMenu`, or `NvlPage` with deadband anchor stabilization. `--input clipboard` and `--input stdin` bypass vision OCR entirely via `TextPipeNormalizer` in [crates/waytrans-core/src/text_pipe.rs](../crates/waytrans-core/src/text_pipe.rs). `--ocr-engine meiki` selects `MeikiOcr` (D-FINE detector + PP-OCRv3 CRNN recognizer) in [crates/waytrans-ocr/src/meiki.rs](../crates/waytrans-ocr/src/meiki.rs). On self-capturing backends, `PeekOutcome` in [crates/waytrans-core/src/live.rs](../crates/waytrans-core/src/live.rs) restores full overlay visibility on reveal timeout without running OCR on occluded frames.

### Translation engines, context, glossary, and caching

`TranslatorService` in [crates/waytrans-core/src/translator.rs](../crates/waytrans-core/src/translator.rs) handles contextual prompt assembly, fallback, and caching.

- **Role detection.** `detect_block_roles_and_speakers` identifies single-line `"speaker"` headers (up to 16 chars, including bracketed names like `【岡部倫太郎】`, overlapping tabs down to `-16` px gap, and mystery `"？？？"` speakers) above wider or longer child blocks, and classifies non-speaker blocks into `"prompt"` vs `"choice"` when blocks appear both in the bottom region (`top >= 0.64 * viewport_height` or `width > 580`) and above it, otherwise falling back to `"dialogue"`.
- **Context and glossaries.** `translate_blocks_llm` sends up to 8 recent non-visible `DialogueTurn`s plus matched terms and character entries from `~/.config/waytrans/glossary.json` and a profile JSON file under `~/.config/waytrans/profiles/` (selected with `--profile` or matched to the active window through `window_match` patterns), tagging `[speaker name]`, `[choice]`, `[prompt]`, and `[thought]` (parenthesized inner monologue). For Japanese on `Google`, `translate_contextual_blocks` normalizes spoken contractions, glottal stops, and VN punctuation (`normalize_ja_for_mt`), prepends up to 2 recent history lines (`文脈`), and tags prompts, choices, speakers, and lines (`質問`, `選択肢`, `話者`, `台詞`), stripping returned tags.
- **Fallback chain and sanitization.** Non-Google engines (`OpenAi` or Ollama, and `Gemini`) fall back to `Google` if unconfigured or failing validation (such as leaked prompt tokens, role labels, or any leaked CJK characters in non-CJK targets). `parse_llm_json_array` accepts `translations`, `items`, or `lines` arrays even with fenced or preamble-bracketed output. `Google` fails over from `clients5.google.com` to `translate.googleapis.com` and from batch `" ||| "` splitting to per-line requests.
- **Persistent cache.** `BoundedLruCache` holds up to `2048` entries and writes atomically (temp file rename) to `~/.cache/waytrans/translations.json`. Keys include scene context (`:ctx:`), speaker turn (`:turn:`), exact text, and normalized text (`:norm:`, gated to `> 12` chars for LLMs).

## Threads, Wayland overlay, and IPC topology

Live mode coordinates four threads (three on `--no-tray`) and an advisory file lock for single-instance toggling.

```mermaid
flowchart LR
	MAIN["Main Thread\n(run_live_loop)"] -- "mpsc::Sender OverlayCmd" --> OVL["WaylandLayerOverlay Thread\n(smithay-client-toolkit + tiny-skia + cosmic-text)"]
	OVL -- "sync_channel(1) ack\n(400ms timeout)" --> MAIN
	TRAY["ksni TrayService Thread\n(D-Bus StatusNotifierItem)"] -- "TrayState\n(enabled, running, style)" --> MAIN
	MAIN -- "TrayGuard::refresh" --> TRAY
	SIG["ctrlc Handler Thread"] -- "AtomicBool running = false" --> MAIN
	LOCK["Instance Toggle\n(live.pid.lock via flock, live.pid)"] -. "SIGTERM on 2nd launch" .-> MAIN
```

- **Click-through Wayland overlay.** In [crates/waytrans-wayland/src/overlay.rs](../crates/waytrans-wayland/src/overlay.rs), `WaylandLayerOverlay` binds `zwlr_layer_shell_v1` on `Layer::Overlay` (`namespace = "waytrans-hud-overlay"`), anchors to all four edges, sets `exclusive_zone(-1)`, sets `KeyboardInteractivity::None`, and attaches an empty `wl_region` as the input region so clicks pass straight through. `WaylandApp` renders `OverlayStyle::Inplace` using harmonic `BackgroundPatch` inpainting from [crates/waytrans-core/src/diff.rs](../crates/waytrans-core/src/diff.rs), sampled local solid or gradient backgrounds, and WCAG contrast resolution in [crates/waytrans-core/src/appearance.rs](../crates/waytrans-core/src/appearance.rs) (`OverlayAppearance`, configurable through CLI flags and `~/.config/waytrans/config.json`), or `OverlayStyle::Above` as outlined text, via `tiny-skia` and `cosmic-text`; it swaps RGBA bytes to Wayland `Argb8888` and commits to `wl_shm`.
- **System tray.** In [crates/waytrans-cli/src/tray.rs](../crates/waytrans-cli/src/tray.rs), `ksni` exposes a `24x24` procedural circular badge (`Active` green, `Paused` gray) with left-click pause or resume and a menu for pause, `In-Place` or `Above` style switching, and quit.
- **Single-instance toggle.** In [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L166-L255), `acquire_live_lock` takes a non-blocking `flock(LOCK_EX | LOCK_NB)` on `~/.cache/waytrans/live.pid.lock`. A second `waytrans --live` invocation sees the lock (or live PID in `live.pid`), calls `stop_live()` to send `SIGTERM`, waits up to `1500` ms, notifies the user, and exits `0`.

## Testing and platform status

- **Fixture integration test.** [crates/waytrans-ocr/tests/fixtures_test.rs](../crates/waytrans-ocr/tests/fixtures_test.rs) reads [tests/fixtures/expected.json](../tests/fixtures/expected.json) and tests five PNG scenes (`dialogue_banner`, `choices_second_selected`, `choices_first_selected_sub` with three `mask_rects`, `no_text_room` expecting `0` blocks, and `dialogue_variety_show` with `max_blocks = 3`), including filtered dialogue A/B parity across `tesseract`, `onnx`, and `meiki` when local models are installed.
- **Unit and integration tests.** Inline `#[cfg(test)]` modules exist across `diff.rs`, `preprocess.rs`, `appearance.rs`, `layout.rs`, `tracking.rs`, `translator.rs`, `tesseract.rs`, `onnx.rs`, `meiki.rs`, and `capture.rs`; core integration suites live in [crates/waytrans-core/tests](../crates/waytrans-core/tests) (`blink_repro.rs`, `inplace_progression.rs`, `verification_gates.rs`, `vn_architecture_suite.rs`, and `vn_translation_variety_bench.rs`).
- **Windows backend.** [crates/waytrans-windows/src/lib.rs](../crates/waytrans-windows/src/lib.rs) implements `WindowsCapture` over Windows Graphics Capture (WGC) with `captures_own_overlay() == false` and `WindowsOverlay` as a click-through layered window marked with `WDA_EXCLUDEFROMCAPTURE`, using `windows = "0.62"`.

## Known gaps and observed quirks

All items below are directly observed in the current source.

- `--fullscreen` defaults to `true` in [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L199-L200), while `run_live_loop` computes `use_fullscreen = !args.region` at [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L427), so the flag has no effect and `--region` exclusively selects region mode.
- `--timeout 0` help text at [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L170-L172) states `0 = stay until Ctrl-C`, while `run_oneshot` substitutes `10` seconds when `args.timeout == 0` at [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L749) and [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L987).
- Wayland monitor portal capture includes the `waytrans-hud-overlay` surface unless the portal source is `SourceType::WINDOW` or compositor screencopy rules exclude `waytrans-hud-overlay`; the portal logs a warning and falls back to hide-to-peek capture.
- Windows live capture and overlay verification requires a Windows 10 or 11 host; other platforms build the stub methods that return `WaytransError`.
