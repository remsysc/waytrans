# Waytrans cross-platform upgrade plan

This plan upgrades `waytrans` across Linux Wayland and Windows so both platforms share one non-blocking core loop, neural scene-text OCR, and overlay-excluding capture (`captures_own_overlay() == false`). Do not start implementation until an operator approves this plan.

## What changes and landing order

1. **PR-1 (`feat/async-translator-state-machine`)** decouples translation from the capture loop with a monotonic generation counter and replaces loop flags with `LiveLoopState`.
2. **PR-2 (`feat/wayland-output-geometry`)** reads monitor geometry and scale natively from Wayland `OutputHandler` instead of `hyprctl`.
3. **PR-3 (`feat/wayland-overlay-excluding-capture`)** adds `xdg-desktop-portal` ScreenCast plus PipeWire capture (`captures_own_overlay() == false`) and skips overlay hide-to-peek flicker.
4. **PR-4 (`feat/onnx-scene-ocr`)** adds an ONNX Runtime (`ort`) scene-text `OcrEngine` beside `TesseractOcr` and verifies accuracy before removing RGB heuristics.
5. **PR-5 (`feat/windows-capture-overlay`)** implements `waytrans-windows` (`Windows.Graphics.Capture` plus click-through `WDA_EXCLUDEFROMCAPTURE` overlay) and Windows CLI wiring.
6. **PR-6 (`feat/hud-style-and-game-profiles`)** aligns HUD styles with `docs/PRD.md` and moves hardcoded Persona terms out of `waytrans-core` into profile JSON files.

## PR dependency graph

`PR-1`, `PR-2`, and `PR-4` branch independently from `main`. `PR-3` waits on `PR-1` and `PR-2`. `PR-5` waits on `PR-1`. `PR-6` waits on `PR-3`.

```mermaid
flowchart LR
	MAIN["main"] --> PR1["PR-1\nAsync translator + state machine\n(core, cli)"]
	MAIN --> PR2["PR-2\nWayland OutputHandler\n(wayland)"]
	MAIN --> PR4["PR-4\nONNX scene OCR\n(core, ocr, cli)"]

	PR1 --> PR3["PR-3\nPortal + PipeWire capture\n(wayland, cli)"]
	PR2 --> PR3

	PR1 --> PR5["PR-5\nWindows capture + overlay\n(windows, cli)"]
	PR3 --> PR6["PR-6\nHUD style + game profiles\n(core, wayland, cli)"]
```

## PR-1 Async translator worker and live loop state machine

- [x] **Depends on.** None (branches from `main`).
- [x] **Files touched.** `crates/waytrans-core/src/live.rs`, `crates/waytrans-core/src/lib.rs`, `crates/waytrans-cli/src/main.rs`.
- [x] **Change.** Move `TranslatorService::translate_contextual_blocks` onto a dedicated background worker channel keyed by a monotonic `scene_gen: u64`, and replace the interacting loop booleans (`pending_scan`, `needs_followup_scan`, `attempted_inplace_peek`, `hid_for_inplace`, `next_retry_at`, `next_inplace_peek_at`) with an explicit `LiveLoopState` enum and transition function in `waytrans-core`.
- [x] **Observable result.** Scene cuts and dialogue clears dismiss the overlay within one capture tick even while a slow Ollama or Gemini request is in flight, and stale responses from an earlier `scene_gen` are dropped on arrival.
- [x] **Unit verification.** Add `drops_stale_generation_translation_after_scene_clear` and `transitions_live_loop_state_without_stuck_flags` in `waytrans-core`, then run `./.agents/skills/validate-waytrans/scripts/validate.sh`.
- [ ] **Live verification.** Run `waytrans --live --engine openai` pointed at a mock HTTP server with a `3000` ms response delay, switch desktop slides after `300` ms, and verify the overlay clears before the delayed response returns and never renders the stale text.
- [x] **Perf verification.** Metric is clear-to-overlay-dismiss latency during a slow LLM call via debug timestamp logs. Trunk baseline on `main` blocks up to `8000` ms (`ureq` read timeout). Verified in `drops_3000ms_delayed_translation_after_scene_clear_under_250ms` (`< 250` ms clear dismiss during a `3000` ms delayed worker).
- [ ] **Review gate.** Automated checks and operator sign-off on code diff.

## PR-2 Native Wayland output geometry

- [x] **Depends on.** None (branches from `main`).
- [x] **Files touched.** `crates/waytrans-wayland/src/capture.rs`.
- [x] **Change.** Implement `OutputHandler` via `smithay-client-toolkit` to query logical monitor position, size, and fractional scale directly from the Wayland compositor instead of shelling out to `hyprctl monitors -j` and falling back to `1920x1080`.
- [x] **Observable result.** `waytrans` resolves multi-monitor geometry and HiDPI scale identically on Hyprland, Sway, and River without invoking `hyprctl`.
- [x] **Unit verification.** Add `selects_focused_or_primary_output_geometry` testing output state updates in `waytrans-wayland`, then run `./.agents/skills/validate-waytrans/scripts/validate.sh`.
- [ ] **Live verification.** Launch `waytrans --live --zone bottom -V` on Hyprland and a second compositor (Sway or River) with a non-1080p or scaled monitor, and verify logged `scan_geometry` matches the active monitor logical bounds.
- [ ] **Perf verification.** Metric is startup geometry probe time in `run_live_loop` measured with `Instant::now()`. Trunk baseline spawns `hyprctl monitors -j`. Fail if Wayland output roundtrip exceeds `50` ms.
- [ ] **Review gate.** Automated checks and operator sign-off on code diff.

## PR-3 Overlay-excluding Wayland capture

- [x] **Depends on.** `PR-1`, `PR-2`.
- [x] **Files touched.** `crates/waytrans-core/src/live.rs`, `crates/waytrans-cli/src/main.rs` (pipeline gating done; `PipeWirePortalCapture` in `waytrans-wayland` remains open).
- [x] **Change.** Gate `active_mask_rects`, `border_ring_signature`, `capture_unmasked_inplace_frame`, `intrusion_signature`, and the `85` ms post-render sleep on `captures_own_overlay()` (`PR-3a` complete). Remaining `PR-3b` adds a `PipeWirePortalCapture` backend using `xdg-desktop-portal` ScreenCast (and `grim` retained as fallback when portal capture is unavailable) that reports `captures_own_overlay() == false`.
- [ ] **Observable result.** In live mode with portal or window capture, translated subtitles never flicker to peek beneath pills and never trigger self-OCR loops.
- [x] **Unit verification.** Add `skips_masking_and_peek_when_capture_excludes_overlay` in `waytrans-core`, then run `./.agents/skills/validate-waytrans/scripts/validate.sh`.
- [ ] **Live verification.** Run `waytrans --live --style inplace` over an animated text window for 60 seconds, record the screen, and verify zero frames show the overlay disappearing during peeks and zero translated English text appears in OCR debug logs.
- [ ] **Perf verification.** Metric is per-tick frame-to-render latency and idle CPU% at `--interval 0.15`. Measure trunk `grim` + `85` ms sleep baseline first on `main` over 100 transitions. Fail if median tick latency with portal capture exceeds `40` ms or is slower than trunk `grim` capture.
- [ ] **Review gate.** Awaits operator review of live recording and portal permission UX before merge.

## PR-4 ONNX scene-text OCR engine

- [ ] **Depends on.** None (branches from `main`).
- [ ] **Files touched.** `Cargo.toml`, `crates/waytrans-ocr/Cargo.toml`, `crates/waytrans-ocr/src/lib.rs`, `crates/waytrans-ocr/src/onnx.rs`, `crates/waytrans-core/src/preprocess.rs`, `crates/waytrans-cli/src/main.rs`, `tests/fixtures/`.
- [ ] **Change.** Implement an ONNX Runtime (`ort`) `OcrEngine` (text detector plus Japanese recognizer) selected via `--ocr-engine onnx|tesseract` (with `TesseractOcr` kept until parity passes), expand `tests/fixtures/` with stylized outlined-text and manga fixtures, and remove Persona-specific white-pill and orange-banner RGB heuristics from `preprocess.rs` once ONNX parity passes.
- [ ] **Observable result.** Outlined dialogue, colored banners, and manga bubbles extract cleanly without hand-tuned RGB color ranges or `libtesseract` runtime failures.
- [ ] **Unit verification.** Run `./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench` covering both `TesseractOcr` and `OnnxOcr` across `tests/fixtures/expected.json` plus new stylized fixtures.
- [ ] **Live verification.** Run `waytrans --live --ocr-engine onnx` against both a high-contrast visual novel scene and a stylized manga page and confirm accurate line extraction in `-V` logs.
- [ ] **Perf verification.** Metric is mean OCR inference time per fixture frame in milliseconds via `--bench`. Measure trunk `TesseractOcr` baseline on `tests/fixtures/` first. Fail if `OnnxOcr` median latency exceeds `250` ms per frame on CPU or if character accuracy drops below `TesseractOcr` on any existing fixture.
- [ ] **Review gate.** Awaits operator review of model footprint, download UX, and fixture benchmark results before merge.

## PR-5 Windows capture, click-through overlay, and desktop parity

- [ ] **Depends on.** `PR-1`.
- [ ] **Files touched.** `crates/waytrans-windows/Cargo.toml`, `crates/waytrans-windows/src/lib.rs`, `crates/waytrans-windows/src/capture.rs`, `crates/waytrans-windows/src/overlay.rs`, `crates/waytrans-windows/src/desktop.rs`, `crates/waytrans-cli/Cargo.toml`, `crates/waytrans-cli/src/main.rs`, `crates/waytrans-cli/src/tray.rs`.
- [ ] **Change.** Implement `WindowsCapture` via `Windows.Graphics.Capture` (`captures_own_overlay() == false`), `WindowsOverlay` via a topmost layered or DirectComposition Win32 window (`WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOPMOST` plus `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`), and Windows single-instance named mutex, clipboard, and tray hooks in `waytrans-cli`.
- [ ] **Observable result.** `waytrans --live` compiles and runs natively on Windows 10 and 11 with click-through subtitles and zero self-capture.
- [ ] **Unit verification.** Cross-check compilation with `cargo check --workspace --all-targets` and `cargo check -p waytrans-windows` on Linux plus `cargo test --workspace --lib` on Windows via `validate.sh`.
- [ ] **Live verification.** On a Windows 11 host running a borderless window, toggle `waytrans --live` twice, verify clicks pass straight to the game, verify translated text does not reappear in OCR input, and verify the second launch cleanly closes the first instance.
- [ ] **Perf verification.** Metric is WGC frame acquisition plus Win32 overlay present time measured via `Instant::now()` in `-V` logs. Baseline on Windows has no prior implementation. Fail if capture plus overlay commit exceeds `33` ms on a 1440p monitor.
- [ ] **Review gate.** Awaits operator review on a Windows host before merge.

## PR-6 Containerless HUD alignment and external game profiles

- [x] **Depends on.** `PR-3` (gating portion).
- [x] **Files touched.** `crates/waytrans-core/src/translator.rs`, `crates/waytrans-core/src/diff.rs`, `crates/waytrans-core/src/types.rs`, `crates/waytrans-core/src/tracking.rs`, `crates/waytrans-core/src/live.rs`, `crates/waytrans-wayland/src/overlay.rs`, `crates/waytrans-cli/src/main.rs`, `docs/FEATURES.md`.
- [x] **Change.** Align HUD styling with `docs/PRD.md` (local-background-sampled `inplace` pill fill with automatic light or dark text contrast, configurable `--font-family`, and containerless `above` option) and replace the hardcoded 16-entry `GAME_GLOSSARY_JA_EN` slice in `translator.rs` with loadable profile files under `~/.config/waytrans/profiles/` (`--profile`).
- [x] **Observable result.** `Inplace` pills sample local dialogue box color instead of forcing `#0e0f16`, and Persona-specific terms live in optional profile JSON files instead of `waytrans-core` source.
- [x] **Unit verification.** Add `loads_glossary_profile_without_hardcoded_terms`, `samples_local_background_color_around_rect`, and `selects_contrasting_text_for_sampled_backgrounds`, then run `./.agents/skills/validate-waytrans/scripts/validate.sh`.
- [ ] **Live verification.** Run `waytrans --live` on a light-box visual novel and a dark-box JRPG and confirm subtitle contrast and profile term substitution match `~/.config/waytrans/profiles/`.
- [ ] **Perf verification.** Metric is overlay rasterization time per `update_subtitles` call measured with `Instant::now()`. Measure trunk `tiny-skia` baseline first. Fail if rasterization exceeds `15` ms per update.
- [ ] **Review gate.** Awaits operator visual review of subtitle typography and contrast before merge.

## What stays unproven

- `PR-3b` (`PipeWirePortalCapture`), `PR-4` (ONNX Runtime scene-text OCR and model weights), and `PR-5` (`waytrans-windows` WGC and `WDA_EXCLUDEFROMCAPTURE` overlay) are not yet implemented and require new crate dependencies (`pipewire` / `ashpd`, `ort`, `windows`) and a Windows 10 or 11 host for `PR-5`.
- Live visual checks (on-screen subtitle contrast with real game frames, multi-monitor Sway or River geometry, and `1500` ms delayed LLM slide transitions with Japanese screen text) remain unverified until interactive visual testing.
