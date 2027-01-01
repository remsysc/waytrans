---
name: design-principles
description: >-
  Repo design rules for settling implementation forks in waytrans.
---

# Design principles

## Hard invariants

- **I1.** Continuous overlapping in-place live translation runs only on isolated capture (`CaptureTrust::Isolated`, such as `ext-copy` or `SourceType::WINDOW` portal), keeping composited capture quarantined behind explicit `--allow-composited` non-overlapping, manual-scan, or `--no-overlay` modes with no hide-to-peek recovery heuristics. Runtime enforcement resolves a typed `OverlayPolicy` in `waytrans-cli`: `NoOverlay` uses `NoopOverlay` without constructing a Wayland surface, and `NonOverlapping` wraps the presenter in `NonOverlappingOverlay` to drop items intersecting the scan rect. Prevents overlay flicker, black-box blinks, and self-OCR feedback loops. Enforced by `waytrans-cli` `composited_contract_*` and `OverlayPolicy` tests running in PR CI, plus `waytrans-wayland` `ext_copy_live_gate` (static guard against reintroducing self-capture hide-to-peek loops: `shift-left needed`).
- **I2.** Slot lifecycle, eviction, fence cancellation, and render-plan deduplication stay inside the pure `SceneEngine` reducer in `waytrans-core` (with zero Wayland or OS crate dependencies), while network translation, rolling summaries, and cache persistence run off the live capture/render thread behind `Epoch`/`Fence` cancellation. Prevents head-of-line stalls, stale out-of-order commits overwriting newer scenes, and untestable compositor-coupled state. Enforced by `waytrans-core` `scene_engine_properties`, `translation_bottleneck_repro`, and crate dependency boundaries in `crates/waytrans-core/Cargo.toml`.
- **I3.** Single geometry owner and honest traces: compute one authoritative surface, ink, and patch geometry with one shared tight-pill rule, keep wrap, shrink, and collision behavior consistent with that geometry, and record painted `PreparedDraw` bounds in `OverlayCommit` traces. Prevents cover/ink drift, overlay bleed, and traces that claim commitments the compositor never painted.

## Tradeoffs

- **P1.** Prefer holding the current committed translation across transient OCR drops, prefix fragments, or box dimming, and clearing cleanly on confirmed scene change, over reacting immediately to every single-frame OCR delta when updating live slots. One concrete consequence is slightly slower visual eviction on ambiguous fade-outs in exchange for zero mid-line blinks and zero surviving ghosts after scene cuts.
- **P2.** Prefer adaptive per-game slot learning (`VnLayoutTracker` and `VnLayoutProfile`) and neural scene OCR (`meiki` and `onnx`) over hardcoded per-game pixel coordinates or game-specific binarization hacks when supporting a new visual novel style or fixing multi-color text detection. One concrete consequence is accepting a 3-turn auto-calibration warm-up on unseen games (and one-time neural model downloads) in exchange for resize-invariant, multi-VN generalization without per-title coordinate debt.
- **P3.** Prefer canonical character cards, local pure-glossary nameplate hits, and first-accepted-wins `ContextStore` term locks over unconstrained free-form LLM phrasing when translating character names, speaker banners, and recurring proper nouns. One concrete consequence is slightly more rigid naming (and up to one corrective retry on drift) in exchange for consistent names across long sessions and zero-latency local speaker resolution.
- **P4.** Prefer per-line LLM batch validation, selective missed-line requests, memory-cached glossaries, and fail-closed verification gates over all-or-nothing batch rejection or silent zero-work passes. One concrete consequence is one extra targeted request on partial batch failures in exchange for fewer full-line retries and gates that cannot pass on empty work.

## Defaults

- **D1.** Default runtime stack when flags are unspecified: `--capture-backend auto` (isolated `ext-copy`, then window-locked portal), `--ocr-engine auto` (`meiki`, then `onnx`, then `tesseract`), and `--engine auto` (local glossary and persistent cache first, configured local or remote LLM next, Google Translate fallback).
- **D2.** Default in-place visual treatment: render minimal text-fitted covers using the sampled game palette and harmonic `BackgroundPatch` on flat or gradient boxes, switch to rounded opaque sampled fills on busy backgrounds, and clip overlay output against higher-z occluding windows (`clip`) rather than painting oversized full-box pills or hiding the whole HUD on partial overlap.

## Maintenance

- Fail closed on invariant violations and cite exact IDs when resolving forks.
- Add entries only from recurring friction after human approval.
- Move enforceable rules into code, types, lints, or tests and delete the prose line.
- Gate edits on a blinded A/B eval and remove zero-lift rules.
