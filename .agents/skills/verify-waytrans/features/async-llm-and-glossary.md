# Async LLM and glossary

Async LLM and glossary lets a user point `waytrans` at an OpenAI-compatible chat completions endpoint or select a local engine, merge glossary and game profile JSON into batched scene prompts, keep the HUD responsive during slow model responses, and persist translations to `translations.json`. `--engine auto` selects `Engine::OpenAi` when `--api-url` is provided; otherwise it probes local Ollama on `127.0.0.1:11434`. Local Ollama requests set `keep_alive: -1` during live play and unload the model on clean exit. Window-matched profiles resolve once at startup using the captured target window identity (`ext-copy`) and open Hyprland windows (via Hyprland IPC socket before `hyprctl`), merging built-in profiles (`persona3`, `persona4`, `steins_gate`, `danganronpa`, `ace_attorney`) with user overrides. `build_llm_prompts` injects only corpus-filtered glossary/profile entries whose source key matches visible OCR blocks or recent dialogue history.

## Sub-features

- `llm-glossary-injection` loads `$XDG_CONFIG_HOME/waytrans/glossary.json` and merges optional built-in and user profile entries from `$XDG_CONFIG_HOME/waytrans/profiles/<name>.json` (`--profile` / `WAYTRANS_PROFILE` or window-matched profile) into batched prompts sent to `/v1/chat/completions`.
- `llm-scene-batching` coalesces simultaneous blocks from a single scene turn into one `/v1/chat/completions` request rather than N duplicate calls.
- `llm-nonblocking-loop` handles a delayed HTTP response without blocking live capture ticks or `--stop-live` shutdown.
- `llm-cache-persist` saves successful translations immediately after complete batches (and on shutdown) in `$XDG_CACHE_HOME/waytrans/translations.json` under `openai:` keys (or `p:<profile>:openai:` when `--profile` is active).

## How to get to it (user POV)

- Save character and term mappings in `~/.config/waytrans/glossary.json` or game-specific profiles (including structured character pronouns) in `~/.config/waytrans/profiles/<name>.json`.
- Run `waytrans --live --engine openai --api-url <url> --model <name> --profile <name>` (or `--engine auto` to auto-detect local Ollama on `127.0.0.1:11434`).
- Inspect `~/.cache/waytrans/translations.json` after dialogue renders.

## Driving it with control-waytrans

Preconditions:

- `control-waytrans.sh doctor` reports `binary: OK`, `tool.python3: OK`, `wayland: OK`, `ext-copy: OK`, `tessdata: OK`, and `user_live_session: IDLE`.
- An isolated mock server is started on a free localhost port with `control-waytrans.sh mock-llm`.

- **Seed isolated glossary and profile.** Run `mkdir -p "$WAYTRANS_VERIFY_RUN_DIR/config/waytrans/profiles"`, then write `{"characters":{"花村陽介":"Yosuke Hanamura"},"terms":{"マヨナカテレビ":"the Midnight Channel"}}` to `$WAYTRANS_VERIFY_RUN_DIR/config/waytrans/glossary.json` and `{"characters":{"鳴上悠":{"name":"Yu Narukami","pronouns":"he/him"}}}` to `$WAYTRANS_VERIFY_RUN_DIR/config/waytrans/profiles/test.json` before starting `waytrans`.
- **Start delayed mock endpoint.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh mock-llm --port 18089 --delay-ms 1500 --translation "Mocked subtitle" --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/requests.jsonl"`. It prints `mock-llm ready`.
- **Start live session against mock endpoint.** Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh start-live --log "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/live.log" -- --engine openai --api-url http://127.0.0.1:18089/v1/chat/completions --model test-local --profile test` (pass `--window <selector>` to pin a window containing Japanese text). `start-live` reports ready.
- **Stop during or after request.** Display a full Japanese sentence containing a seeded key (for example `花村陽介がマヨナカテレビを見ている。` rather than the bare glossary term alone) so glossary injection triggers and `requests.jsonl` records a `POST /v1/chat/completions` payload. Wait for a line in `requests.jsonl` before stopping during the active delayed request, or wait past the `1500` ms delay to inspect `translations.json` before stopping. Run `./.agents/skills/verify-waytrans/scripts/control-waytrans.sh stop-live --out "$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/stop"` within `500` ms of seeing the request line to exercise shutdown during the `1500` ms delay. The live process exits within `1500` ms (`stop-live` confirms exit) instead of hanging on the `8` s HTTP read timeout.
- **Proof.** Verify `requests.jsonl` contains the injected glossary/profile mapping (and a single batched request for multi-block scenes), `live.log` has no `falling back to Google Translate` line, and `translations.json` stores `"Mocked subtitle"` under `p:test:openai:` keys (or `openai:` when no profile is set). Copy `$WAYTRANS_VERIFY_RUN_DIR/cache/waytrans/translations.json` (if present) into `$WAYTRANS_VERIFY_EVIDENCE_DIR/async-llm/` before calling `cleanup`.

## Gotchas

- A bare OCR block matching a glossary entry exactly short-circuits through `pure_glossary_translation` without calling `/v1/chat/completions`; include surrounding sentence text to exercise the HTTP endpoint.
- `TranslatorService` uses a `2048`-entry cache. Under `start-live` (`-V`), fallback logs `LLM translation unavailable/failed; falling back to Google Translate` in `live.log`. Google fallback keys use no `google:` prefix (`{sl}:{tl}:...` or `p:<profile>:{sl}:{tl}:...`), keeping fallback entries isolated from `openai:` / `p:<profile>:openai:` keys. Short lines (`<= 12` chars) under a non-empty prefix store only scoped `:ctx:` / `:turn:` / `:speaker:` keys rather than bare unscoped keys.
- `control-waytrans.sh mock-llm` parses `Lines to translate (N):` to return an N-element `translations` array matching `parse_llm_json_array` strict length check.
- `--stop-live` sends `SIGTERM`. Because `ctrlc` has the `termination` feature enabled, `SIGTERM` triggers the graceful shutdown path (`LiveSession::shutdown()`, `translator.save_persistent_cache()`, and `Live translation stopped cleanly` in `live.log`) once `ctrlc::set_handler` is registered after overlay creation, profile resolution, and cache load; stopping immediately after `Live capture backend:` can still terminate before the handler registers.
- If no Japanese text is visible in the captured window, `requests.jsonl` stays empty; clean shutdown still persists an empty `{}` `translations.json` cache file.
