# Waytrans documentation map

This index maps every document in the `waytrans` repository, lists the five Rust workspace crates, and records stale documentation found against the current Rust codebase.

## Repository document inventory

The table below covers every documentation, specification, and website page in the repository.

| Document | Mode | Purpose | Observed status |
| --- | --- | --- | --- |
| [README.md](../README.md) | Overview and quickstart | Rust v2 overview, dependencies, install steps, keybindings, and CLI flags | Current, except it calls frame diffing perceptual hashing |
| [CONTRIBUTING.md](../CONTRIBUTING.md) | How-to | Contributor setup, formatting checks, and PR branch workflow | Stale (references Python v1 and `./bin/waytrans`) |
| [docs/README.md](README.md) | Reference | Documentation map, crate inventory, and stale-doc audit | Current |
| [docs/ARCHITECTURE.md](ARCHITECTURE.md) | Explanation | System architecture, trait boundaries, threads, and Mermaid diagrams | Current |
| [docs/FEATURES.md](FEATURES.md) | Reference | Execution modes, feature behavior, CLI flags, env vars, and local files | Current |
| [docs/PRD.md](PRD.md) | Specification | Game HUD Mode requirements, observable behavior, and verification gates | Current |
| [docs/UPGRADE_PLAN.md](UPGRADE_PLAN.md) | Plan | Phased Linux Wayland and Windows architecture upgrade PR checklist | Current |
| [docs/versioning.md](versioning.md) | Reference | SemVer policy, build stamp, and release bump workflow | Current |
| [CHANGELOG.md](../CHANGELOG.md) | Reference | Audited release history across Python v0 and Rust v2 milestones | Current |
| [.agents/skills/validate-waytrans/SKILL.md](../.agents/skills/validate-waytrans/SKILL.md) | Skill | Workspace validation gates and rerunnable check script | Current |
| [.agents/skills/verify-waytrans/SKILL.md](../.agents/skills/verify-waytrans/SKILL.md) | Skill | User-facing CLI, live HUD, mock LLM, and OCR fixture verification harness | Current |
| [packages/website/README.md](../packages/website/README.md) | Reference | Astro website structure, components, and build commands | Partially stale (lists Node.js 18+ vs `>=22.12.0` in `package.json`) |
| [packages/website/AGENTS.md](../packages/website/AGENTS.md) | Instruction | Astro dev server instruction and Astro docs link | Boilerplate |
| [packages/website/CLAUDE.md](../packages/website/CLAUDE.md) | Instruction | Duplicate of `packages/website/AGENTS.md` | Boilerplate |
| [packages/website/src/pages/index.astro](../packages/website/src/pages/index.astro) | Landing page | Interactive demo, install steps, pipeline, features, and CLI table | Stale (documents Python v1 stack and old CLI flags) |
| [packages/website/src/pages/docs.astro](../packages/website/src/pages/docs.astro) | Website docs | Searchable web manual, Python API reference, and troubleshooting | Stale (documents Python v1 stack, old flags, and has a JS bug) |
| [tests/fixtures/expected.json](../tests/fixtures/expected.json) | Test contract | Expected OCR substrings, block limits, and mask boxes for PNG fixtures | Current |

## Workspace crate map

The Rust workspace in [Cargo.toml](../Cargo.toml) sets `edition = "2021"` and `version = "1.0.0-alpha.1"` across five crates (`6321` lines total across all `.rs` files in `crates/`).

```bash
wc -l crates/*/*/*.rs crates/*/*.rs 2>/dev/null
```

| Crate | Path | Lines | Responsibility |
| --- | --- | --- | --- |
| `waytrans-core` | [crates/waytrans-core](../crates/waytrans-core) | 3260 | Core types, frame diffing, preprocessing, layout/collision, multi-frame tracking, translation, caching, and glossary |
| `waytrans-ocr` | [crates/waytrans-ocr](../crates/waytrans-ocr) | 835 | Dynamic `libtesseract` FFI via `libloading`, foreground cropping, TSV parsing, CJK gutter splitting, model downloads, and fixture tests |
| `waytrans-wayland` | [crates/waytrans-wayland](../crates/waytrans-wayland) | 895 | `grim`/`slurp`/`hyprctl` capture, `zwlr_layer_shell_v1` click-through overlay via `tiny-skia` and `cosmic-text`, `wl-copy`, and `notify-send` |
| `waytrans-windows` | [crates/waytrans-windows](../crates/waytrans-windows) | 72 | Windows capture and overlay trait stubs (not yet implemented) |
| `waytrans-cli` | [crates/waytrans-cli](../crates/waytrans-cli) | 1259 | CLI parser, `build.rs` git version stamp, single-instance lock, live HUD loop, one-shot flow, and `ksni` system tray |

## Stale documentation observed

The checks below record verified mismatches between existing docs and the Rust implementation.

### Contributor guide drift

[CONTRIBUTING.md](../CONTRIBUTING.md) still describes a deleted Python layout.

- Line 15 runs `./bin/waytrans --help`. The Rust binary builds via `cargo build --release` or `./install.sh` into `~/.local/bin/waytrans`.
- Lines 19 through 23 specify PEP 8 and `python3 -m py_compile waytrans/*.py`. No Python source directory exists in the workspace.

### Website Python v1 drift

[packages/website/src/pages/index.astro](../packages/website/src/pages/index.astro) and [packages/website/src/pages/docs.astro](../packages/website/src/pages/docs.astro) still document the Python v1 prototype.

- Installation and contributing sections (`index.astro` line 86, `docs.astro` lines 138 through 143 and 611 through 612) instruct `pip install --user .` and `pip install -e .`.
- Architecture and dependency sections (`index.astro` lines 111 through 125, `docs.astro` lines 157 through 180 and 562 through 582) list `ImageMagick`, `translate-shell` (`trans`), `gtk-layer-shell`, `python-gobject` (`python3-gi`), and `waytrans/overlay.py` instead of the five Rust crates and `libtesseract`, `smithay-client-toolkit`, `tiny-skia`, `cosmic-text`, and `ksni`.
- The API reference (`docs.astro` lines 715 through 790) lists nonexistent Python modules (`waytrans.cli`, `waytrans.capture`, `waytrans.ocr`, `waytrans.translator`, `waytrans.overlay`, `waytrans.live`).
- The CLI sections (`docs.astro` lines 345, 437, and 873) state `--interval` defaults to `0.5` seconds, whereas [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L114) sets `default_value_t = 0.15`.
- Both website pages omit v2 flags (`--fullscreen`, `--region`, `--zone`, `--style`, `--engine`, `--api-url`, `--model`, `--no-tray`, `-V`) and v2 features (LLM engines, custom glossary, persistent cache, speaker/choice clustering, and the system tray).
- Both website pages claim `--timeout 0` stays until clicked (`index.astro` line 204, `docs.astro` line 317). In [crates/waytrans-cli/src/main.rs](../crates/waytrans-cli/src/main.rs#L967), passing `0` falls back to `10` seconds.
- In [packages/website/src/pages/docs.astro](../packages/website/src/pages/docs.astro#L1022), `navLinks.forEach(...)` runs before `const navLinks` is declared on line 1040, which causes a temporal dead zone `ReferenceError` in client JavaScript.

### Minor node and readme mismatches

- [packages/website/README.md](../packages/website/README.md#L109) lists `Node.js 18+`, while `packages/website/package.json` sets `"node": ">=22.12.0"`.
- [README.md](../README.md#L22) states that live mode detects screen changes with perceptual hashing. In [crates/waytrans-core/src/diff.rs](../crates/waytrans-core/src/diff.rs), change detection computes downsampled BT.601 luma thumbnails and L1 pixel deltas rather than perceptual bit-hashes.
