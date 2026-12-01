# Waytrans features and reference

This document covers the execution modes, runtime features, CLI flags, environment variables, system tray controls, and local data files in `waytrans`.

## Execution modes

`waytrans` selects one of four execution paths in `main` ([crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L992-L1038)).

1. `--stop-live` stops an active live session via `stop_live()` and exits.
2. `--setup-models` downloads `tessdata_best` Japanese models (`jpn.traineddata` and `jpn_vert.traineddata`) and exits.
3. `-l` or `--live` toggles live HUD mode. If no live instance holds `live.pid.lock`, it starts the continuous capture, OCR, tracking, translation, and overlay loop (`run_live_loop`). If an instance is already running, it sends `SIGTERM` to that process and exits.
4. Running without those flags launches one-shot region capture (`run_oneshot`). `slurp` selects a rectangle, `grim` captures it, Tesseract extracts text (`jpn+jpn_vert` for Japanese), `TranslatorService::translate_single` translates it, `wl-copy` copies the result unless `--no-clipboard` is set, and `WaylandLayerOverlay` renders an `Inplace` pill for `--timeout` seconds unless `--no-overlay` is set.

```mermaid
sequenceDiagram
	actor User
	participant CLI as waytrans-cli
	participant Lock as live.pid.lock / live.pid
	participant Capture as slurp + grim
	participant Engine as OCR + Translator
	participant Overlay as WaylandLayerOverlay

	Note over User,Overlay: One-shot region mode (default)
	User->>CLI: waytrans -s ja -t en
	CLI->>Capture: select_region_slurp + grim PPM
	Capture-->>CLI: Frame
	CLI->>Engine: read_blocks_from_frame + translate_single
	Engine-->>CLI: translated text
	CLI->>Overlay: update_subtitles (Inplace) + wl-copy
	CLI->>Overlay: sleep timeout, then shutdown

	Note over User,Overlay: Live HUD toggle mode (-l / --live)
	User->>CLI: waytrans --live
	CLI->>Lock: acquire_live_lock (flock LOCK_EX | LOCK_NB)
	Lock-->>CLI: lock acquired (start live HUD loop)
	loop Every --interval seconds while running
		CLI->>Capture: grim PPM (fullscreen, bottom 35%, or --region)
		CLI->>Engine: diff gate + preprocess + Tesseract + track + translate
		CLI->>Overlay: update_subtitles (Inplace or Above)
	end
	User->>CLI: waytrans --live (second launch)
	CLI->>Lock: flock fails -> read live.pid -> kill(SIGTERM)
	Lock-->>User: Previous session exits cleanly
```

## Feature reference

| Feature | How it works | Key implementation | Platform status |
| --- | --- | --- | --- |
| One-shot region translation | Prompts for a rectangle with `slurp`, captures via `grim`, runs `jpn+jpn_vert` OCR, translates, copies to clipboard, and shows a timed overlay | `run_oneshot` in [main.rs](../crates/waytrans-cli/src/main.rs#L882-L973) | Linux Wayland (`waytrans-windows` stubbed) |
| Live HUD toggle | Runs a continuous polling loop using a non-blocking `flock` lock and PID file so a second `--live` call stops the active session | `run_live_loop`, `acquire_live_lock`, `stop_live` in [main.rs](../crates/waytrans-cli/src/main.rs#L185-L486) | Linux Wayland |
| Scan scope selection | Captures the active monitor (`--fullscreen`, default), the bottom 35% of the monitor (`--zone bottom`), or a user-selected rectangle (`--region`) | `get_active_monitor_geometry`, `select_region_slurp` in [capture.rs](../crates/waytrans-wayland/src/capture.rs#L43-L105) | Linux Wayland (`hyprctl` or 1920x1080 fallback) |
| Click-through Wayland overlay | Renders onto `Layer::Overlay` with an empty `wl_region` input shape and `KeyboardInteractivity::None` so mouse and keyboard events pass through | `WaylandLayerOverlay` in [overlay.rs](../crates/waytrans-wayland/src/overlay.rs#L355-L444) | Linux Wayland (`zwlr_layer_shell_v1`) |
| `inplace` and `above` styles | `inplace` draws dark rounded pills (`#0e0f16`, alpha `245`) over source text; `above` draws white text with a 1 px black outline above each block | `render_item_to_pixmap` in [overlay.rs](../crates/waytrans-wayland/src/overlay.rs#L207-L254) | Linux Wayland |
| Dual-polarity preprocessing | Detects white pills and orange speaker banners, then applies local adaptive thresholding for both light-on-dark and dark-on-light text | `preprocess_frame` in [preprocess.rs](../crates/waytrans-core/src/preprocess.rs#L188-L358) | Cross-platform (`waytrans-core`) |
| In-place overlay masking and peek | Masks active pill rectangles from diffing and OCR, monitors a `48x24` border ring, and briefly hides the overlay (`capture_unmasked_inplace_frame`) when underlying text changes | `border_ring_signature` in [diff.rs](../crates/waytrans-core/src/diff.rs#L77-L117), peek helpers in [main.rs](../crates/waytrans-cli/src/main.rs#L257-L345) | Cross-platform core + Wayland overlay |
| Multi-frame stability and tracking | Requires 2 consistent LCS reads (`>= 0.85` similarity) unless cached (`>= 4` chars), detects typewriter growth, and tracks sticky subtitles with `miss_limit = 2` | `StableReadTracker`, `SubtitleReconciler` in [tracking.rs](../crates/waytrans-core/src/tracking.rs#L119-L294) | Cross-platform (`waytrans-core`) |
| Dialogue and choice layout | Filters OCR noise, merges aligned paragraph lines, separates speaker banners and stacked menu choices, wraps around adjacent columns, and resolves vertical collisions | `cluster_text_lines`, `resolve_subtitle_collisions` in [layout.rs](../crates/waytrans-core/src/layout.rs#L261-L705), `detect_block_roles_and_speakers` in [translator.rs](../crates/waytrans-core/src/translator.rs#L214-L302) | Cross-platform (`waytrans-core`) |
| Multi-engine translation and fallback | Supports `google`, OpenAI-compatible endpoints (including local Ollama), and `gemini`, with automatic failover to Google Translate and retry scheduling | `TranslatorService` in [translator.rs](../crates/waytrans-core/src/translator.rs#L436-L1211) | Cross-platform (`waytrans-core`) |
| Glossary and dialogue history | Injects recent dialogue turns and matched terms from a built-in 16-entry JA-EN list plus `~/.config/waytrans/glossary.json` | `GAME_GLOSSARY_JA_EN`, `load_user_glossary` in [translator.rs](../crates/waytrans-core/src/translator.rs#L36-L204) | Cross-platform (`waytrans-core`) |
| Persistent translation cache | Keeps a 2048-entry LRU in memory and atomically writes `translations.json` with context-aware (`:ctx:`, `:turn:`) and normalized (`:norm:`) keys | `BoundedLruCache`, `save_persistent_cache` in [translator.rs](../crates/waytrans-core/src/translator.rs#L55-L109, L473-L597) | Cross-platform (`waytrans-core`) |
| System tray controls | Exposes a StatusNotifierItem (`ksni`) icon for pause/resume, `In-Place`/`Above` style toggling, and quit | `WaytransTray` in [tray.rs](../crates/waytrans-cli/src/tray.rs#L89-L170) | Linux D-Bus SNI |
| Clipboard and notification fallback | Copies one-shot translations with `wl-copy` and sends desktop notifications via `notify-send` (falling back to stdout) | `copy_to_clipboard`, `notify_fallback` in [desktop.rs](../crates/waytrans-wayland/src/desktop.rs#L6-L44) | Linux Wayland |

## CLI flags

All flags are parsed by `Args` in [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L80-L164).

| Flag | Values / type | Default | Env var | Behavior |
| --- | --- | --- | --- | --- |
| `-s`, `--source` | `String` | `ja` | None | Source language for Tesseract mapping and translation |
| `-t`, `--target` | `String` | `en` | None | Target language for translation |
| `--timeout` | `u64` (seconds) | `10` | None | One-shot overlay display duration (`0` falls back to `10` seconds in code) |
| `--psm` | `i32` (`0..=13`) | `6` | None | Tesseract Page Segmentation Mode for one-shot mode (live mode picks `11` for fullscreen `all` or `6` for `--region` and `--zone bottom`) |
| `--no-overlay` | `bool` | `false` | None | Skips the floating overlay in one-shot mode and triggers `notify_fallback` |
| `--no-clipboard` | `bool` | `false` | None | Disables copying one-shot translations via `wl-copy` |
| `--notify` | `bool` | `false` | None | Sends a desktop notification alongside the one-shot overlay |
| `-l`, `--live` | `bool` | `false` | None | Starts live HUD mode, or stops an already-running live session |
| `--interval` | `f64` (`>= 0.05`) | `0.15` | None | Polling interval in seconds between live capture iterations |
| `--fullscreen` | `bool` | `true` | None | Fullscreen HUD flag (`run_live_loop` derives `use_fullscreen = !args.region`) |
| `--region` | `bool` | `false` | None | Prompts with `slurp` for a live scan region (`>= 25x15` px) instead of fullscreen |
| `--zone` | `all`, `bottom` | `all` | None | Scans either the full active monitor or its bottom 35% in fullscreen live mode |
| `--style` | `above`, `inplace` | `inplace` | None | Sets initial live overlay placement style |
| `--engine` | `auto`, `google`, `openai`, `gemini` | `auto` | `WAYTRANS_ENGINE` | Selects translation engine (`auto` uses local Ollama at `127.0.0.1:11434` when running, else Google) |
| `--api-url` | `Option<String>` | `None` | `WAYTRANS_API_URL` | Chat completions endpoint for `--engine openai` (defaults to `http://127.0.0.1:11434/v1/chat/completions`) |
| `--model` | `Option<String>` | `None` | `WAYTRANS_MODEL` | Model name for `openai` (default `qwen2.5:3b`) or `gemini` (default `gemini-2.5-flash-lite`) |
| `--font-family` | `Option<String>` | `None` | `WAYTRANS_FONT_FAMILY` | Custom font family name passed to `cosmic-text` overlay rendering |
| `--profile` | `Option<String>` | `None` | `WAYTRANS_PROFILE` | Glossary profile name loaded from `~/.config/waytrans/profiles/<name>.json` |
| `--no-tray` | `bool` | `false` | None | Disables the `ksni` StatusNotifierItem tray icon in live mode |
| `--stop-live` | `bool` | `false` | None | Stops any running live session and exits |
| `--setup-models` | `bool` | `false` | None | Downloads `tessdata_best` `jpn.traineddata` and `jpn_vert.traineddata` and exits |
| `-V`, `--verbose` | `bool` | `false` | `RUST_LOG` | Sets log level fallback to `debug` instead of `warn` when `RUST_LOG` is unset |
| `-v`, `--version` | Version flag | `None` | None | Prints `CARGO_PKG_VERSION (WAYTRANS_BUILD_ID)` and exits |

## Environment variables

| Variable | Consumer | Purpose and precedence |
| --- | --- | --- |
| `WAYTRANS_ENGINE` | `waytrans-cli` | Default value for `--engine` (`auto`, `google`, `openai`, or `gemini`) |
| `WAYTRANS_API_URL` | `waytrans-cli`, `waytrans-core` | Default for `--api-url`; falls back to `http://127.0.0.1:11434/v1/chat/completions` |
| `WAYTRANS_MODEL` | `waytrans-cli`, `waytrans-core` | Default for `--model`; falls back to `qwen2.5:3b` (`openai`) or `gemini-2.5-flash-lite` (`gemini`) |
| `WAYTRANS_FONT_FAMILY` | `waytrans-cli`, `waytrans-wayland` | Default for `--font-family` |
| `WAYTRANS_PROFILE` | `waytrans-cli`, `waytrans-core` | Default for `--profile` |
| `WAYTRANS_API_KEY` | `waytrans-core` | First env key checked for both `openai` and `gemini` engines |
| `GEMINI_API_KEY` | `waytrans-core` | Second env key checked for `gemini` |
| `GOOGLE_API_KEY` | `waytrans-core` | Third env key checked for `gemini` |
| `OPENAI_API_KEY` | `waytrans-core` | Second env key checked for `openai` |
| `GROQ_API_KEY` | `waytrans-core` | Third env key checked for `openai` |
| `OPENROUTER_API_KEY` | `waytrans-core` | Fourth env key checked for `openai` |
| `WAYTRANS_TESSDATA_FAST_DIR` | `waytrans-ocr` | Overrides `~/.local/share/tessdata_fast` when `fast_mode = true` |
| `WAYTRANS_TESSDATA_DIR` | `waytrans-ocr` | Overrides `~/.local/share/tessdata` for `tessdata_best` models |
| `TESSDATA_PREFIX` | `waytrans-ocr` | Fallback model search path before `/usr/share/tessdata` and `/usr/share/tesseract-ocr/*` |
| `RUST_LOG` | `waytrans-cli` | Tracing filter override; defaults to `debug` with `-V` or `warn` without it |

## Local files and configuration formats

All cache paths fall back to `/tmp/waytrans/` if `dirs::cache_dir()` is unavailable.

| File or directory | Purpose | Notes |
| --- | --- | --- |
| `~/.cache/waytrans/translations.json` | Persistent translation LRU cache | Flat JSON object (`HashMap<String, String>`), capped at `2048` entries in memory and written atomically via `translations.tmp.<pid>` |
| `~/.cache/waytrans/live.pid` | Active live HUD process ID | Written on `run_live_loop` start, polled on `--stop-live` or second `--live`, removed on exit |
| `~/.cache/waytrans/live.pid.lock` | Single-instance advisory lock | Locked with `flock(LOCK_EX | LOCK_NB)` and stores current PID |
| `~/.config/waytrans/glossary.json` | User-defined term and character map | Loaded by `TranslatorService` at startup (falls back to `/tmp/waytrans/glossary.json`) |
| `~/.config/waytrans/profiles/<name>.json` | Optional per-game glossary profile | Merged on top of `glossary.json` when `--profile <name>` or `WAYTRANS_PROFILE` is set |
| `~/.local/share/tessdata/` | Standard / `tessdata_best` models | Populated by `waytrans --setup-models` |
| `~/.local/share/tessdata_fast/` | Fast OCR models for live mode | Auto-populated on first live Japanese run if `jpn.traineddata` or `jpn_vert.traineddata` is missing |

`load_glossary_data` in [crates/waytrans-core/src/translator.rs](../crates/waytrans-core/src/translator.rs) accepts `"window_match"` patterns for automatic profile selection on Hyprland, `"characters"` mapped to either strings or structured objects (`name`, `pronouns`, `note`), `"terms"`, and flat top-level `"source": "target"` pairs.

```json
{
	"window_match": ["Persona 4 Golden", "steam_app_1113000"],
	"characters": {
		"花村陽介": {
			"name": "Yosuke Hanamura",
			"pronouns": "he/him"
		},
		"天城": {
			"name": "Yukiko Amagi",
			"pronouns": "she/her",
			"note": "female classmate"
		}
	},
	"terms": {
		"マヨナカテレビ": "the Midnight Channel"
	},
	"ジュネス": "Junes"
}
```

## System tray controls

When live mode runs without `--no-tray`, [crates/waytrans-cli/src/tray.rs](../crates/waytrans-cli/src/tray.rs) registers a `waytrans` StatusNotifierItem icon.

- **Icon badge.** Renders a `24x24` circular `文` badge in green `(64, 192, 128)` when active and gray `(110, 114, 128)` when paused.
- **Left-click (`activate`).** Toggles `enabled`, hiding the Wayland overlay when paused and clearing diff and text hashes on resume.
- **Pause or Enable Live Translation.** Mirrors the left-click toggle.
- **Style toggle.** Flips `OverlayStyle` between `Inplace` and `Above` and resets active sticky subtitles so the next iteration re-renders in the new style.
- **Quit waytrans.** Sets `running` to `false` so the live loop saves the translation cache, shuts down the overlay, and removes `live.pid`.
