# Djinn

Alakir-native persistent agent sessions — built 100% as a regular Alakir `mkApp` (zero custom changes in Alakir).

## Architecture

- **`djinn-proto`** — shared wire types (`SessionMsg`, `TurnInput`, `SessionArchive`, `SessionSnapshot`).
- **`djinn-worker`** (`wasm32-unknown-unknown`) — Elm-Wasm bundle exporting:
  - `EdgeWorker`: Slack Events webhook (`POST /slack/events`), web/API trigger (`POST /api/messages`, `POST /api/sessions/<id>/messages`), and server-rendered HTML UI (`GET /`, `GET /sessions/<id>`).
  - `Session` DO (one per Slack thread `<channel>:<thread_ts>` or web session): pure state machine with event dedupe, queuing + coalescing while running, CAS turn input storage, job dispatch, watchdog alarm recovery, and Slack thread replies.
  - `Index` DO (`Index/main`): session registry for the UI.
- **`djinn-runner`** (ephemeral Nix `Job`) — connects to `ALAKIR_SOCK`, restores `SessionArchive` from CAS, runs the pluggable harness (`claude` or `echo`), uploads updated session files to CAS, and casts `JobDone` back to `Session/<id>`.

## Secrets (BYOSub Claude OAuth + Slack)

Fill in `.env` (gitignored), then load all secrets in one command:

```bash
claude setup-token   # generates sk-ant-oat01-... for djinn/claude_code_oauth_token
ALAKIR_TOKEN=<cluster-token> alakir secret set --from-env .env --api alakir.dziban.net:7400
```

## Deploy & Alakir CI

- **Manual deploy:**
  ```bash
  ALAKIR_TOKEN=<cluster-token> alakir deploy .#alakir.x86_64-linux.default --api alakir.dziban.net:7400 --wait
  ```
- **Alakir CI (push-to-deploy on `main`):**
  `flake.nix` defines `checks.x86_64-linux.{fmt,clippy,tests,worker-wasm,runner,deploy}` plus `alakirCi.effects` (`deploy-djinn`), which deploys the pre-built `djinn-app.json` bundle straight to `127.0.0.1:7400` and verifies `https://djinn.dziban.net/healthz`.

Point your Slack App Event Subscriptions URL at `https://djinn.dziban.net/slack/events` (subscribe to `app_mention` and/or `message.im`).

## Local Development

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test
cargo build -p djinn-worker --target wasm32-unknown-unknown --release
```

Set `DJINN_HARNESS=echo` in `flake.nix` to smoke-test the entire DO + CAS + Job + Slack + UI loop without spending tokens.
