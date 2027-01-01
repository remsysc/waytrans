---
name: project-goals
description: >-
  Project goals, priority order, verification bars, and non-goals for the waytrans repository.
---

# Project goals

## Overall goal

Deliver an instant, click-through, in-place Wayland screen translator for Japanese visual novels and desktop media that replaces source text cleanly without ghosts, blinks, or name/context drift while staying fast and low-overhead during live play.

## Priority order

1. **G1.** Visual integrity and faithful in-place overlay: zero surviving ghosts after scene cuts, zero post-settle blinks, zero uncovered source ink, zero overlay bleed over occluding foreground windows, and zero self-capture feedback loops.
2. **G2.** Fast, accurate multi-style text extraction: extract dialogue, speaker nameplates, choices, and NVL pages quickly and cleanly across diverse visual novel styles while rejecting HUD chrome and cursor artifacts.
3. **G3.** Context-faithful translation and term consistency: preserve locked character romanizations, idioms, pronouns, and glossary terms across turns and scene cuts without invented names or CJK leaks.
4. **G4.** Reading-speed responsiveness and low idle overhead: update settled scenes quickly without slow requests blocking newer scenes, serve cache hits in under 1 ms, and avoid redundant OCR or CPU burn on static frames.
5. **G5.** Reliable CLI lifecycle, capture contracts, and delivery gates: keep workspace builds, single-instance locking, capture-mode contracts, installer freshness checks, and trace/recording verification gates green on clean checkouts.

## Subsystem verification bars

### Overlay rendering, masking, and Wayland capture (`G1`)

- **Metric.** Multi-VN deterministic e2e pipeline pass rate (legibility, cursor and glyph masking, choice containment, ink containment, occlusion clipping) plus live `ext-copy` overlay isolation when a live Wayland session is verified.
- **Command.** `cargo test -p waytrans-wayland --test e2e_multi_vn_pipeline -- --nocapture` (live Wayland isolation bar: `cargo test -p waytrans-wayland --test ext_copy_live_gate -- --ignored --nocapture`)
- **Baseline.** 2026-12-30 (`be4e858`): `e2e_multi_vn_pipeline` 7/7 passed (`0` failed, `0` ignored); `waytrans-wayland` lib tests 82/82 passed. Live `ext_copy_live_gate`: PASS (`frames=100`, `max_magenta_delta=0`, `commits=10`, alternating `slots=[0,1,...]`, `4.90s`).
- **Bar.** Deterministic e2e 100% pass (`>= 7` tests, `0` uncovered source ink, `0` text ink outside cover rects); live `ext_copy_live_gate` `max_magenta_delta = 0` across `100` frames and `10/10` alternating buffer commits (`CANT_TELL` when headless or skipped).
- **Guardrail.** Output must report `>= 7 passed` and `0 ignored` for `e2e_multi_vn_pipeline`; live `ext_copy_live_gate` must confirm `frames=100` and `commits=10`. Never report `PASS` on skipped fixture PNGs or an unrun live gate.
- **External metrics.** Real-game visual polish across uncaptured VN titles and real 60 fps screen recordings (`external-only`, verified via `WAYTRANS_TRACE` and `scripts/check-recording-trace.py`).

### Adaptive layout and scene classification (`G1`, `G2`)

- **Metric.** ADV dialogue, choice menu, and NVL page archetype classification; normalized `[0.0..1.0]` `dialogue_slot`, `speaker_slot`, and `choice_region` learning, persistence, resize projection, occlusion learning guard, mode-switch decay, and static HUD filtering.
- **Command.** `cargo test -p waytrans-core --lib vn_layout::tests -- --nocapture && cargo test -p waytrans-core --test vn_architecture_suite -- --nocapture`
- **Baseline.** 2026-12-30 (`be4e858`): `vn_layout::tests` 4/4 passed; `vn_architecture_suite` 22/22 passed.
- **Bar.** 100% pass (`>= 4` slot-learning/persistence/decay tests and `>= 22` VN architecture tests, `0` ignored), proving slot promotion in `<= 3` clean turns, zero slot mutation on occluded frames, resize invariance, and clean ADV/choice/NVL separation.
- **Guardrail.** Output must confirm `>= 4 passed` in `vn_layout::tests` and `>= 22 passed` in `vn_architecture_suite` with `0 ignored`.

### Scene engine, stability, and replay soak (`G1`, `G4`)

- **Metric.** 20-loop replay soak surviving ghosts, post-settle blinks, scene-change latency (`p50`/`p95`), queue wait latency, cache hit rate, OCR calls per settled scene, and scene-engine state invariants.
- **Command.** `cargo test -p waytrans-core --test soak_replay --test scene_engine_properties -- --nocapture`
- **Baseline.** 2026-12-30 (`be4e858`): `soak_replay` 3/3 passed (`20` loops, `16` renders/loop = `320` total renders): `surviving_ghosts = 0`, `blinks_after_settle = 0`, `scene_change_p50_ms = 150.0`, `scene_change_p95_ms = 300.0`, `queue_wait_p50_ms = 0.010`, `queue_wait_p95_ms = 0.014`, `cache_hit_rate = 0.974`, `ocr_calls_per_settled_scene = 1.38`. `scene_engine_properties` 7/7 passed.
- **Bar.** `surviving_ghosts = 0`, `blinks_after_settle = 0`, `scene_change_p95_ms <= 350.0`, `cache_hit_rate >= 0.85`, `ocr_calls_per_settled_scene <= 1.50`, and 100% property tests passing.
- **Guardrail.** Every soak loop must report `renders > 0`, both `synthetic_ghost_regression_fails_soak` and `known_delay_fixture_produces_expected_scene_change_latency` must pass (proving the harness catches ghosts and measures real delay), and `scene_engine_properties` must run `>= 7` tests with `0 ignored`.

### OCR engines and fixture accuracy (`G2`)

- **Metric.** Tracked PNG fixture assertions (`tests/fixtures/expected.json` and VN bug manifest) plus filtered average CER and per-block extraction latency across installed OCR backends (`tesseract`, `onnx`, `meiki`).
- **Command.** `cargo test -p waytrans-ocr --test fixtures_test -- --nocapture`
- **Baseline.** 2026-12-30 (`be4e858`): `fixtures_test` 7/7 passed (`0` failed, `0` ignored); `waytrans-ocr` lib tests 23/23 passed. A/B benchmark across 9 fixtures: `tesseract` `filtered_avg_cer=0.012`, `per_block=222.1ms`, `total=4887.2ms`; `onnx` `filtered_avg_cer=0.059`, `per_block=84.6ms`, `total=1776.4ms`; `meiki` `filtered_avg_cer=0.055`, `per_block=68.4ms`, `total=1504.9ms`.
- **Bar.** 100% fixture pass (`>= 7` tests, `0` skipped); `tesseract` `filtered_avg_cer <= 0.020`; `meiki` `filtered_avg_cer <= 0.060` and `per_block <= 80.0ms`; `onnx` `filtered_avg_cer <= 0.065` and `per_block <= 100.0ms`.
- **Guardrail.** Output must contain `[ocr-bench] SUMMARY` lines and never print `Skipping fixture OCR test`; if `jpn.traineddata` or a neural model is missing locally, report `CANT_TELL` for that engine rather than `PASS`.
- **External metrics.** OCR accuracy and speed on unseen commercial titles, stylized fonts, and low-contrast live gameplay (`external-only`).

### Translation quality and context continuity (`G3`)

- **Metric.** Deterministic eval corpus pass rate, character `name_exact_match`, `term_consistency`, multi-scene `ContextStore` / ledger invariants, and multi-VN translation variety scorecard.
- **Command.** `cargo test -p waytrans-core --test translation_eval --test context_ledger --test vn_translation_variety_bench -- --nocapture`
- **Baseline.** 2026-12-30 (`be4e858`): `translation_eval` 2/2 passed (`passed=12/12`, `name_exact_match=1.000`, `term_consistency=1.000`); `context_ledger` 2/2 passed; `vn_translation_variety_bench` 1/1 passed (`13/13`, defect rate `0.0%`).
- **Bar.** 100% eval pass (`>= 12` cases), `name_exact_match >= 0.99`, `term_consistency = 1.00`, and 100% pass across `context_ledger` and `vn_translation_variety_bench`.
- **Guardrail.** `broken_eval_expectation_fails_evaluation` must pass (proving mutated mistranslations fail the eval), outgoing prompts must include `Glossary:`, and total eval cases must be `>= 12`.
- **External metrics.** Live LLM/Ollama/Gemini translation fluency, tone, and external provider latency (`external-only`).

### Latency, cache, and idle efficiency (`G4`)

- **Metric.** Release-mode persistent cache hit latency, static-frame idle CPU% and extra OCR count, stale-translation cancellation latency on scene clear, and optional live Wayland idle CPU / `--stop-live` latency.
- **Command.** `cargo test --release -p waytrans-core --test verification_gates -- --nocapture && cargo test -p waytrans-core --test translation_bottleneck_repro -- --nocapture` (live Wayland bar: `scripts/verify_gates.sh --idle-cpu 10`)
- **Baseline.** 2026-12-30 (`be4e858`): release `verification_gates` 2/2 passed (`cache hit = 10 us`, `static-frame idle CPU = 0.33%` over `20` ticks / `3.02s`, `extra OCR calls = 0`); `translation_bottleneck_repro` 1/1 passed. Live `scripts/verify_gates.sh --idle-cpu 10`: `CANT_TELL` (not run during this pass).
- **Bar.** Cache hit `< 1000 us` with `0` network calls; static-frame idle CPU `< 2.0%` with `0` extra OCR calls; stale translation dropped under `250 ms` on scene clear; live `--stop-live` latency `< 1500 ms` (`CANT_TELL` when live Wayland bar is skipped).
- **Guardrail.** Output must print `Measured cache hit latency:` and `Measured static-frame idle CPU` with `ticks >= 15` and `extra OCR calls=0`, and run `verification_gates` under `--release`.

### Workspace build, CLI lifecycle, and delivery gates (`G5`)

- **Metric.** Clean workspace build across all targets, full library and core integration suites, strict OCR fixtures, CLI and `waytrans-shot` tests, PR CI running `cargo test -p waytrans-cli` and `python3 -m unittest discover -s tests -p "test_*.py"`, and Python/shell repository gate checks.
- **Command.** `./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures && cargo test -p waytrans-cli && cargo test -p waytrans-shot && python3 -m unittest discover -s tests -p "test_*.py" && bash -n install.sh`
- **Baseline.** 2026-12-30 (`be4e858`): `validate.sh --strict-fixtures` passed (`224/224` lib tests across `waytrans-core` 107, `waytrans-ocr` 23, `waytrans-shot` 12, `waytrans-wayland` 82; all 13 core integration suites; `7/7` strict OCR fixture tests); `waytrans-cli` 11/11 passed; `waytrans-shot` 12/12 passed; Python gate suite 32/32 passed (`0.72s`); `bash -n install.sh` exited `0`.
- **Bar.** Clean `--all-targets` build with 100% pass across all Rust, Python, and shell suites, `0` skipped strict fixtures, and PR CI running `cargo test -p waytrans-cli` and `python3 -m unittest discover -s tests -p "test_*.py"`.
- **Guardrail.** `validate.sh` must print `Found model:` and `Validation complete.` (never `SKIPPED`); Python unittest must report `Ran >= 32 tests` and `OK`.

## Non-goals

- Manual per-game pixel coordinate authoring, mask editors, or freely draggable subtitle modes (builtin profiles cover glossaries and window matching; layout geometry is learned automatically).
- Runtime VLM or cloud vision calls for UI box detection or background inpainting.
- Streaming token-by-token subtitle rendering or polling intervals below the 50 ms floor.
- Cross-platform X11 or Windows occlusion tracking (Linux/Wayland is the primary target for live capture and occlusion).
- Code-coverage percentage targets or gating core translator changes on `packages/website`.
- Real remote LLM or Google Translate network calls, or hosted display-server game capture, inside CI.

## Maintenance

- Run local commands live from the repository root before reporting `PASS`, and report `CANT_TELL` for skipped, broken, or zero-work checks.
- Update baselines only after verified wins and promote stable bars into CI merge gates.
- Delete vanity metrics that never change a decision.
