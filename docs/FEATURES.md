# Waytrans features and reference

This document covers the execution modes, runtime features, CLI flags, environment variables, system tray controls, and local data files in `waytrans`.

## Execution modes

`waytrans` selects an execution path in `main` ([crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs)).

1. `--stop-live` signals an active live session to stop and exits.
2. `--setup-models` downloads models for the selected `--ocr-engine` and exits. `tesseract` fetches `tessdata_best` Japanese `jpn.traineddata` and `jpn_vert.traineddata` into `~/.local/share/tessdata`. `onnx` fetches `det.onnx`, `rec.onnx`, and `dict.txt` into `~/.local/share/waytrans/models/onnx` (or `--onnx-model-dir`). `auto` and `meiki` fetch the MeikiOCR models into `~/.local/share/waytrans/models/meiki` (or `--onnx-model-dir`).
3. `-l` or `--live` starts live HUD mode or stops an active session. If another live instance holds the lock, the new invocation signals it to stop and exits. On Linux, the lock is `flock` on `live.pid.lock`. On Windows, `WindowsLiveInstance` provides single-instance ownership.
   - With `--input vision` (default), the loop captures the screen, runs OCR, tracks stable text, translates asynchronously, and renders the overlay. Linux uses the PipeWire portal backend in `auto` mode with a `grim` fallback, or an explicit `portal`/`grim` backend. Windows uses `WindowsCapture` with `WGC`.
   - With `--input clipboard` or `--input stdin`, a zero-OCR `TextPipeSession` translates text fed from `wl-paste` polling or stdin lines. It accepts plain text or hook JSON payloads with `sentence`, `text`, `content`, `message`, `line`, or `original` fields plus optional `speaker`/`name`/`character`. Japanese source mode filters non-CJK noise and deduplicates repeated lines.
4. Running without those flags launches one-shot region capture. `slurp` selects a rectangle, `grim` captures it, the selected OCR backend extracts text, `TranslatorService` translates it with glossary/profile context, `wl-copy` copies the result unless `--no-clipboard` is set, and `WaylandLayerOverlay` renders the in-place overlay for `--timeout` seconds unless `--no-overlay` is set. `--timeout 0` falls back to `10` seconds even though the CLI help says it stays until Ctrl-C. With `--notify` or `--no-overlay`, a desktop notification is also sent.

```mermaid
sequenceDiagram
	actor User
	participant CLI as waytrans-cli
	participant Lock as live.pid.lock / live.pid
	participant Capture as Capture backend
	participant Engine as OCR + Translator
	participant Overlay as Overlay renderer

	Note over User,Overlay: One-shot region mode (default)
	User->>CLI: waytrans -s ja -t en
	CLI->>Capture: select_region_slurp + grim capture
	Capture-->>CLI: Frame
	CLI->>Engine: read_blocks_from_frame + contextual translation
	Engine-->>CLI: translated text
	CLI->>Overlay: update_subtitles + wl-copy / notification
	CLI->>Overlay: sleep timeout, then shutdown

	Note over User,Overlay: Live HUD mode (-l / --live)
	User->>CLI: waytrans --live
	CLI->>Lock: acquire single-instance lock
	Lock-->>CLI: lock acquired (start live loop)
	alt --input vision
		loop Every --interval seconds while running
			CLI->>Capture: capture frame (portal, grim, or WGC)
			CLI->>Engine: diff gate + settle gate + OCR + track + async translate
			CLI->>Overlay: update_subtitles (in-place)
		end
	else --input clipboard or stdin
		loop While text arrives
			CLI->>Engine: normalize hook text + async translate
			CLI->>Overlay: update_subtitles (in-place)
		end
	end
	User->>CLI: waytrans --live (second launch)
	CLI->>Lock: lock held -> signal stop
	Lock-->>User: Previous session exits cleanly
```

## Feature reference

| Feature | How it works | Key implementation | Platform status |
| --- | --- | --- | --- |
| OCR backend selection | `--ocr-engine auto` prefers MeikiOCR, then ONNX, then Tesseract. Explicit `meiki`, `onnx`, and `tesseract` values select one backend. Live Tesseract uses `tessdata_fast`; one-shot uses `tessdata_best`. | `DynamicOcr` in [crates/waytrans-ocr/src/lib.rs](../crates/waytrans-ocr/src/lib.rs) | Cross-platform (`waytrans-ocr`) |
| One-shot region translation | Prompts for a rectangle with `slurp`, captures via `grim`, runs the selected OCR backend, translates with profile context, copies to clipboard, and shows a timed overlay | `run_oneshot` in [main.rs](../crates/waytrans-cli/src/main.rs) | Linux Wayland (`waytrans-windows` has its own Windows implementation) |
| Live HUD toggle | Runs a continuous polling loop with single-instance lock and PID file so a second `--live` call stops the active session | `run_live_loop`, `acquire_live_lock`, `stop_live` in [main.rs](../crates/waytrans-cli/src/main.rs) | Linux Wayland and Windows |
| Zero-OCR text pipe | Feeds clipboard or stdin text through a hook payload normalizer, speaker parser, and deduplicator into the live overlay without screen capture or OCR. Optional `--region` anchors subtitles to a selected box. | `run_text_pipe_loop` in [main.rs](../crates/waytrans-cli/src/main.rs), `TextPipeSession` and `TextPipeNormalizer` in [text_pipe.rs](../crates/waytrans-core/src/text_pipe.rs) and [live.rs](../crates/waytrans-core/src/live.rs) | Linux Wayland (`wl-paste` for clipboard mode) |
| Scan scope selection | Captures the active monitor (`--fullscreen`, default), the bottom 35% of the monitor (`--zone bottom`), or a user-selected rectangle (`--region`) | `WaylandCapture`, `get_active_monitor_geometry`, `select_region_slurp` in [capture.rs](../crates/waytrans-wayland/src/capture.rs) | Linux Wayland |
| Wayland capture backends | `--capture-backend auto` tries the overlay-excluding PipeWire portal first and falls back to `grim`. `portal` and `grim` force one backend. | `WaylandCapture`, `PipeWirePortalCapture`, `GrimCapture` in [capture.rs](../crates/waytrans-wayland/src/capture.rs) and [portal.rs](../crates/waytrans-wayland/src/portal.rs) | Linux Wayland |
| Click-through Wayland overlay | Renders onto `Layer::Overlay` with an empty `wl_region` input shape and `KeyboardInteractivity::None` so mouse and keyboard events pass through | `WaylandLayerOverlay` in [overlay.rs](../crates/waytrans-wayland/src/overlay.rs) | Linux Wayland (`zwlr_layer_shell_v1`) |
| In-place overlay and appearance | Draws sampled or fallback dark rounded pills over source text with adaptive contrast, renders translated speaker nameplates anchored to sampled nameplate surfaces, constrains shaped text ink inside cover rects, and applies custom font family, font scale, outline color, and contrast mode from CLI flags or `~/.config/waytrans/config.json` | `render_item_to_pixmap` in [overlay.rs](../crates/waytrans-wayland/src/overlay.rs), `OverlayAppearance` in [appearance.rs](../crates/waytrans-core/src/appearance.rs) | Cross-platform appearance (`waytrans-core`) with Wayland/Windows renderers |
| Smart VN pipeline | Uses quiet-frame settle gating on overlay-excluding capture, filters static HUD noise, separates dialogue/choice/speaker roles, merges wrapped lines, resolves collisions, and tracks sticky subtitles | `PixelSettleGate` in [settle.rs](../crates/waytrans-core/src/settle.rs), layout and role detection in [layout.rs](../crates/waytrans-core/src/layout.rs) and [translator.rs](../crates/waytrans-core/src/translator.rs) | Cross-platform (`waytrans-core`) |
| Dual-polarity preprocessing | Detects white pills and orange speaker banners, then applies local adaptive thresholding for both light-on-dark and dark-on-light text | `preprocess_frame` in [preprocess.rs](../crates/waytrans-core/src/preprocess.rs) | Cross-platform (`waytrans-core`) |
| In-place overlay masking and peek | Masks active pill rectangles from diffing and OCR, monitors a `48x24` border ring, keeps a 2-slot dark/light `SurfacePalette` for zero-hide choice highlight swaps, and briefly reveals the screen when underlying text changes | `border_ring_signature` in [diff.rs](../crates/waytrans-core/src/diff.rs), peek and palette helpers in [live.rs](../crates/waytrans-core/src/live.rs) | Cross-platform core and Wayland overlay |
| Multi-frame stability and tracking | Requires 2 consistent reads (`>= 0.85` LCS similarity) unless cached, detects typewriter growth, gates sticky subtitles across scene cuts, and evicts stale sticky subtitles immediately on source change with disjoint raw blocks | `StableReadTracker`, `SubtitleReconciler` in [tracking.rs](../crates/waytrans-core/src/tracking.rs) | Cross-platform (`waytrans-core`) |
| Dialogue and choice layout | Filters OCR noise, merges aligned paragraph lines, separates speaker banners and stacked menu choices, wraps around adjacent columns, and resolves vertical collisions | `cluster_text_lines`, `resolve_subtitle_collisions` in [layout.rs](../crates/waytrans-core/src/layout.rs), `detect_block_roles_and_speakers` in [translator.rs](../crates/waytrans-core/src/translator.rs) | Cross-platform (`waytrans-core`) |
| Multi-engine translation and fallback | Supports `google`, OpenAI-compatible endpoints (including local Ollama with `keep_alive: -1` session retention), and `gemini`, with automatic failover to Google Translate, retries, and pure glossary translation for covered speaker names | `TranslatorService` in [translator.rs](../crates/waytrans-core/src/translator.rs) | Cross-platform (`waytrans-core`) |
| Context-aware translation | Maintains a 500-turn ring-buffer session ledger wired into `LiveSession`, per-profile `CharacterCard` registry with edit-distance-1 resolution, immutable budget-capped `ContextPack` assembly (`6,000`-char default), speaker-aware/glossary-versioned cache keys, first-accepted-wins term locks with locked-name enforcement (max 1 corrective retry), 50-turn rolling summaries (`<= 200` words, non-blocking worker), and versioned per-profile cache persistence | `SessionLedger`, `CharacterRegistry`, `ContextPack` in [context.rs](../crates/waytrans-core/src/context.rs), wired in [live.rs](../crates/waytrans-core/src/live.rs) | Cross-platform (`waytrans-core`) |
| Glossary, builtin profiles, and window matching | Ships builtin profiles for Persona 4 Golden, Steins;Gate, Danganronpa, and Ace Attorney. Merges `~/.config/waytrans/glossary.json` with `~/.config/waytrans/profiles/<name>.json`. Auto-selects a profile from active or open windows (`hyprctl` on Wayland, `EnumWindows` on Windows) when `--profile` is unset. | `builtin_profiles`, `load_glossary_data`, `find_profile_for_windows` in [translator.rs](../crates/waytrans-core/src/translator.rs), `get_open_window_identities` in [capture.rs](../crates/waytrans-wayland/src/capture.rs) and [desktop.rs](../crates/waytrans-windows/src/desktop.rs) | Cross-platform (`waytrans-core`), Wayland and Windows |
| Persistent translation cache | Keeps a 2048-entry LRU in memory and atomically writes `translations.json`. Keys are namespaced by engine and profile and include context (`:ctx:`), turn (`:turn:`), normalized (`:norm:`), and speaker (`:speaker:`) variants. | `BoundedLruCache`, `save_persistent_cache` in [translator.rs](../crates/waytrans-core/src/translator.rs) | Cross-platform (`waytrans-core`) |
| Verification and CI gates | Runs deterministic translation evals, a replay frame-sequence corpus, a 20-loop replay soak with ghost/blink and scene-change p50/p95 latency metrics, a nightly integration workflow, and release-gate parity | `soak_replay.rs`, `context_ledger.rs`, `verification_gates.rs` in [crates/waytrans-core/tests/](../crates/waytrans-core/tests/), workflows in [.github/workflows/](../.github/workflows/) | CI & local test suite |
| System tray controls | Exposes a StatusNotifierItem (`ksni`) icon for pause/resume and quit | `WaytransTray` in [tray.rs](../crates/waytrans-cli/src/tray.rs) | Linux D-Bus SNI |
| Clipboard and notification fallback | Copies one-shot translations with `wl-copy` (Windows clipboard API on Windows) and sends desktop notifications via `notify-send` (Windows API on Windows, falling back to stdout) | `copy_to_clipboard`, `notify_fallback` in [desktop.rs](../crates/waytrans-wayland/src/desktop.rs) and [desktop.rs](../crates/waytrans-windows/src/desktop.rs) | Linux Wayland and Windows |

## CLI flags

All flags are parsed by `Args` in [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs).

| Flag | Values / type | Default | Env var | Behavior |
| --- | --- | --- | --- | --- |
| `-s`, `--source` | `String` | `ja` | None | Source language for OCR mapping and translation |
| `-t`, `--target` | `String` | `en` | None | Target language for translation |
| `--timeout` | `u64` (seconds) | `10` | None | One-shot overlay display duration (`0` falls back to `10` seconds in code) |
| `--psm` | `i32` (`0..=13`) | `6` | None | Tesseract Page Segmentation Mode for one-shot mode. Live vision mode picks `11` for fullscreen `all` or `6` for `--region` and `--zone bottom` |
| `--no-overlay` | `bool` | `false` | None | Skips the floating overlay in one-shot mode and triggers a desktop notification |
| `--no-clipboard` | `bool` | `false` | None | Disables copying one-shot translations to the clipboard |
| `--notify` | `bool` | `false` | None | Sends a desktop notification alongside the one-shot overlay |
| `-l`, `--live` | `bool` | `false` | None | Starts live HUD mode, or stops an already-running live session |
| `--interval` | `f64` (`>= 0.05`) | `0.05` | None | Polling interval in seconds between live capture iterations |
| `--fullscreen` | `bool` | `true` | None | Fullscreen HUD flag. Live mode uses fullscreen unless `--region` is set |
| `--region` | `bool` | `false` | None | Prompts with `slurp` for a live scan region (`>= 25x15` px). In text-pipe mode, anchors subtitles to the selected box |
| `--zone` | `all`, `bottom` | `all` | None | Scans either the full active monitor or its bottom 35% in fullscreen vision mode |
| `--engine` | `auto`, `google`, `openai`, `gemini` | `auto` | `WAYTRANS_ENGINE` | Selects translation engine (`auto` uses `--api-url` or a local Ollama model when available, else Google) |
| `--api-url` | `Option<String>` | `None` | `WAYTRANS_API_URL` | Chat completions endpoint for `openai` (defaults to `http://127.0.0.1:11434/v1/chat/completions`) |
| `--model` | `Option<String>` | `None` | `WAYTRANS_MODEL` | Model name for `openai` (default `qwen2.5:3b` when none detected) or `gemini` (default `gemini-2.5-flash-lite`) |
| `--font-family` | `Option<String>` | `None` | `WAYTRANS_FONT_FAMILY` | Custom font family name passed to `cosmic-text` overlay rendering |
| `--font-scale` | `Option<f32>` (`0.5..=2.5`) | `1.0` | `WAYTRANS_FONT_SCALE` | Subtitle font size multiplier |
| `--outline-color` | `Option<String>` (`#RRGGBB` or `#RRGGBBAA`) | `#000000` | `WAYTRANS_OUTLINE_COLOR` | Subtitle outline color |
| `--contrast` | `auto`, `high`, `light`, `dark` | `auto` | `WAYTRANS_CONTRAST` | Subtitle contrast mode |
| `--config` | `Option<PathBuf>` | `~/.config/waytrans/config.json` | `WAYTRANS_CONFIG` | JSON appearance config file path |
| `--profile` | `Option<String>` | `None` | `WAYTRANS_PROFILE` | Glossary profile name loaded from `~/.config/waytrans/profiles/<name>.json` |
| `--capture-backend` | `auto`, `portal`, `grim` | `auto` | `WAYTRANS_CAPTURE_BACKEND` | Wayland live capture backend. `auto` tries portal then falls back to grim |
| `--input` | `vision`, `clipboard`, `stdin` | `vision` | `WAYTRANS_INPUT` | Live input source. `clipboard` and `stdin` use the zero-OCR text pipe |
| `--settle-frames` | `u32` | `2` | None | Quiet frames required before OCR runs on overlay-excluding vision capture (`0` disables) |
| `--ocr-engine` | `auto`, `meiki`, `onnx`, `tesseract` | `auto` | `WAYTRANS_OCR_ENGINE` | OCR backend engine. `auto` prefers MeikiOCR, then ONNX, then Tesseract |
| `--onnx-model-dir` | `Option<PathBuf>` | `~/.local/share/waytrans/models/onnx` or `.../meiki` | `WAYTRANS_ONNX_MODEL_DIR` | Directory containing `det.onnx`, `rec.onnx`, and `dict.txt` |
| `--no-tray` | `bool` | `false` | None | Disables the `ksni` StatusNotifierItem tray icon in live mode |
| `--stop-live` | `bool` | `false` | None | Stops any running live session and exits |
| `--setup-models` | `bool` | `false` | None | Downloads models for the selected `--ocr-engine` and exits |
| `-V`, `--verbose` | `bool` | `false` | `RUST_LOG` | Sets log level fallback to `debug` instead of `warn` when `RUST_LOG` is unset |
| `-v`, `--version` | Version flag | `None` | None | Prints `CARGO_PKG_VERSION (WAYTRANS_BUILD_ID)` and exits |

## Environment variables

| Variable | Consumer | Purpose and precedence |
| --- | --- | --- |
| `WAYTRANS_ENGINE` | `waytrans-cli` | Default value for `--engine` (`auto`, `google`, `openai`, or `gemini`) |
| `WAYTRANS_API_URL` | `waytrans-cli`, `waytrans-core` | Default for `--api-url`; falls back to `http://127.0.0.1:11434/v1/chat/completions` |
| `WAYTRANS_MODEL` | `waytrans-cli`, `waytrans-core` | Default for `--model`; falls back to `qwen2.5:3b` (`openai`) or `gemini-2.5-flash-lite` (`gemini`) |
| `WAYTRANS_FONT_FAMILY` | `waytrans-cli`, `waytrans-wayland` | Default for `--font-family` |
| `WAYTRANS_FONT_SCALE` | `waytrans-cli` | Default for `--font-scale` |
| `WAYTRANS_OUTLINE_COLOR` | `waytrans-cli` | Default for `--outline-color` |
| `WAYTRANS_CONTRAST` | `waytrans-cli` | Default for `--contrast` |
| `WAYTRANS_CONFIG` | `waytrans-cli` | Default for `--config` |
| `WAYTRANS_PROFILE` | `waytrans-cli`, `waytrans-core` | Default for `--profile` |
| `WAYTRANS_CAPTURE_BACKEND` | `waytrans-cli` | Default for `--capture-backend` |
| `WAYTRANS_INPUT` | `waytrans-cli` | Default for `--input` |
| `WAYTRANS_OCR_ENGINE` | `waytrans-cli` | Default for `--ocr-engine` |
| `WAYTRANS_ONNX_MODEL_DIR` | `waytrans-cli`, `waytrans-ocr` | Default for `--onnx-model-dir`; also used as the model directory for `meiki` when explicitly set |
| `WAYTRANS_MEIKI_MODEL_DIR` | `waytrans-ocr` | Overrides the default MeikiOCR model directory |
| `WAYTRANS_MEIKI_DET_URL`, `WAYTRANS_MEIKI_REC_URL`, `WAYTRANS_MEIKI_DICT_URL` | `waytrans-ocr` | Override MeikiOCR model download URLs for `--setup-models` |
| `WAYTRANS_ONNX_DET_URL`, `WAYTRANS_ONNX_REC_URL`, `WAYTRANS_ONNX_DICT_URL` | `waytrans-ocr` | Override ONNX OCR model download URLs for `--setup-models` |
| `WAYTRANS_ORT_DYLIB_PATH`, `ORT_DYLIB_PATH` | `waytrans-ocr` | Override the ONNX Runtime dynamic library path |
| `WAYTRANS_API_KEY` | `waytrans-core` | First env key checked for both `openai` and `gemini` engines |
| `GEMINI_API_KEY` | `waytrans-core` | Second env key checked for `gemini` |
| `GOOGLE_API_KEY` | `waytrans-core` | Third env key checked for `gemini` |
| `OPENAI_API_KEY` | `waytrans-core` | Second env key checked for `openai` |
| `GROQ_API_KEY` | `waytrans-core` | Third env key checked for `openai` |
| `OPENROUTER_API_KEY` | `waytrans-core` | Fourth env key checked for `openai` |
| `WAYTRANS_TESSDATA_FAST_DIR` | `waytrans-ocr` | Overrides `~/.local/share/tessdata_fast` when `fast_mode = true` |
| `WAYTRANS_TESSDATA_DIR` | `waytrans-ocr` | Overrides `~/.local/share/tessdata` for `tessdata_best` models and as a fallback for fast mode |
| `TESSDATA_PREFIX` | `waytrans-ocr` | Fallback model search path before `/usr/share/tessdata` and `/usr/share/tesseract-ocr/*` |
| `WAYTRANS_RENDER_OUT_DIR` | `waytrans-wayland` | Optional debug output directory for rendered pixmaps |
| `RUST_LOG` | `waytrans-cli` | Tracing filter override; defaults to `debug` with `-V` or `warn` without it |

## Local files and configuration formats

Cache paths fall back to `/tmp/waytrans/` if `dirs::cache_dir()` is unavailable. Config paths fall back to `/tmp/waytrans/` for glossary and profiles.

| File or directory | Purpose | Notes |
| --- | --- | --- |
| `~/.cache/waytrans/translations.json` | Persistent translation LRU cache | Flat JSON object (`HashMap<String, String>`), capped at `2048` entries in memory and written atomically via a `translations.tmp.<pid>.<seq>` temp file |
| `~/.cache/waytrans/live.pid` | Active live HUD process ID | Written on live start, polled on `--stop-live` or second `--live`, removed on exit |
| `~/.cache/waytrans/live.pid.lock` | Single-instance advisory lock | Locked with `flock(LOCK_EX | LOCK_NB)` on Linux |
| `~/.config/waytrans/config.json` | Overlay appearance config | Accepts `appearance` section or flat keys for `font_family`, `font_scale`, `outline_color`, `contrast`. Missing default file is ignored; an explicit `--config` path must exist |
| `~/.config/waytrans/glossary.json` | User-defined term and character map | Loaded by `TranslatorService` at startup (falls back to `/tmp/waytrans/glossary.json`) |
| `~/.config/waytrans/profiles/<name>.json` | Optional per-game glossary profile | Merged on top of `glossary.json` when `--profile <name>`, `WAYTRANS_PROFILE`, or window matching selects it |
| `~/.local/share/waytrans/models/meiki/` | MeikiOCR models (`det.onnx`, `rec.onnx`, `dict.txt`) | Default for `--ocr-engine auto|meiki`; overridable with `--onnx-model-dir` or `WAYTRANS_MEIKI_MODEL_DIR` |
| `~/.local/share/waytrans/models/onnx/` | ONNX scene-text models (`det.onnx`, `rec.onnx`, `dict.txt`) | Default for `--ocr-engine onnx`; overridable with `--onnx-model-dir` or `WAYTRANS_ONNX_MODEL_DIR` |
| `~/.local/share/tessdata/` | Standard / `tessdata_best` models | Populated by `waytrans --setup-models --ocr-engine tesseract` |
| `~/.local/share/tessdata_fast/` | Fast OCR models for live Tesseract mode | Auto-populated on first live Japanese run if `jpn.traineddata` or `jpn_vert.traineddata` is missing |

`load_glossary_data` in [crates/waytrans-core/src/translator.rs](../crates/waytrans-core/src/translator.rs) accepts `"window_match"` patterns for automatic profile selection, `"characters"` mapped to either strings or structured objects (`name`, `pronouns`, `note`), `"terms"`, and flat top-level `"source": "target"` pairs.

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

When live mode runs without `--no-tray`, [crates/waytrans-cli/src/tray.rs](../crates/waytrans-cli/src/tray.rs) registers a `waytrans` StatusNotifierItem icon on Linux.

- **Icon badge.** Renders a `24x24` circular `文` badge in green `(64, 192, 128)` when active and gray `(110, 114, 128)` when paused.
- **Left-click (`activate`).** Toggles `enabled`, hiding the overlay and cancelling pending translation work when paused and restoring visibility on resume.
- **Pause or Enable Live Translation.** Mirrors the left-click toggle.
- **Quit waytrans.** Sets `running` to `false` so the live loop saves the translation cache, shuts down the overlay, and removes `live.pid`.
