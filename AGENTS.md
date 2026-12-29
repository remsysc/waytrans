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
| The installer refuses stale `test` or `main` checkouts and misdirected upstream tracking unless `--allow-stale` is passed | `install.sh --check-git-only` and `tests/test_install_script.py` |
| Workspace builds, unit tests, core integration tests, and OCR fixture validation pass before landing | `.agents/skills/validate-waytrans/scripts/validate.sh` and `.github/workflows/ci.yml` |
| Python gate tests and installer syntax check run in pull request CI | `.github/workflows/ci.yml` with `tests/test_bump_version.py`, `tests/test_install_script.py`, and `bash -n install.sh` |

## Local verification

Run the Python test suite and shell syntax check before submitting changes:

```bash
python3 -m unittest discover -s tests -p "test_*.py"
bash -n install.sh
```
