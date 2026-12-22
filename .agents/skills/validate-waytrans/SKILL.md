---
name: validate-waytrans
description: >-
  Run build, crate boundary, unit, and OCR fixture validation for the waytrans workspace.
  Use before landing any PR or after changing crates in waytrans-core, waytrans-ocr, waytrans-wayland, waytrans-windows, waytrans-cli, or waytrans-shot.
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

4. For UI, capture, or OCR PRs, run live visual verification against a real game or animated window and verify OCR fixtures against [tests/fixtures/expected.json](../../../tests/fixtures/expected.json).

5. Run the fixture suites once from a fresh worktree at the target commit before landing fixture-touching work.

```bash
git worktree add /tmp/opencode/wt-validate <commit>
export CARGO_TARGET_DIR=/tmp/opencode/cargo-target-shared
./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures
```

   Ignored local files in the main checkout (for example `*.png` fixtures) can mask untracked or missing fixture failures that a clean checkout exposes. Share `CARGO_TARGET_DIR` across worktrees to keep the cost down.

## Troubleshooting

- If `validate.sh` reports `SKIPPED` for `fixtures_test`, install Japanese tessdata via `waytrans --setup-models` or set `WAYTRANS_TESSDATA_FAST_DIR` to a directory containing `jpn.traineddata` (`> 100000` bytes).
- Inside sandboxed environments without network access, use pre-downloaded local `tessdata` files rather than running `--setup-models`.
