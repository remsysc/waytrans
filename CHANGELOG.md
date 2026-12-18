# Changelog

All notable changes to `waytrans` are documented in this file.

The format follows Keep a Changelog, and releases follow Semantic Versioning tracked in `[workspace.package].version` in `Cargo.toml`.

## [Unreleased]

## [1.0.0-alpha.3] - 2026-12-18

### Added
- Overlay-excluding Wayland live capture via `xdg-desktop-portal` ScreenCast and PipeWire (`PipeWirePortalCapture` with `captures_own_overlay() == false`), `WaylandCapture` automatic fallback to `grim`, restore-token caching, and `--capture-backend auto|portal|grim` (`PR #21`, issue `#14`).
- Product Requirements Document (`docs/PRD.md`), versioning guide (`docs/versioning.md`), `CHANGELOG.md`, and `scripts/bump-version.py` with unit tests.
- Shared `OverlayAppearance` configuration in `~/.config/waytrans/config.json` and `--font-scale`, `--outline-color`, `--contrast`, and `--config` CLI flags, with WCAG contrast resolution on Wayland and Windows (`PR #23`, issue `#17`).
- ONNX Runtime scene-text OCR scaffolding (`waytrans_ocr::onnx`, `DynamicOcr`) with `--ocr-engine tesseract|onnx` and `--onnx-model-dir` options (`PR #24`, issue `#15`).
- Native Windows capture and a click-through, topmost `WDA_EXCLUDEFROMCAPTURE` layered overlay using `UpdateLayeredWindow`, with desktop and instance parity through `WindowsCapture`, `WindowsOverlay`, and `WindowsLiveInstance` (`PR #25`, issue `#16`).
- Live verification gate harness (`scripts/verify_gates.sh`), core verification gate integration tests (`crates/waytrans-core/tests/verification_gates.rs`), and a measured Hyprland report (`docs/VERIFICATION_REPORT.md`) (`PR #26`, issue `#18`).
- Universal visual-novel style matching with `sample_text_block_style` and `resolve_inplace_style`, minimal text-fitted patches with pill containment, 8-directional outline rendering, balanced word-wrapping, multi-color and outlined VN OCR preprocessing, and `SELF_CAPTURE_UNDERLAY_ALPHA` with `underlay_signature` for same-box dialogue progression (`PR #30`).

### Changed
- Moved the `OcrEngine::read_lines` seam from binarized grayscale buffers to raw RGB frames and mask bounds, so `TesseractOcr` owns preprocessing and PSM-6 crop refinement (`PR #24`, issue `#15`).
- Replaced per-pixel `tiny_skia::Pixmap::fill_rect` glyph drawing with direct premultiplied pixel blending in `render_text_glyphs` (`PR #23`).
- Updated Linux and Windows oneshot modes to use `translate_contextual_blocks` with active-window profile lookup and per-block background-matched overlays; added whitespace-insensitive CJK glossary matching and slang normalization in `TranslatorService` (`PR #28`).
- Updated `.agents/skills/verify-waytrans` harness readiness checks, the non-interactive `grim` default, multi-block `mock-llm` responses, and feature documentation (`PR #27`, `PR #32`).

### Fixed
- Changed `preprocess_frame` downsampling to bilinear RGB interpolation and orange-banner bounds to per-column median smoothing, preventing tilted speaker banners from erasing dialogue below; relaxed paragraph-row merging and clamped in-place cover padding to neighbors (`PR #28`).
- Eliminated continuous self-capture subtitle blinking on Wayland monitor streams by inspecting `stream.source_type()` in `PipeWirePortalCapture::captures_own_overlay()`, adding `ScreenCapture::capture_fresh`, deferring border peeks across settle cooldowns, avoiding premature covered-frame eviction, and adding double-buffered `SlotPool` and dirty-rect tracking in `waytrans-wayland` (`PR #29`).

## [1.0.0-alpha.2] - 2026-12-12

### Added
- Dedicated background `TranslationWorker` keyed by monotonic `scene_gen` and `LiveLoopState` state machine in `waytrans-core` so scene clears dismiss subtitles without blocking on slow LLM responses.
- `LiveSession` extraction and `SelfCaptureGuard` isolation gated on `captures_own_overlay()` (`PR #19`, issue `#13`).
- Native Wayland `OutputHandler` monitor geometry query, Hyprland active window identity matching, and local-background-sampled adaptive `inplace` pill palette in `waytrans-wayland`.
- External game glossary and character pronoun profiles loaded from `~/.config/waytrans/profiles/` (`--profile`), configurable `--font-family`, and local Ollama model auto-detection and unload on exit.
- PSM 6 dialogue refinement and variety show OCR fixture in `waytrans-ocr`.
- `validate-waytrans` and `verify-waytrans` verification skills (`PR #20`), plus `docs/ARCHITECTURE.md`, `docs/FEATURES.md`, and `docs/UPGRADE_PLAN.md`.

## [1.0.0-alpha.1] - 2026-11-26

### Added
- Full rewrite from Python to a five-crate Rust workspace (`waytrans-core`, `waytrans-ocr`, `waytrans-wayland`, `waytrans-windows`, `waytrans-cli`) (`PR #11`).
- Native Wayland layer-shell click-through HUD overlay (`smithay-client-toolkit`, `tiny-skia`, `cosmic-text`), system tray toggle (`ksni`), single-instance file locking, and Google, OpenAI-compatible, and Gemini translation engines.

## [0.1.0] - 2026-10-11

### Added
- Initial Python Wayland OCR translator with `slurp` region selection, `grim` capture, Tesseract OCR, and in-place GTK overlay (`PR #1`).
- Dynamic live translation mode (`PR #3`, `PR #4`), fullscreen containerless Game HUD mode, smart dialogue clustering, adaptive typography, and Japanese dialogue validation.
- Astro documentation and landing website in `packages/website` (`PR #10`).
