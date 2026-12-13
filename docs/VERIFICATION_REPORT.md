# Waytrans Verification Gate Report

Measured on 2026-12-13 against branch `chore/live-verification-gates` (branched from `test` at `5f30b94`) on Linux (CachyOS), `XDG_CURRENT_DESKTOP=Hyprland`, `WAYLAND_DISPLAY=wayland-1`, active monitor `DP-2` (`1920x1080`, `scale=1`).

## Reproducible harness

Run all automated and live Wayland gates with:

```bash
./scripts/verify_gates.sh --all
```

Run individual gates as needed:

```bash
./scripts/verify_gates.sh --unit
./scripts/verify_gates.sh --geometry
./scripts/verify_gates.sh --idle-cpu 10 --capture-backend grim
./scripts/verify_gates.sh --soak 3600 --capture-backend portal
```

## Gate results

| Gate | Target | Measured result | Status | Evidence |
| --- | --- | --- | --- | --- |
| Workspace unit + 5 real OCR fixtures (`validate.sh --strict-fixtures --bench`) | All pass | 38/38 passed, 5-fixture bench `1562 ms` (`1.49s` test time) | Passed | `validate.sh --strict-fixtures --bench` |
| Translation cache hit latency (REQ-6) | `< 1 ms`, 0 network calls | `1 us` (release), `23 us` (debug), 0 network calls | Passed | `crates/waytrans-core/tests/verification_gates.rs` |
| Delayed translation scene-clear dismiss (REQ-7) | `< 250 ms` during `3000 ms` delay | Passed (stale generation dropped, overlay dismissed `< 250 ms`) | Passed | `live::tests::drops_3000ms_delayed_translation_after_scene_clear_under_250ms` |
| Static-frame live loop idle CPU at `150 ms` (REQ-1) | `< 2%` CPU, 0 extra OCR calls | `0.33%` CPU across 20 ticks (`3.01s`, `1920x1080`), 0 extra OCR calls | Passed | `verification_gates::static_frame_idle_loop_skips_redundant_ocr_and_stays_low_cpu` |
| Live Hyprland `--stop-live` shutdown latency (REQ-1) | `< 1500 ms` | `59 ms` to `64 ms` | Passed | `verify_gates.sh --idle-cpu` |
| Live Hyprland `OutputHandler` geometry (REQ-8) | Matches compositor bounds without `hyprctl` | Bound `wl_output v4` and `zxdg_output_manager_v1 v3` on `DP-2` (`1920x1080`, `scale=1`) | Passed (Hyprland only) | `verify_gates.sh --geometry` |
| Live Hyprland smoke soak (`15s`, `grim`, `150 ms`) | 0 crashes, stable RSS | `0` crashes, RSS `187492 KB -> 187500 KB` (`+8 KB` delta) | Passed (smoke) | `verify_gates.sh --soak 15` |
| Live active-desktop `grim` CPU (non-static screen) | Diagnostic observation | `122.67%` to `185.49%` multi-core CPU while desktop UI animates | Observed | `verify_gates.sh --idle-cpu` (`Estimating resolution as 121` every ~0.7s) |

## Remaining operator HITL gates

These gates were not marked complete because they require longer unattended time or environments not installed on this host:

- **1-hour continuous live soak (REQ-1)**: Run `./scripts/verify_gates.sh --soak 3600 --capture-backend portal` over an active game or visual novel window and confirm zero crashes and stable RSS.
- **Static-desktop live `portal` idle CPU (REQ-1)**: Run `./scripts/verify_gates.sh --idle-cpu 30 --capture-backend portal` on a genuinely static desktop (no animating terminal or browser widgets) to confirm `< 2%` CPU end-to-end with PipeWire capture.
- **Second Wayland compositor geometry (REQ-8)**: Neither `sway` nor `river` is installed on this host. Run `./scripts/verify_gates.sh --geometry` on Sway or River with a non-1080p or scaled display.
- **Portal 60-second animated flicker and self-OCR check (PR-3)**: Record a 60-second live session with `--capture-backend portal --style inplace` and verify zero hide-to-peek flicker and zero translated English text in OCR debug logs.
