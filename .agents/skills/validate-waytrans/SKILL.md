---
name: validate-waytrans
description: >-
  Run build, crate boundary, unit, and OCR fixture validation for the waytrans workspace.
  Use before landing any PR or after changing crates in waytrans-core, waytrans-ocr, waytrans-wayland, waytrans-windows, or waytrans-cli.
---

# Validate waytrans

Run deterministic workspace checks before declaring any change done.

## Steps

1. Run the workspace validation script from the repository root.

```bash
./.agents/skills/validate-waytrans/scripts/validate.sh
```

2. Pass `--strict-fixtures` when Japanese `tessdata` models must be present and verified.

```bash
./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures --bench
```

3. Audit these architectural invariants before finishing a PR.
   - No blocking network translation calls run synchronously inside the live capture loop (`PR-1` onward).
   - Backends reporting `captures_own_overlay() == false` skip overlay masking and hide-to-peek logic.
   - OS-specific capture, windowing, and tray code stay inside `waytrans-wayland`, `waytrans-windows`, or `waytrans-cli`, never inside `waytrans-core`.
   - Every change compiles against both `waytrans-wayland` and `waytrans-windows` (`cargo check -p waytrans-windows`).

4. For PRs touching `live.rs`, `diff.rs`, `tracking.rs`, `layout.rs`, `preprocess.rs`, `waytrans-ocr`, `waytrans-wayland`, or `waytrans-windows`, record a live screen capture on a real compositor/game and attach it to the PR description with the `- [x]` recording checklist box checked. CI enforces this via `.github/workflows/pr-live-recording-check.yml` (`scripts/check-live-recording-gate.py`).

## Troubleshooting

- If `validate.sh` reports `SKIPPED` for `fixtures_test`, install Japanese tessdata via `waytrans --setup-models` or set `WAYTRANS_TESSDATA_FAST_DIR` to a directory containing `jpn.traineddata` (`> 100000` bytes).
- Inside sandboxed environments without network access, use pre-downloaded local `tessdata` files rather than running `--setup-models`.
