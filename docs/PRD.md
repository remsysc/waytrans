# Product Requirements Document: Seamless In-Game Live Translation (Game HUD Mode)

- **Status:** Active (aligned with Rust v2 workspace `1.0.0-alpha.2` and [UPGRADE_PLAN.md](UPGRADE_PLAN.md))
- **Target component:** `waytrans`
- **Owner:** Rem (`@remsysc`)
- **Document version:** 2.0.0

## 1. Problem statement and vision

### 1.1 Problem
Existing Linux screen translation tools disrupt gameplay, visual novel reading, and manga viewing in three ways.

1. **Obstructive chrome.** Windowed popups, desktop notifications, and rigid dark boxes cover character art and game UI.
2. **Selection friction.** Requiring manual rectangle selection (`slurp`) every time you start a session breaks fullscreen flow.
3. **Unstable live loops.** Naive polling translates partial typewriter text, OCRs its own rendered subtitles, or blocks subtitle clearing while waiting on a slow translator.

### 1.2 Vision
`waytrans` provides a low-friction, click-through live HUD translator for Wayland and Windows. A single toggle starts monitoring the active display, extracts Japanese dialogue cleanly, and renders readable English subtitles in place or above the source line without stealing input or cluttering idle screens.

## 2. Target users and use cases

- **Japanese game and visual novel players.** Players running untranslated JRPGs or visual novels on Linux Wayland or Windows who need real-time English subtitles without Alt-Tabbing.
- **Manga and digital media readers.** Readers viewing fullscreen Japanese pages who want fast inline translations without manual snipping.
- **Language learners.** Learners reading Japanese text alongside English subtitles as an on-demand reference.

## 3. Goals and non-goals

### 3.1 Goals
- **One-touch fullscreen toggle.** Start and stop live monitoring with one shortcut and zero manual region dragging.
- **Legible native-feeling subtitles.** Support both containerless outlined text above source lines and background-matched in-place replacement so subtitles stay readable on dark and light scenes.
- **Zero input interference.** Pass all mouse clicks, drags, scroll events, and keyboard presses through to the game window.
- **Stable, non-blocking updates.** Ignore unchanged frames, wait for typewriter text to settle, suppress self-OCR feedback loops, and clear stale subtitles immediately on scene cuts.
- **Cross-compositor and cross-platform parity.** Run without compositor-specific shell scripts on Wayland (Hyprland, Sway, River) and share the same core pipeline with the Windows backend.

### 3.2 Non-goals
- Game memory hooking or process injection.
- Speech-to-text or audio transcription.
- Removing one-shot region snip mode (`waytrans` without `--live`).

## 4. Requirements

| ID | Title | Priority | Observable behavior and acceptance criteria | Current status |
| :--- | :--- | :---: | :--- | :--- |
| **REQ-1** | One-touch live toggle | P0 | Running `waytrans --live` starts fullscreen monitoring on the active display without launching `slurp`. Running `waytrans --live` a second time or running `waytrans --stop-live` stops the active session and clears all overlays within `1500` ms. | Shipped (`waytrans-cli`) |
| **REQ-2** | Legible subtitle modes | P0 | Support two explicit overlay styles. `above` renders containerless white text with a high-contrast dark outline floating above or below source text with no background panel. `inplace` renders text over the source line inside a local-background-sampled pill with automatic contrasting light or dark foreground text so translated and source glyphs never overlap unreadably. | Shipped (`above` and adaptive `inplace` in `waytrans-wayland`) |
| **REQ-3** | Anchored layout and collision avoidance | P0 | Anchor each subtitle to its detected dialogue block, scale font size proportionally to source line height, wrap within dialogue column bounds, and resolve vertical overlaps between stacked lines or menu choices without drifting off the source block. | Shipped (`waytrans-core/layout.rs`, `waytrans-wayland/overlay.rs`) |
| **REQ-4** | Full input pass-through | P0 | The overlay window never steals keyboard focus and uses an empty input region so mouse clicks, drags, and scroll events pass directly to the underlying game with zero dropped clicks. | Shipped on Wayland (`waytrans-wayland`); open on Windows (`PR-5`) |
| **REQ-5** | Self-capture suppression | P0 | The live pipeline must never feed its own rendered English subtitles back into OCR. Backends that exclude the overlay (`captures_own_overlay() == false`, such as Wayland portal capture or Windows `WDA_EXCLUDEFROMCAPTURE`) must skip masking and hide-to-peek logic completely. Backends that capture the overlay (such as `grim` fallback) must mask active subtitle rectangles and peek only when surrounding pixels change. | Gating (`PR-3a`) and `PipeWirePortalCapture` (`PR-3b`, `PR #21`) shipped on `test` (HITL live gate open); Windows WGC (`PR-5`) open |
| **REQ-6** | Typewriter stability, noise filtering, and instant clear | P1 | Hold partial typewriter reads until consecutive frames stabilize unless the text is already cached. Reject non-dialogue HUD noise (clocks, dates, stray symbols, unbalanced brackets). Clear active subtitles within `250` ms when dialogue disappears, even while a slow translation request is in flight. | Shipped (`waytrans-core/tracking.rs`, `live.rs`) |
| **REQ-7** | Async translation, caching, and fallback | P1 | Return repeated strings from an in-memory and persistent LRU cache in under `1` ms with zero network calls. Run remote and local LLM calls off the capture thread keyed by scene generation so stale responses are dropped on scene change. On timeout, invalid output, or unavailable endpoint, fall back automatically to Google Translate and log the failure without freezing the loop. | Shipped (`waytrans-core/translator.rs`, `live.rs`) |
| **REQ-8** | Native display geometry and scan zones | P1 | Query active monitor geometry and HiDPI scale natively from the Wayland compositor without relying on `hyprctl`, while retaining `--zone bottom` (bottom 35%) and `--region` overrides. Support equivalent native capture geometry on Windows. | Wayland `OutputHandler` shipped (`PR-2`); Windows open (`PR-5`) |
| **REQ-9** | Configurable styling and game profiles | P2 | Allow customizing font family (`--font-family`), font size scale, outline color, and contrast settings via CLI flags or config. Load game-specific character names, pronouns, and terms from `~/.config/waytrans/profiles/` instead of hardcoding terms in core source. | `--font-family` and profiles shipped (`PR-6`); font size, outline color, and config file open |

## 5. User workflow

1. Start a game, visual novel, or media viewer.
2. Trigger `waytrans --live` via compositor shortcut or CLI.
3. `waytrans` acquires the single-instance lock, resolves active display geometry, and creates a transparent click-through overlay.
4. On each poll tick (`--interval`, default `0.15` seconds), `waytrans` captures a frame and checks downsampled luma deltas.
5. If pixels did not change, `waytrans` sleeps without invoking OCR or translation.
6. If dialogue changed and stabilized, `waytrans` extracts text blocks, serves cached hits immediately, dispatches cache misses to the async translator worker, and renders updated subtitles.
7. When dialogue disappears, `waytrans` clears the overlay immediately and drops any in-flight responses for the previous scene.
8. Triggering `waytrans --live` again stops the running instance and removes the overlay cleanly.

## 6. Verification and performance gates

Every gate below is directly measurable against the repository test suite and live verification scripts.

- **OCR accuracy.** `./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures` passes all fixtures in `tests/fixtures/expected.json`, including `no_text_room` returning `0` blocks.
- **Idle CPU.** Idle CPU stays under `2%` at `--interval 0.15` on a static screen.
- **Cache hit latency.** In-memory LRU hits return in under `1` ms with zero network requests.
- **Clear latency under slow LLM.** With a mock translator delayed by `3000` ms, clearing dialogue dismisses the overlay in under `250` ms and never renders the stale reply.
- **Local frame overhead.** Capture plus diff stays under `40` ms median on Wayland portal capture (`33` ms on Windows WGC), and overlay rasterization stays under `15` ms per update.
- **Zero self-OCR and zero flicker.** Over a 60 second animated text recording on an overlay-excluding backend, zero frames hide the overlay for peeks and zero translated English strings appear in OCR debug logs.
- **Soak reliability.** Running continuously for 1 hour produces zero crashes, zero orphaned overlay windows, and bounded RSS growth.

## 7. Open work and references

Remaining architectural work is tracked in [UPGRADE_PLAN.md](UPGRADE_PLAN.md) and documented alongside shipped behavior in [ARCHITECTURE.md](ARCHITECTURE.md) and [FEATURES.md](FEATURES.md).

- **Overlay-excluding Wayland capture (`PR-3b`).** Add `xdg-desktop-portal` ScreenCast plus PipeWire capture so Wayland live mode eliminates `grim` peek flicker.
- **Neural scene-text OCR (`PR-4`).** Add an ONNX Runtime (`ort`) `OcrEngine` beside `TesseractOcr` so outlined text and manga bubbles extract without hand-tuned RGB heuristics.
- **Windows backend (`PR-5`).** Implement `WindowsCapture` and `WindowsOverlay` with `WDA_EXCLUDEFROMCAPTURE`.
- **Remaining REQ-9 styling controls.** Add font size scale, outline color, and config-file loading alongside `--font-family`.
