# waytrans

> **Instant in-place screen OCR translator in Rust for Wayland.**  
> Snip any foreign text or toggle Live HUD mode while playing Visual Novels / JRPGs, reading manga, or watching Japanese media, and see translations rendered **directly in place over the original words**.

---

## Overview

`waytrans` is built as a modular Rust Cargo workspace using native Wayland protocols (`zwlr_layer_shell_v1` via `smithay-client-toolkit`, `tiny-skia`, and `cosmic-text`) and pluggable OCR engines (MeikiOCR, ONNX scene-text, and persistent in-memory Tesseract FFI):

1. **In-Memory Capture & Zero-OCR Text Pipe**: Captures the active window via isolated `ext-copy` (`ext-image-copy-capture-v1`) or overlay-excluding PipeWire portal on Wayland (with `composited` quarantined behind `--allow-composited`), or bypasses OCR completely with `--input clipboard` / `--input stdin` for text hookers and Ren'Py.
2. **Pre-processing, Tracking & Layout**: Quiet-frame settle gating, dual-polarity contrast enhancement, active overlay masking, smart dialogue/speaker/choice clustering, scene-cut gating, and immediate sticky subtitle eviction on source change.
3. **Context-Aware Translation**: Supports free Google Translate as well as LLM engines (local Ollama with `keep_alive: -1`, Groq, OpenRouter, or Gemini) backed by a 500-turn session ledger, per-profile `CharacterCard` registry, budget-capped `ContextPack` assembly, first-accepted-wins term locks, rolling summaries, and versioned persistence.
4. **Click-Through Layer-Shell HUD**: Renders hardware-independent in-place subtitle pills and anchored speaker nameplates directly over the game with empty input shape (`wl_region`) and strict cover-rect ink containment so clicks pass straight through.
5. **System Tray Control**: Live mode exposes a StatusNotifierItem (`ksni`) tray icon for 1-click Pause/Resume and Quit.

---

## Features

- **Dynamic Live Translation (Toggle Mode)**: Continuously watches dialogue boxes, speaker nameplates, and stacked choice menus, detects screen changes via fast perceptual hashing and scene-cut gating, and updates translations automatically.
- **100% Click-Through HUD**: Mouse clicks pass directly through the Wayland overlay to your game or window.
- **In-Place Overlay & Speaker Nameplates**: Renders adaptive-contrast pills with shaped text ink constrained inside cover rects, plus translated speaker nameplates anchored to sampled nameplate surfaces.
- **Pluggable OCR Backends (`--ocr-engine`)**: `auto` prefers MeikiOCR, then ONNX, then Tesseract (`jpn+jpn_vert`); or skip OCR entirely with `--input clipboard` / `--input stdin`.
- **AI & Offline LLM Support**: Plug in local Ollama (kept warm with `keep_alive: -1`) or any OpenAI-compatible / Gemini endpoint, with automatic failover to Google Translate and persistent LRU caching (`~/.cache/waytrans/translations.json`).
- **Context-Aware Continuity**: Tracks a 500-turn session ledger, per-profile character cards and aliases, speaker-aware cache keys, locked terms with retry enforcement, and 50-turn rolling summaries.
- **Builtin Game Profiles & Auto-Matching**: Ships builtin profiles (Persona 3 Reload, Persona 4 Golden, Steins;Gate, Danganronpa, Ace Attorney), merges `~/.config/waytrans/glossary.json` and `~/.config/waytrans/profiles/<name>.json`, and auto-matches open windows via Hyprland IPC / `hyprctl`.
- **System Tray Toggle**: Pause/resume translation or quit directly from your panel tray.
- **Modular Workspace**: Core OCR/layout/context/translation engine (`waytrans-core`, `waytrans-ocr`) is separated from the Wayland capture/overlay crate (`waytrans-wayland`) and headless playtest runner (`waytrans-shot`).

---

## Workspace Structure

```text
crates/
├── waytrans-core     # Frame diffing, settle gate, preprocessing, layout, tracking, context ledger, translation & cache
├── waytrans-ocr      # Dynamic OCR backend: MeikiOCR, ONNX scene-text, and libtesseract FFI + model downloader
├── waytrans-wayland  # ext-copy & PipeWire portal capture, zwlr_layer_shell_v1 + tiny-skia + cosmic-text overlay
├── waytrans-shot     # Parallel headless Hyprland playtest runner, virtual pointer/key input, and layer inspection
└── waytrans-cli      # CLI entrypoint, single-instance live HUD / text-pipe loops, SNI system tray icon
```

---

## Requirements & Dependencies

### Arch Linux / CachyOS / Manjaro
```bash
sudo pacman -S rust grim slurp tesseract wl-clipboard libnotify
```

### Fedora / RHEL
```bash
sudo dnf install rust cargo grim slurp tesseract wl-clipboard libnotify
```

### Ubuntu / Debian
```bash
sudo apt install cargo rustc grim slurp tesseract-ocr libtesseract-dev wl-clipboard libnotify-bin
```

*(Note: `tessdata_fast` / `tessdata_best` Japanese models are required; `waytrans --setup-models` downloads them automatically.)*

---

## Installation

### Option 1: Quick Install (Recommended)
```bash
git clone https://github.com/remsysc/waytrans.git
cd waytrans
./install.sh
```
This builds the optimized release binary via `cargo build --release`, installs it to `~/.local/bin/waytrans`, and optionally downloads Japanese OCR models.

### Option 2: Cargo Install
```bash
cargo install --path crates/waytrans-cli
```

---

## Setting Up Japanese Models

```bash
waytrans --setup-models
```
Downloads models for the selected `--ocr-engine` (`meiki` into `~/.local/share/waytrans/models/meiki/`, `onnx` into `~/.local/share/waytrans/models/onnx/`, or `tesseract` `jpn.traineddata` + `jpn_vert.traineddata` into `~/.local/share/tessdata/`).

---

## Translation Engines & Glossary

By default `waytrans` uses `--engine auto` (local Ollama / `--api-url` when available, otherwise Google Translate). You can also force a specific engine:

```bash
# Local Ollama (kept warm via keep_alive: -1 for context-aware VN dialogue)
waytrans -l \
  --engine openai \
  --api-url http://127.0.0.1:11434/v1/chat/completions \
  --model qwen2.5:3b

# Zero-OCR text hooker / Ren'Py mode via clipboard
waytrans -l --input clipboard -s ja -t en

# Gemini API (set GEMINI_API_KEY in environment)
waytrans -l --engine gemini --model gemini-2.5-flash-lite
```

Optional glossary file (`~/.config/waytrans/glossary.json`) or per-game profile (`~/.config/waytrans/profiles/<name>.json`):
```json
{
  "花村陽介": "Yosuke Hanamura",
  "マヨナカテレビ": "the Midnight Channel"
}
```

---

## Compositor Keybindings

### Hyprland
In `~/.config/hypr/hyprland.conf`:
```ini
# One-shot region translation (Super + Alt + J)
bind = SUPER_ALT, J, exec, waytrans -s ja -t en

# Game HUD Live Mode toggle (Super + Alt + L)
bind = SUPER_ALT, L, exec, waytrans --live -s ja -t en
```

Or in `~/.config/hypr/custom/keybinds.lua`:
```lua
hl.bind("SUPER + ALT + J", hl.dsp.exec_cmd(HOME .. "/.local/bin/waytrans -s ja -t en"))
hl.bind("SUPER + ALT + L", hl.dsp.exec_cmd(HOME .. "/.local/bin/waytrans --live -s ja -t en"))
```

### Sway / River
```ini
# Sway
bindsym $mod+Mod1+j exec waytrans -s ja -t en
bindsym $mod+Mod1+l exec waytrans --live -s ja -t en
```
```bash
# River
riverctl map normal Super+Alt J spawn "waytrans -s ja -t en"
riverctl map normal Super+Alt L spawn "waytrans --live -s ja -t en"
```

---

## CLI Usage & Flags

```text
Usage: waytrans [OPTIONS]

Options:
  -s, --source <SOURCE>              Source language for OCR and translation [default: ja]
  -t, --target <TARGET>              Target language for translation [default: en]
      --timeout <TIMEOUT>            Overlay duration in seconds before auto-dismiss [default: 10]
      --psm <PSM>                    Tesseract Page Segmentation Mode (0-13) [default: 6]
      --no-overlay                   Disable in-place floating overlay (desktop notification only)
      --no-clipboard                 Disable copying translation to clipboard
      --notify                       Send a desktop notification in addition to the on-screen overlay
  -l, --live                         Toggle dynamic live translation mode on or off
      --interval <INTERVAL>          Polling interval in seconds for live translation (min 0.05) [default: 0.05]
      --fullscreen                   Enable full-screen HUD mode without region selection
      --region                       Use interactive region selection instead of fullscreen mode
      --zone <ZONE>                  Screen scan zone in live mode [default: all] [possible: all, bottom]
      --engine <ENGINE>              Translation engine [default: auto] [possible: auto, google, openai, gemini]
      --api-url <API_URL>            OpenAI-compatible /v1/chat/completions URL (env: WAYTRANS_API_URL)
      --model <MODEL>                Model name for --engine openai or gemini (env: WAYTRANS_MODEL)
      --font-family <FONT_FAMILY>    Subtitle font family name (env: WAYTRANS_FONT_FAMILY)
      --font-scale <FONT_SCALE>      Subtitle font size multiplier (0.5 to 2.5) (env: WAYTRANS_FONT_SCALE)
      --outline-color <COLOR>        Subtitle outline color in #RRGGBB or #RRGGBBAA (env: WAYTRANS_OUTLINE_COLOR)
      --contrast <CONTRAST>          Subtitle contrast mode [possible: auto, high, light, dark]
      --config <CONFIG>              JSON appearance config file (default: ~/.config/waytrans/config.json)
      --profile <PROFILE>            Glossary profile name from ~/.config/waytrans/profiles/<name>.json
      --capture-backend <BACKEND>    Wayland live capture backend [default: auto] [possible: auto, portal, grim]
      --input <INPUT>                Live input source [default: vision] [possible: vision, clipboard, stdin]
      --settle-frames <N>            Quiet frames before OCR on overlay-excluded vision capture [default: 2]
      --ocr-engine <OCR_ENGINE>      OCR backend [default: auto] [possible: auto, tesseract, onnx, meiki]
      --onnx-model-dir <DIR>         Directory containing ONNX OCR models (det.onnx, rec.onnx, dict.txt)
      --no-tray                      Disable system tray icon in live mode
      --stop-live                    Stop any currently running live translation session
      --setup-models                 Download OCR models for the selected --ocr-engine
  -V, --verbose                      Enable verbose debug logging
  -v, --version                      Print version
  -h, --help                         Print help
```

See [docs/FEATURES.md](docs/FEATURES.md) for the full feature, environment variable, and configuration reference.

---

## License

Distributed under the [MIT License](LICENSE).
