# SimpleApi

A **local, Rust-based, OpenAI-compatible API gateway**: point any OpenAI SDK
at it, define your models as aliases in `config.toml`, and each alias routes
through an **ordered fallback list** of provider/model pairs. When an upstream
reports a **rate limit**, a **daily-quota error**, a **server error**, or a
**connection failure**, SimpleApi automatically tries the next entry — so one
exhausted free-tier quota doesn't stop your work.

```
client (OpenAI SDK)
      │  POST /v1/chat/completions   model = "llama-3.3-70b"
      ▼
┌──────────────────────────────────────────────────────────────┐
│ SimpleApi                                                   │
│  1. groq:llama-3.3-70b-versatile      → 429 rate limited     │
│  2. cerebras:llama-3.3-70b            → daily quota exceeded │
│     (skipped for cooldown_secs)                             │
│  3. openrouter:meta-llama/...          → 200 OK ─────────────┼──► client
└──────────────────────────────────────────────────────────────┘
```

## Features

- **OpenAI-compatible**: `POST /v1/chat/completions` (streaming SSE and
  non-streaming), `GET /v1/models`, `GET /health`.
- **Ordered fallback** per model alias — configurable in `config.toml`.
- **Quota-aware cooldowns**: common daily-quota error messages put that
  provider/model on a configurable cooldown; later requests skip it until it
  expires.
- **Model rewriting**: your alias is swapped for the real upstream model name
  on every attempt; the rest of the request body passes through untouched.
- **Keys stay out of source control**: providers read API keys from
  environment variables at request time; `config.toml` is gitignored.
- **Zero third-party crates**: pure Rust standard library + the system
  `curl` for upstream HTTPS. `cargo build --offline` works; the supply chain
  is just your toolchain.

## Requirements

- Rust stable (1.74+) — [rustup](https://rustup.rs) recommended
- `curl` on `PATH` (used for upstream HTTPS; preinstalled on macOS and most
  Linux distros)

## Quick start

```bash
# 1. Configure
cp config.example.toml config.toml
$EDITOR config.toml            # base URLs, aliases, fallback order

# 2. Provide API keys (environment variables, never committed)
export DEEPSEEK_API_KEY=sk-...
export GROQ_API_KEY=gsk_...
# ...one variable per provider, named by api_key_env in config.toml

# 3. Validate, build, run
cargo run --release -- --check # prints the parsed config + missing keys
cargo run --release            # serves http://127.0.0.1:8080 by default

# 4. Use it with any OpenAI client
curl http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"llama-3.3-70b","messages":[{"role":"user","content":"hi"}]}'
```

Point your SDK at the gateway by overriding the base URL, e.g.:

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:8080/v1", api_key="unused")
```

(Any `api_key` string works unless you set `server.gateway_api_key_env`.)

## Configuration reference

`config.toml` is a small TOML subset: comments, `[table]` sections, strings,
integers, booleans, and arrays of strings. (Inline tables `{…}` and
`[[array-of-tables]]` are rejected with explanatory errors.)

### `[server]`

| Key | Default | Meaning |
| --- | --- | --- |
| `bind` | `127.0.0.1:8080` | Listen address |
| `cooldown_secs` | `3600` | How long a provider/model is skipped after a quota-like error (`0` disables) |
| `upstream_timeout_secs` | `600` | Per-attempt timeout, incl. streaming |
| `max_body_mb` | `32` | Max request (and response) body size |
| `gateway_api_key_env` | *(unset)* | If set, clients must send `Authorization: Bearer <value of this env var>` |

### `[providers.<name>]`

| Key | Default | Meaning |
| --- | --- | --- |
| `base_url` | *(required)* | Provider root, e.g. `https://api.deepseek.com/v1` |
| `api_key_env` | *(required)* | Env var holding the API key (read per request) |
| `api_key_header` | `Authorization` | Header the key goes into |
| `api_key_prefix` | `Bearer ` | Prefix before the key value (use `""` for raw-key headers) |
| `[providers.<name>.headers]` | — | Extra static headers (strings), e.g. OpenRouter fields |

### `[models]`

Map of **alias → array of `"provider:model"` strings**, first entry tried
first:

```toml
[models]
"llama-3.3-70b" = ["groq:llama-3.3-70b-versatile", "cerebras:llama-3.3-70b"]
```

Clients request `"model": "llama-3.3-70b"`; SimpleApi rewrites `model` to the
upstream name on each attempt. Entry order defines the fallback order.

## Fallback & cooldown behavior

Each attempt is classified from the upstream result:

| Upstream result | Examples | Action | Cooldown? |
| --- | --- | --- | --- |
| **Rate limit** | HTTP 429 (no quota wording) | try next entry | no |
| **Daily quota** | 429/403 with *"daily quota"*, *"usage limit"*, *"RESOURCE_EXHAUSTED"*, *"exceeded your quota"*, … ; HTTP 402 | try next entry | **yes** |
| **Server error** | HTTP 5xx, unexpected 3xx | try next entry | no |
| **Connection failure** | DNS/connect/TLS/timeout/reset (curl exit ≠ 0) | try next entry | no |
| **Auth/permission** | HTTP 401/403 (non-quota) | try next entry | no |
| **Model not found** | HTTP 404 | try next entry | no |
| **Request-shaped error** | HTTP 400/413/422 | **returned to the client as-is** (no fallback) | no |
| **Success** | HTTP 2xx | forwarded to the client | — |

Details:

- **Cooldowns** are in-memory per (provider, model) and reset on restart. If
  *every* entry of an alias is cooling down, the gateway tries them anyway
  (availability beats a heuristic).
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
| `GET` | `/health` | Liveness probe |

## Build, test, run

```bash
cargo build --release        # binary at target/release/simpleapi
cargo test                   # unit tests + end-to-end tests (mock upstreams)
cargo run -- --check         # validate config without starting
./target/release/simpleapi -c /path/to/config.toml
```

CI (GitHub Actions) builds and runs the full test suite on every push.

The integration tests in `tests/gateway.rs` exercise the real code path —
real HTTP server, real `curl`, mock upstreams on loopback — covering: fallback
on 429/5xx/connection failure, daily-quota cooldown skipping, 503+Retry-After,
streaming SSE passthrough, request-model rewriting, bad-request short-circuit,
missing-key skipping, keep-alive, and gateway auth.

## Limitations & honest notes

- **Daily-quota detection depends on how each provider reports quota
  errors.** SimpleApi matches a curated list of common phrasings (see
  `src/classify.rs`, `is_quota_message`) plus a rule that a 402/403/429 whose
  body mentions "quota" counts as quota. Providers that report daily limits
  only in a web portal, or with unusual wording, will be treated as plain
  rate limits (still fall back, but no cooldown). Tune
  `is_quota_message` for your providers.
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

- API keys are read from **environment variables only**; they never appear in
  `config.toml`, logs, or the repository. `config.toml` is gitignored — do
  not force-add it.
- The gateway binds `127.0.0.1` by default. If you bind `0.0.0.0`, set
  `gateway_api_key_env` and/or restrict access at the network level.
- Header values from config/keys are sanitized (CR/LF stripped) before being
  passed to `curl`.

## License

Personal project — no license file is provided yet.
