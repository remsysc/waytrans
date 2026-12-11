# Async LLM and glossary

Async LLM and glossary lets a user point `waytrans` at an OpenAI-compatible chat completions endpoint (or auto-detect local Ollama via `--engine auto`) with a custom `glossary.json` and game profile JSON, keep the HUD responsive during slow model responses, and persist translations to `translations.json`.

## Sub-features

- `llm-glossary-injection` loads `$XDG_CONFIG_HOME/waytrans/glossary.json` and merges optional profile entries from `$XDG_CONFIG_HOME/waytrans/profiles/<name>.json` (`--profile` / `WAYTRANS_PROFILE` or window-matched profile) into prompts sent to `/v1/chat/completions`.
- `llm-nonblocking-loop` handles a delayed HTTP response without blocking live capture ticks or `--stop-live` shutdown.
- `llm-cache-persist` saves successful translations under `openai:` keys in `$XDG_CACHE_HOME/waytrans/translations.json`.

## How to get to it (user POV)

- Save character and term mappings in `~/.config/waytrans/glossary.json` or game-specific profiles (including structured character pronouns) in `~/.config/waytrans/profiles/<name>.json`.
- Run `waytrans --live --engine openai --api-url <url> --model <name> --profile <name>` (or `--engine auto` to auto-detect local Ollama on `127.0.0.1:11434`).
- Inspect `~/.cache/waytrans/translations.json` after dialogue renders.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh doctor` reports `binary: OK`, `tool.grim: OK`, `tool.python3: OK`, `wayland: OK`, `tessdata: OK`, and `user_live_session: IDLE`.
- An isolated mock server is started on a free localhost port with `control-waytrans.sh mock-llm`.

- **Seed isolated glossary and profile.** Write `{"characters":{"花村陽介":"Yosuke Hanamura"},"terms":{"マヨナカテレビ":"the Midnight Channel"}}` to `$WAYTRANS_VERIFY_RUN_DIR/config/waytrans/glossary.json` and `{"characters":{"鳴上悠":{"name":"Yu Narukami","pronouns":"he/him"}}}` to `$WAYTRANS_VERIFY_RUN_DIR/config/waytrans/profiles/test.json` before starting `waytrans`.
- **Start delayed mock endpoint.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh mock-llm --port 18089 --delay-ms 1500 --translation "Mocked subtitle" --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/requests.jsonl"`. It prints `mock-llm ready`.
- **Start live session against mock endpoint.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh start-live --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/live.log" -- --engine openai --api-url http://127.0.0.1:18089/v1/chat/completions --model test-local --profile test`. `start-live` reports ready.
- **Stop during or after request.** Display Japanese text on screen so `requests.jsonl` records a `POST /v1/chat/completions` payload, or run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh stop-live --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/stop"` within `500` ms while a `1500` ms delayed request is active. The live process exits within `1500` ms (`stop-live` confirms exit) instead of hanging on the HTTP read timeout.
- **Proof.** Copy `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/translations.json` (if present) into `$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/` before calling `cleanup`.

## Gotchas

- `TranslatorService` uses a `2048`-entry cache and falls back silently to Google Translate if `--api-url` refuses connections or returns invalid JSON. Check `requests.jsonl` to confirm the OpenAI endpoint handled the request.
- If no Japanese text is visible on the active monitor during the run, `requests.jsonl` stays empty because the OCR filter skips frames without valid dialogue blocks.
