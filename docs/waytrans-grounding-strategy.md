# Waytrans grounding strategy

Status: working draft, local only, not committed.

## The recurring problem: grounding

Every recurring failure traces to one root: **grounding** — reliably knowing
*where* the text is and *what kind* it is (dialogue vs choice vs speaker
nameplate vs HUD), on arbitrary games, at interactive latency, without a
per-game hand-tuned config.

This is not an OCR problem, a translation problem, or a masking-mechanics
problem. It is a spatial-understanding problem. The observed failures
(dropped short lines, missed choice rows, merged choices, overlay flicker,
window-coordinate misplacement, anchor bloat) are all misjudgments of what is
on screen and where.

## Why the "smarter model" framing kept stalling

The recurring question was "does a VLM fix grounding?" The honest answer is
no, not on the hot path: a VLM is slow, costly, and non-deterministic, so it
cannot sit where grounding must happen, which is every frame. "Make the VLM
the core" and "don't make it the core" are two sides of the same wrong
framing. The real answer is that grounding on the hot path has no perfect
component, and the winning move is routing, not a better model.

## The approach: layered fallback

Ranked by signal quality. Degrade gracefully down the stack.

**Layer 0 — text hook (gold standard).** Hook the game's own text-render call
(Textractor / Agent / LunaTranslator / Ren'Py Shift+C). You get the exact
string with zero OCR error, and the dialogue-text grounding problem disappears
for hooked games. This is what the mature tools rely on day to day.

Caveat: Layer 0 is not universal and does not do in-place masking. Hooks are
unavailable or fragile on Wine/Proton, emulators, and Unity/Unreal titles
without a dedicated script, and they break on game updates. Hooks also miss
choice buttons, menus, and map UI, which usually render outside the hooked
text path. And a string-only hook (Ren'Py Shift+C, plain Textractor) gives no
pixel coordinates, so you get a subtitle bar, not in-place replacement. A few
position-capable hooks do emit coordinates, but they are the exception.

Waytrans already has this input (`--input clipboard` / `--input stdin`), but
it is currently the "siloed" form: a fixed bottom bar, no in-place masking,
and dedup that drops short lines. Making this path first-class is the
highest-leverage fix in the project.

**Layer 1 — OCR + robust heuristics (default).** For unhooked games, keep the
deterministic pipeline: settle gate, archetype classification, per-zone mask
mode, and MeikiOCR. Fix the finite, enumerated heuristic edge cases, one
regression fixture each.

**Layer 2 — VLM as an offline profile generator.** The VLM's correct job is
not in the loop at all. It writes a per-game profile — zone rects, mask
modes, typography — once, offline, human-verifiable, exactly what a power
user would hand-write. The deterministic pipeline consumes it like any other
profile file and never calls the VLM at runtime.

## The honest ceiling

In-place OCR masking without hooks will always have a long tail of cases it
gets wrong. No VLM, heuristic, or model fixes that on the hot path. The
winning architecture accepts the ceiling and routes around it: hooked games
never touch OCR, unhooked games get a deterministic pipeline that degrades
well, and the VLM only ever reduces the profile-authoring burden, offline.

## Priority order

This is a build order, not a replacement order. Layer 0 and Layer 1 are
complementary. The hook path gives exact dialogue text for hookable games; the
vision path stays core for unhooked games, choice/menu/map UI, and in-place
masking. Both ship.

1. Make the hook/clipboard path first-class.
2. Fix the enumerated heuristic bugs, one fixture each.
3. Land MeikiOCR + per-zone `MaskMode`.
4. VLM offline profile generation — last, optional, and only if 1–3 do not
   already cover the real game library.

## Current state vs this strategy

As of writing, the working tree has 12 modified files plus an untracked
`crates/waytrans-ocr/examples/`, all uncommitted on `arena/architecture-bakeoff`
off `e402410`.

| Priority | Item | State |
| --- | --- | --- |
| 1 | Hook path first-class | Not started — still fixed bottom bar, no masking |
| 2 | Heuristic bug fixes | In progress, uncommitted |
| 3 | MeikiOCR | Absent — only Tesseract and PP-OCR ONNX backends |
| 3 | Per-zone `MaskMode` | Absent — only global `OverlayStyle::{Inplace, Above}` |
| 4 | VLM offline profile | Not started (correctly last) |
