# Changelog

All notable changes to `waytrans` are documented in this file.

The format follows Keep a Changelog, and releases follow Semantic Versioning tracked in `[workspace.package].version` in `Cargo.toml`.

## [Unreleased]

### Added
- Overlay-excluding Wayland live capture via `xdg-desktop-portal` ScreenCast and PipeWire (`PipeWirePortalCapture` with `captures_own_overlay() == false`), `WaylandCapture` automatic fallback to `grim`, restore-token caching, and `--capture-backend auto|portal|grim` (`PR #21`, issue `#14`).
- Product Requirements Document (`docs/PRD.md`), versioning guide (`docs/versioning.md`), `CHANGELOG.md`, and `scripts/bump-version.py` with unit tests.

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
