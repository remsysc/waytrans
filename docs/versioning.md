# Versioning and releases

`waytrans` tracks one Semantic Versioning number across the Rust workspace and stamps build metadata into the CLI binary at compile time.

## Workspace version (`Cargo.toml`)

`[workspace.package].version` in the root `Cargo.toml` is the single source of truth for the release version. Every crate in `crates/` inherits it via `version.workspace = true`.

Version strings follow Semantic Versioning (`MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-<label>.N` for prereleases):

- `MAJOR` increments for breaking CLI flag removals, config or profile format breaks, or platform support drops.
- `MINOR` increments for backward-compatible features such as new capture backends, OCR engines, HUD styles, or CLI options.
- `PATCH` increments for bug fixes, OCR accuracy tuning, and documentation updates.
- Prerelease (`-alpha.N`, `-beta.N`, `-rc.N`) increments while major architectural milestones in `docs/UPGRADE_PLAN.md` are still landing.

## Build stamp (`WAYTRANS_BUILD_ID`)

`crates/waytrans-cli/build.rs` reads the short Git commit SHA, dirty tree state, and build timestamp at compile time and injects `WAYTRANS_BUILD_ID`. Running `waytrans -v` prints `<workspace-version> (<short-sha>[-dirty] <YYYY-MM-DD HH:MM>)`.

## Cutting a new release

1. Record user-facing changes under `## [Unreleased]` in `CHANGELOG.md`.
2. Preview the bump without writing files:

```bash
python3 scripts/bump-version.py prerelease --dry-run
```

3. Apply the bump (`prerelease`, `release`, `patch`, `minor`, `major`, or an explicit SemVer string). Pass `--tag` to create an annotated `v<version>` Git tag after updating `Cargo.toml`, `CHANGELOG.md`, and `docs/PRD.md`:

```bash
python3 scripts/bump-version.py prerelease --tag
```

4. Run the verification suite before pushing:

```bash
./.agents/skills/validate-waytrans/scripts/validate.sh --strict-fixtures
cargo test -p waytrans-cli
python3 -m unittest tests/test_bump_version.py
```

## Automated GitHub releases

`.github/workflows/release.yml` publishes releases from either a pushed `v*` tag or a manual `workflow_dispatch`. Manual runs can select a bump kind or provide an explicit version; `dry_run` previews the planned bump without changing Git. Successful releases verify the tag and tests, then build Linux `tar.gz` and Windows `zip` artifacts with SHA-256 checksum files.

The version helper also provides release validation and changelog note extraction:

```bash
python3 scripts/bump-version.py --check-tag v1.0.0-alpha.2
python3 scripts/bump-version.py --extract-notes 1.0.0-alpha.2
```
