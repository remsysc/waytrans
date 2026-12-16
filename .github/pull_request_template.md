## Summary

- What changed and why:

## Automated Verification

- [ ] `cargo test --workspace`
- [ ] `python3 -m unittest discover -s tests -p "test_*.py"`

## Live Recording Verification

Required for PRs touching `live.rs`, `diff.rs`, `tracking.rs`, `layout.rs`, `preprocess.rs`, `waytrans-ocr`, `waytrans-wayland`, or `waytrans-windows`.

- [ ] Attached live screen recording (`.mp4` / `.webm` / `.mov` / GitHub asset) exercising the changed path on a real compositor/game
- [ ] Verified zero stale/inverted choice ghosting on rapid selection toggles
- [ ] Verified no clipped leading/trailing glyphs or backdrop bleed outside pills/boxes

Recording link / attachment (or `Live recording N/A: <reason>` for non-visual changes):
