# SimpleApi

A **local, Rust-based, OpenAI-compatible API gateway**: point any OpenAI SDK
at it, define your models as aliases in `config.toml`, and each alias routes
through an **ordered fallback list** of provider/model pairs. When an upstream
reports a **rate limit**, a **daily-quota error**, a **server error**, or a
**connection failure**, SimpleApi automatically tries the next entry — so one
exhausted free-tier quota doesn't stop your work.

```
client (OpenAI SDK)
      │  POST /v1/chat/completions   model = "gpt-oss-120b"
      ▼
┌──────────────────────────────────────────────────────────────┐
│ SimpleApi                                                   │
│  1. groq:openai/gpt-oss-120b            → 429 rate limited  │
│  2. openrouter:openai/gpt-oss-120b:free  → daily limit hit  │
│     (provider skipped for cooldown_secs)                    │
│  3. nvidia:openai/gpt-oss-120b           → 200 OK ──────────┼──► client
└──────────────────────────────────────────────────────────────┘
```

## Features

- **OpenAI-compatible**: `POST /v1/chat/completions` (streaming SSE and
  non-streaming), `GET /v1/models`, `GET /health`.
- **Ordered fallback** per model alias — configurable in `config.toml`.
- **Quota-aware cooldowns**: common daily-quota error messages put that
  provider/model — or, with `cooldown_scope = "provider"`, the entire
  provider — on a configurable cooldown; later requests skip it until it
  expires, so the alias automatically switches to the next provider.
- **Model rewriting**: your alias is swapped for the real upstream model name
  on every attempt; the rest of the request body passes through untouched.
- **Cross-provider message compatibility**: OpenAI reasoning-style
  `role: "developer"` messages are structurally normalized to `system`
  before forwarding (content is never touched).
- **Observability**: every chat response carries an `X-Request-Id` (also
  forwarded upstream and prefixed to that request's log lines);
  `GET /v1/stats` reports per-provider attempts, error breakdown, latency
  percentiles and active cooldowns — rendered live in the setup UI's
  "Gateway status" card.
- **Your providers, your keys**: enter any OpenAI-compatible base URL and
  API key yourself — via the **web setup UI** (`simpleapi ui`), the
  terminal wizard (`simpleapi setup`), or by editing the config — nothing
  is pre-listed. Keys stay out of source control: inline `api_key` lives
  in the gitignored `config.toml`, or use `api_key_env` environment
  variables.
- **Zero third-party crates**: pure Rust standard library + the system
  `curl` for upstream HTTPS. `cargo build --offline` works; the supply chain
  is just your toolchain.

## Requirements

- Rust stable (1.74+) — [rustup](https://rustup.rs) recommended
- `curl` on `PATH` (used for upstream HTTPS; preinstalled on macOS and most
  Linux distros)

## Quick start

The whole setup is four browser steps — no curl, no TOML, no terminal
after the first command:

1. **Start the form UI** (once):

   ```bash
   cargo run --release -- ui
   ```

   Open the URL it prints (default `http://127.0.0.1:8080`).

2. **Provider card** → name, base URL, API key → *Add provider*.
3. **Model alias card** → alias + one or more `provider : model id` rows →
   *Add model alias*.
4. **Try it card** → *Send test request*. You get
   `✓ 200 · 842ms · via AMD/DeepSeek-V4-Flash` plus the reply text —
   proof the whole chain works. Done.

`config.toml` is created for you (gitignored — keys stay on your machine).
The program **finds it automatically**: current folder → folder of the
program → any parent folder (up to 6 levels), so running `simpleapi` from
`target\release` or anywhere inside the project still works. Use
`-c path/to/config.toml` only when you want a specific file.

### Optional terminal commands

```bash
cargo run --release -- --check # validate + print the routing table
cargo run --release            # gateway only (same config)
cargo run --release -- setup   # prompt wizard instead of the form
export GROQ_API_KEY=gsk_...    # only if you use api_key_env-style keys
```

Point any OpenAI-compatible client at `http://127.0.0.1:8080/v1` with
`api_key` set to anything (unless you enabled `gateway_api_key_env`) —
see *Windows notes* below for ready-made `curl` one-liners.

### Web setup UI (recommended)

`simpleapi ui` (same as `cargo run -- ui`) starts the gateway and prints a
URL — open it and fill everything in with forms instead of prompts:

- **Provider card** — name, base URL, then either a pasted API key or an
  environment-variable name; lists configured providers with their key
  status (the key itself is never sent back to the browser).
- **Model alias card** — the alias plus an ordered fallback chain built
  from provider dropdowns and model-id fields, so the required
  `provider:model` shape is impossible to get wrong; existing chains are
  listed below.
- **Next steps card** — `--check`, run, and a ready-to-paste `curl`
  pre-filled with your alias.

Every save writes `config.toml` (gitignored — keys stay out of source
control) and **hot-reloads the running gateway**, so changes take effect
immediately without a restart. The UI also starts when the config file is
missing or has a syntax error — the page shows the problem — which makes it
the recovery path too. Same-origin is enforced on the save endpoints (and
`gateway_api_key_env`, if set, protects them like every other endpoint).

### Terminal wizard

`simpleapi setup` (same as `cargo run -- setup`) is the prompt-based
alternative: provider name → base URL → key (or env var), then alias →
fallback chain, repeating as often as you like. Every entry is validated
against the real config parser before the file is saved. Both tools edit
the same `config.toml`, so you can mix them freely.

### Free models

Nothing is pre-listed: `config.example.toml` is a template with one
placeholder provider plus **commented** reference blocks for the no-card
free tiers known as of **December 2026** — Groq (gpt-oss / qwen3.8),
OpenRouter `:free` models and its `openrouter/free` router, Google AI
Studio's Gemini free tier, and NVIDIA's API Catalog credits. Free lists
rotate often: verify current models and limits on each provider's console,
then add your own `[providers.*]` / `[models]` entries — anything with a
base URL + key works. Because each alias is an ordered fallback chain,
hitting one provider's daily limit simply moves the request to the next
free provider until the cooldown expires.

Point your SDK at the gateway by overriding the base URL, e.g.:

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:8080/v1", api_key="unused")
```

(Any `api_key` string works unless you set `server.gateway_api_key_env`.)

### Windows notes

- The quick-start `curl` uses bash line continuations (`\`) — **cmd.exe
  does not support them**, and copying a rendered URL can bring along
  markdown `[text](url)` wrappers. Use these copy-paste-safe one-liners:

  cmd.exe:

  ```bat
  curl http://127.0.0.1:8080/v1/chat/completions -H "Content-Type: application/json" -d "{\"model\":\"YOUR-ALIAS\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}"
  ```

  PowerShell (single quotes keep the JSON literal):

  ```powershell
  curl http://127.0.0.1:8080/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"YOUR-ALIAS","messages":[{"role":"user","content":"hi"}]}'
  ```

- **Ctrl+C** stops the gateway cleanly (exit code 0 — no more
  `STATUS_CONTROL_C_EXIT` from `cargo run`).
- If `--check` reports `no models configured`, it now prints the providers
  that *did* load first, so you can see your entries were saved — then add
  the missing alias with `simpleapi ui`.

## Configuration reference

`config.toml` is a small TOML subset: comments, `[table]` sections, strings,
integers, booleans, and arrays of strings. (Inline tables `{…}` and
`[[array-of-tables]]` are rejected with explanatory errors.)

**Finding the file:** without `-c`, the lookup order is the current
directory → the executable's directory → parent directories (up to 6
levels). Whatever is found is printed at startup, so the path is always
visible; if nothing is found, the error lists every place that was
checked.

### `[server]`

| Key | Default | Meaning |
| --- | --- | --- |
| `bind` | `127.0.0.1:8080` | Listen address |
| `cooldown_secs` | `3600` | How long a cooldown lasts after a quota-like error (`0` disables) |
| `cooldown_scope` | `model` | What a cooldown skips: `"model"` = only the pair that hit the limit; `"provider"` = **the whole provider** (all its models) — use when daily limits are account-wide |
| `upstream_timeout_secs` | `600` | Per-attempt timeout, incl. streaming |
| `max_body_mb` | `32` | Max request (and response) body size |
| `gateway_api_key_env` | *(unset)* | If set, clients must send `Authorization: Bearer <value of this env var>` |
| `quota_patterns` | `[]` | Extra case-insensitive substrings (matched on 402/403/429 bodies) that count as quota errors — adapt to a provider's unusual wording without code changes |

### `[providers.<name>]`

| Key | Default | Meaning |
| --- | --- | --- |
| `base_url` | *(required)* | Provider root, e.g. `https://api.deepseek.com/v1` |
| `api_key` | *(unset)* | API key pasted directly into `config.toml` (the file is gitignored, so keys still never enter source control) |
| `api_key_env` | *(unset)* | Env var holding the API key, read per request. **Either `api_key` or `api_key_env` is required.** When both are set, a non-empty environment variable wins |
| `api_key_header` | `Authorization` | Header the key goes into |
| `api_key_prefix` | `Bearer ` | Prefix before the key value (use `""` for raw-key headers) |
| `[providers.<name>.headers]` | — | Extra static headers (strings), e.g. OpenRouter fields |

### `[models]`

Map of **alias → array of `"provider:model"` strings**, first entry tried
first:

```toml
[models]
"gpt-oss-120b" = ["groq:openai/gpt-oss-120b", "openrouter:openai/gpt-oss-120b:free"]
```

Clients request `"model": "gpt-oss-120b"`; SimpleApi rewrites `model` to the
upstream name on each attempt. Entry order defines the fallback order.

## Fallback & cooldown behavior

Each attempt is classified from the upstream result:

| Upstream result | Examples | Action | Cooldown? |
| --- | --- | --- | --- |
| **Rate limit** | HTTP 429 (no quota wording) | try next entry | no |
| **Daily quota** | 429/403 with *"daily quota"*, *"usage limit"*, *"RESOURCE_EXHAUSTED"*, *"exceeded your quota"*, … or any of your `server.quota_patterns` ; HTTP 402 | try next entry | **yes** |
| **Server error** | HTTP 5xx, unexpected 3xx | try next entry | no |
| **Connection failure** | DNS/connect/TLS/timeout/reset (curl exit ≠ 0) | try next entry | no |
| **Auth/permission** | HTTP 401/403 (non-quota) | try next entry | no |
| **Model not found** | HTTP 404 | try next entry | no |
| **Request-shaped error** | HTTP 400/413/422 | **returned to the client as-is** (no fallback) | no |
| **Success** | HTTP 2xx | forwarded to the client | — |

Details:

- **Cooldowns** are in-memory and reset on restart. Their *scope* is
  configurable: `cooldown_scope = "model"` (default) skips only the pair that
  hit the limit; `cooldown_scope = "provider"` skips **every model of that
  provider** — the right choice for account-wide daily limits (e.g.
  OpenRouter's free-model daily cap). If *every* entry of an alias is cooling
  down, the gateway tries them anyway (availability beats a heuristic).
- If **all** attempts fail, the client gets a `502` with an OpenAI-style
  error listing every attempt — or a `503` + `Retry-After` when every failure
  was quota-like.
- **Streaming**: fallback happens until upstream headers say `200`. After
  bytes have been forwarded to the client, an upstream crash mid-stream
  truncates the connection (no fake clean end) so clients detect it.
- Quota detection is **heuristic** — see limitations below.

## Endpoints

| Method | Path | Description |
| --- | --- | --- |
| `POST` | `/v1/chat/completions` (or `/chat/completions`) | Chat completions with fallback |
| `GET` | `/v1/models` | Configured aliases (OpenAI list format) |
| `GET` | `/v1/stats` | Per-provider attempts, error breakdown, latency p50/p95, active cooldowns |
| `GET` | `/health` | Liveness probe |
| `GET` | `/` or `/setup` | Web setup UI (providers, models, gateway status) |

Every chat response (success or error) carries an **`X-Request-Id`**
header; the same ID is forwarded to the upstream and prefixed to all of
that request's log lines, so a slow or failing request can be traced end
to end.

## Build, test, run

```bash
cargo build --release        # binary at target/release/simpleapi
cargo test                   # unit tests + end-to-end tests (mock upstreams)
cargo run -- --check         # validate config without starting
./target/release/simpleapi   # run the gateway
./target/release/simpleapi ui   # web setup UI instead
./target/release/simpleapi setup # terminal wizard instead
./target/release/simpleapi -c /path/to/config.toml
```

CI (GitHub Actions) builds and runs the full test suite on every push.

The integration tests in `tests/gateway.rs` exercise the real code path —
real HTTP server, real `curl`, mock upstreams on loopback — covering: fallback
on 429/5xx/connection failure, daily-quota cooldown skipping, 503+Retry-After,
streaming SSE passthrough, request-model rewriting, bad-request short-circuit,
missing-key skipping, keep-alive, gateway auth, and the setup UI (page +
save API, hot-reload without restart, bootstrap from an empty config,
cross-origin rejection, no key material in state responses).

## Limitations & honest notes

- **Daily-quota detection depends on how each provider reports quota
  errors.** SimpleApi matches a curated list of common phrasings (see
  `src/classify.rs`, `is_quota_message`) plus a rule that a 402/403/429 whose
  body mentions "quota" counts as quota. For providers with unusual wording,
  add phrases to `server.quota_patterns` — no code changes needed. Providers
  that report daily limits only in a web portal (no error at all) cannot be
  detected: they will be treated as ordinary rate limits (still fall back,
  but no cooldown).
- **Upstream HTTPS goes through the system `curl`** (one process per
  attempt). This keeps the gateway dependency-free and auditable, at the cost
  of ~few ms process startup per attempt and a hard requirement that `curl`
  exists. Local `http://` providers work too.
- **Chat completions only** — no embeddings/images/audio endpoints.
- **Thread-per-connection, single process**: ideal for personal/local use
  (tens of concurrent requests), not a high-scale production proxy. No TLS
  on the listener itself — bind to `127.0.0.1` (default) or front it with a
  reverse proxy.
- Cooldowns and route state are **in-memory** (lost on restart).
- Keep-alive connections are reaped after 10 minutes idle or 1000 requests.

## Security

- API keys never enter source control, whichever style you choose:
  * `api_key_env = "..."` reads the key from **environment variables only**;
  * `api_key = "..."` pastes it into `config.toml` itself — that file is
    gitignored, so it is never committed (plaintext on disk; prefer
    `api_key_env` on shared machines).
  Keys never appear in logs.
- The gateway binds `127.0.0.1` by default. If you bind `0.0.0.0`, set
  `gateway_api_key_env` and/or restrict access at the network level.
- Header values from config/keys are sanitized (CR/LF stripped) before being
  passed to `curl`.

## Acknowledgements

Design patterns for the observability layer (request-correlation IDs,
per-provider latency/error telemetry, cooldown visibility) and the
`developer` → `system` role normalization were inspired by studying
[OmniRoute](https://github.com/ChrisCompton/omniroute) — a much larger
TypeScript gateway with a dashboard, model combos, OAuth providers, MCP,
and more. SimpleApi deliberately stays zero-dependency, std-only, and
focused on being a small local free-model gateway.

## License

Personal project — no license file is provided yet.
