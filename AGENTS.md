# Repository agent guide

## Working rules

- Keep changes focused on the requested behavior and leave unrelated code untouched.
- Keep repository content public-safe: no personal home paths, internal plan references, emojis, em dashes, or curly quotes.
- Do not add inline comments in Python or shell code unless the file already requires a shebang or module docstring.
- Do not commit or push unless the task explicitly asks for it.
- Run the relevant checks before reporting completion.

## Invariants and enforcement

| Invariant | Enforced by |
| --- | --- |
| PRs touching live capture, OCR, or overlay files include a live screen recording URL and checked recording box, or an explicit waiver | `scripts/check-live-recording-gate.py` and `.github/workflows/pr-live-recording-check.yml` |
| Fix PRs touching live capture, OCR, or overlay files cannot repeat `Live recording N/A` waivers over recent fix commits | `scripts/check-live-recording-gate.py`, `.github/workflows/pr-live-recording-check.yml`, and `tests/test_live_recording_gate.py` |
| Fix PRs touching live capture, OCR, or overlay files after two or more recent fix commits include a `Premise audit:` entry | `scripts/check-live-recording-gate.py` and `tests/test_live_recording_gate.py` |
| The installer refuses stale `test` or `main` checkouts and misdirected upstream tracking unless `--allow-stale` is passed | `install.sh --check-git-only` and `tests/test_install_script.py` |
| Workspace builds, unit tests, core integration tests, and OCR fixture validation pass before landing | `.agents/skills/validate-waytrans/scripts/validate.sh` and `.github/workflows/ci.yml` |
| Python gate tests and installer syntax check run in pull request CI | `.github/workflows/ci.yml` with `tests/test_live_recording_gate.py`, `tests/test_install_script.py`, and `bash -n install.sh` |

## Local verification

Run the Python test suite and shell syntax check before submitting changes:

```bash
python3 -m unittest discover -s tests -p "test_*.py"
bash -n install.sh
```
