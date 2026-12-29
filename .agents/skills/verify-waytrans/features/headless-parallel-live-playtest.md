# Headless parallel live playtest

Launch one or more GUI apps (with optional `waytrans --live` sidecars and isolated XDG dirs) on offscreen Hyprland headless outputs in parallel, drive real keyboard and mouse input without stealing focus, inspect mounted layer-shell overlays, and capture PNG screenshots for verification.

## Sub-features

- `parallel-batch-shot` launches multiple apps concurrently with `--jobs N` on isolated `wtshot-<pid>-<id>` headless outputs and captures cropped window or full output PNGs.
- `sidecar-isolated-xdg` spawns a sidecar (such as `waytrans --live --no-tray --capture-backend ext-copy`) after the app maps, auto-enabling `--isolate-xdg` (always in `session start`, and whenever `isolate_xdg` is omitted in a manifest) and expanding `{output}`, `{workspace}`, `{address}`, `{x}`, `{y}`, `{width}`, `{height}`, `{window_geom}`, and `{xdg_cache}` / `{xdg_config}` / `{xdg_state}` without touching `~/.cache/waytrans`.
- `interactive-playtest-session` manages named headless sessions (`session start|shot|key|click|move|scroll|layers|list|stop`) so an agent can observe screenshots, advance dialogue or click choices via `zwlr_virtual_pointer_manager_v1` and `send_shortcut`, verify layer-shell overlays, and tear down cleanly.

## How to get to it (user POV)

- Build the binary with `cargo build -p waytrans-shot`.
- Run parallel ad-hoc captures with `./target/debug/waytrans-shot --app "<cmd>" --jobs 4 --crop window --out-dir <dir> --json`.
- Run scripted multi-step playtests with `./target/debug/waytrans-shot --manifest <jobs.json> --jobs 4 --out-dir <dir> --json`.
- Drive an interactive agent playtest loop with `./target/debug/waytrans-shot session <start|shot|key|click|move|scroll|layers|list|stop>`.

## Driving it with control-waytrans

Preconditions:

- Hyprland session is reachable (`hyprctl` and `grim` on `PATH`, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` set).
- `target/debug/waytrans-shot` is built (`cargo build -p waytrans-shot`) and `target/debug/waytrans` is built if testing live overlays.

- **Build and unit-test `waytrans-shot`.** Run `cargo test -p waytrans-shot && cargo build -p waytrans-shot`. All unit tests pass and `target/debug/waytrans-shot` is produced.
- **Start an interactive headless playtest session.** Run `./target/debug/waytrans-shot session start --name vn1 --app "<game-cmd>" --sidecar "./target/debug/waytrans --live --no-tray --capture-backend ext-copy" --json`. Command exits `0` and prints JSON with `output_name`, `workspace_id`, `window_address`, `window_geometry`, `app_pid`, `sidecar_pid`, and isolated `xdg_dir`.
- **Capture before/after frames while driving input.** Run `./target/debug/waytrans-shot session shot --name vn1 --crop output --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/headless-playtest/01-before.png"`, send `./target/debug/waytrans-shot session key --name vn1 --key Return` or `./target/debug/waytrans-shot session click --name vn1 --x 500 --y 500 --norm`, then capture `02-after.png`. Both PNGs are non-empty and reflect the state transition.
- **Inspect mounted layer-shell overlays.** Run `./target/debug/waytrans-shot session layers --name vn1 --json`. Output lists active layer-shell surfaces on `wtsess-vn1` with `level`, `namespace`, and `rect`.
- **Tear down session and confirm zero monitor leaks.** Run `./target/debug/waytrans-shot session stop --name vn1` and confirm `hyprctl monitors -j` no longer contains `wtsess-vn1`.
- **Negative check.** Run `./target/debug/waytrans-shot session shot --name does-not-exist --out /tmp/waytrans-shot-missing.png`. Command exits `2` with `error: session error: session 'does-not-exist' not found in <sessions_dir>`.

## Gotchas

- Always pass `--crop output` when verifying `waytrans` layer-shell overlays; `--crop window` captures only the target app's bounding box and may clip overlays rendered outside it.
- Do not pass removed `--capture-backend grim` to a `waytrans` sidecar; use `--capture-backend ext-copy` (or `--capture-backend composited --allow-composited` with a valid safety flag such as `--manual-scan` or `--non-overlapping --zone bottom`). `waytrans-shot` itself still captures screenshots via `grim`.
- Hyprland shifts global X coordinates of remaining headless outputs when an earlier parallel output is removed; for `--crop window` and pointer actions, `waytrans-shot` queries live window geometry by `window_address` via `resolve_live_rect` and then holds `layout_lock.read()` around `desktop_bounds()` and the `grim`/pointer step (`--crop output` invokes `grim -o <output_name>` directly), so always drive captures and clicks through `waytrans-shot` rather than caching coordinates externally.
- Always run `waytrans-shot session stop --name <name>` (or `session stop --all`) after finishing or failing so no background apps or headless monitors remain.
