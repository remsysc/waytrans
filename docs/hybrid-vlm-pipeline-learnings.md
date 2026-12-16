# Hybrid VLM + MeikiOCR pipeline — design learnings

Status: working draft, not adopted. Local only, not committed.

## What this is

A pressure-test registry for the proposed "dual-loop" architecture:

- A vision-language model (VLM) runs once per UI mode (or on a re-scan
  hotkey) and writes a cached `GameUiProfile` that labels screen zones and
  assigns a mask mode plus typography to each.
- MeikiOCR supplies tight per-line pixel rectangles on the hot path.
- Rust applies the profile's mask mode to those rectangles every frame.

Each entry below states a claim, why it matters, and how to falsify it later.
The goal is to be able to return to this file and pressure-test the design
against real games instead of re-deriving the arguments.

## The proposal under evaluation

Two loops:

1. **Profiling loop (off hot path).** VLM inspects the screen, writes a
   cached profile of zones keyed by UI mode.
2. **Live loop (hot path).** Capture -> settle -> OCR -> classify mode ->
   translate -> mask, reading the profile for mask mode and typography.

Zone taxonomy from the diagram:

| Zone | Mask mode | Notes |
| --- | --- | --- |
| HUD logo / status | ignore | skipped by OCR |
| Toolbar (AUTO/SKIP/LOG) | ignore | skipped by OCR |
| Speaker plate | split | separated from body before translate |
| ADV dialogue box | ink_patch | translucent box, patch the strokes |
| Choice menu | opaque_fill | solid, centered |
| OCR line box | n/a | MeikiOCR pixel rectangle |

## Grounding: what the code already does

The heuristic pipeline already produces five of the six zones. This baseline
is what any VLM layer must be measured against, not a blank slate.

| Diagram zone | Current implementation |
| --- | --- |
| HUD / toolbar ignore | `StaticHudFilter` (`crates/waytrans-core/src/settle.rs`) |
| Speaker plate split | `split_adv_speaker_and_body` (`crates/waytrans-core/src/vn_layout.rs:229`), `role` in `detect_block_roles_and_speakers` (`crates/waytrans-core/src/translator.rs:670`) |
| Choice menu | `detect_choice_menu` + `ChoiceMenu` archetype (`crates/waytrans-core/src/vn_layout.rs:114`) |
| ADV dialogue box | `AdvDialogue` archetype |
| OCR line box | `OcrLine` / `DialogueBlock` rects; engine is Tesseract (default) or PP-OCR ONNX |
| Per-zone mask mode | **does not exist.** `OverlayStyle` is a global `{ Inplace, Above }` toggle (`crates/waytrans-core/src/types.rs:139`) |

The genuinely new concepts are two: a per-zone `MaskMode`
(`ink_patch` / `opaque_fill` / `ignore`) and the VLM itself. MeikiOCR is a
third `OcrEngine` implementation, not a new subsystem.

## Learnings

### 1. A VLM must never be on the per-frame path

**Why.** VLM latency is seconds and cost is per call. The live loop must stay
sub-frame. Any frame whose render waits on a VLM round-trip is a regression.

**How to pressure test.** Instrument VLM call counts. Assert zero VLM
invocations on steady-state dialogue frames and at most one per UI-mode entry.
Fail if a frame's mask or render is gated on a VLM response.

### 2. The profile key is UI mode, not game

**Why.** VN layout is modal: ADV dialogue, choice menu, NVL page, CG scene,
backlog. A single static blob breaks on the first mode switch. The proposal
said "once per game"; that key is wrong.

**How to pressure test.** Build a fixture that flips ADV -> choice -> NVL ->
ADV within one scene. Assert the active zone set changes per mode and returns
to the identical set on revisit.

### 3. VLM coordinates are untrusted input

**Why.** VLM bounding boxes hallucinate and are non-deterministic run to run.
Applied raw, they misplace masks on exactly the games the VLM is meant to
rescue.

**How to pressure test.** Run the same screenshot through the VLM N times and
measure coordinate variance. Add bounds clamping and non-overlap validation;
assert rejected zones route to the heuristic fallback.

### 4. A stochastic layer must not own a deterministic job

**Why.** Deterministic classifiers are testable, reproducible, offline, and
free. Replacing them with a VLM trades a fixable weakness for a costly,
hard-to-test one. The VLM's value is the mask/typography decision, not
box-finding the heuristics already do.

**How to pressure test.** Golden tests must pass with the VLM disabled, same
scene in, same output out. Verify the VLM changes mask mode and typography
only, never box geometry.

### 5. Per-zone mask mode is the real, separable gain

**Why.** Today's global `OverlayStyle::{Inplace, Above}` cannot express
per-zone strategy. This is where user-visible quality comes from, and it is
drivable deterministically from the existing `role` signal.

**How to pressure test.** One fixture per zone type. Assert the mask strategy
matches the zone (choice = `opaque_fill` centered, dialogue = `ink_patch`,
HUD = `ignore`). Compare with and without the VLM override; the deterministic
result must not depend on the VLM.

### 6. Translate per line, mask per frame

**Why.** Masking and render are under 5 ms, OCR is tens of ms, the LLM is
300 ms to 2 s per cold line. "Sub-200 ms per-frame translation" misassigns
the budget; you translate once per line change and re-mask every frame.

**How to pressure test.** Measure LLM call frequency equals line-change
(settle) events, not frames. Assert the render loop is independent of LLM
latency. Benchmark mask + OCR alone against the budget.

### 7. The OCR engine is a drop-in point, model choice is data

**Why.** The ONNX det + rec + dict + CTC scaffolding already exists in
`crates/waytrans-ocr/src/onnx.rs`. MeikiOCR is a model-file swap; only its
D-FINE detection post-processing differs from PP-OCR's DB map.

**How to pressure test.** A/B Meiki vs Tesseract vs PP-OCR on the existing
fixture suite. Report character error rate and latency per engine. Assert no
changes outside `waytrans-ocr`.

### 8. Ship different risk classes separately

**Why.** Meiki (drop-in) and the VLM profile (subsystem) have different
failure modes and rollback surfaces. Bundled, one bad piece blocks the good
one.

**How to pressure test.** Two independent changes with independent gates.
Meiki's gate is the fixture suite. The VLM's gate is an opt-in test that must
not regress the deterministic path.

### 9. A stochastic layer needs a distributional test, not a golden test

**Why.** You cannot pressure-test a VLM with "same input, same output";
non-determinism makes golden assertions flaky.

**How to pressure test.** Track, over repeated runs, the fallback trigger rate
and coordinate variance as metrics. Set acceptance thresholds on those
metrics. Never assert exact equality on VLM output.

## Open forks

- **Which VLM** — a local small vision model (deterministic, free, needs a
  runtime) or an API (Gemini / GPT-4V, easy, costs money, non-deterministic)?
  This decides whether the VLM layer is worth building at all.
- **Is the VLM layer justified now** — or do better heuristics plus the
  per-zone `MaskMode` (learning 5) cover the real games first?

## Pressure-test checklist

1. VLM call count is zero on steady-state frames.
2. Zone set follows UI-mode transitions and is stable on revisit.
3. VLM coordinates are clamped, validated, and fall back on rejection.
4. Golden tests pass with the VLM disabled.
5. Mask strategy matches zone type without VLM involvement.
6. LLM call frequency equals line changes, not frames.
7. Meiki fixture results report CER and latency against Tesseract and PP-OCR.
8. Meiki and the VLM profile ship as independent, separately gated changes.
9. VLM quality is tracked as a distribution (fallback rate, coordinate
   variance), not as exact-match assertions.
