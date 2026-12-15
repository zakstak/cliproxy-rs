# Backend architecture

The backend workspace has two packages: the `cliproxy` executable and the
`cliproxy-internal` library. Internal modules share one compilation boundary so
related code can live together and implement traits without another crate or adapter.
Neither package is published to Cargo. The dashboard is part of the library and
needs no separate build.

## Follow a request

Start at [gateway/mod.rs](../crates/cliproxy-internal/src/gateway/mod.rs), which
registers the HTTP routes. A Messages request enters `gateway/claude.rs`; Chat
Completions and Responses enter `gateway/openai.rs`.

The handler builds a `gateway::dispatch::Call`. Dispatch coordinates attempts with
`runtime::Runtime`, which selects a credential, prepares it when necessary and owns
the attempt's lease. `runtime/scheduler.rs` owns selection and cooldown policy.
Translation and thinking rules read the registry supplied with the request.

`providers::Executors` dispatches the attempt to Claude, Codex, xAI or Meta. Each
provider owns its authentication, transport and provider-specific request preparation.
`translation/client.rs` applies client-specific rewrites before format conversion.
The converters and streaming translators live together under `translation/`.
The native Codex route keeps its own byte-preserving request boundary, as required
by [the Codex contract](codex/CONTRACT.md).

Every upstream exchange, management call and test peer uses `net::Client`: hyper's
HTTP/1.1 and HTTP/2 connections over rustls with the ring provider, with the crate's
own dialing (DNS overrides for tests, HTTP `CONNECT`, forwarding and SOCKS5 proxies),
connection pool, header ordering, exact HTTP/1.1 name spelling (`net/case.rs`) and
WebSocket handshakes. `providers::proxy` builds the Go-transport clients per effective
proxy, `providers::tls` the Claude clients and `providers::codex_tls` the chatgpt.com
clients on top of it. The HTTPS listener, Home's mTLS, the media relay's HTTPS proxy
dialer and PostgreSQL use rustls through `net::tls` too. No ClientHello imitates
another client's.

Providers return the execution response or stream. Dispatch and the handler render
the client response and settle the lease. Upstream capture goes through
`gateway/request_logging.rs`; provider code must not log captured bytes itself.

## Find an owner

| Concern | Module |
| --- | --- |
| HTTP routes, client auth and management | `gateway` |
| Server-rendered dashboard, its sessions and assets | `gateway::dashboard` |
| Credential lifecycle, scheduling and registration | `runtime` |
| Upstream authentication and I/O | `providers` |
| HTTP and WebSocket client, TLS configuration | `net` |
| Client/provider format conversion | `translation` |
| JSON span editing, payload rules, thinking and signatures | `protocol` |
| Config documents, credentials and execution envelopes | `config`, `credential`, `execution`, `format` |
| Static and dynamic model catalogs | `catalog` |
| Persistence contracts (history store, cooldown records) | `persistence` |
| Storage backends for the history store: SQLite and PostgreSQL | `storage` |
| Home enrollment, dispatch, leases and protocol | `home` |
| Shared text compatibility and private filesystem operations | `text`, `private_fs` |

Put a trait beside the code that consumes it, or beside its shared data contract.
Implement it directly on the owning type. For example, `runtime::quota::QuotaSource`
lets scheduling read passive quota evidence from Claude and Codex without accessing
their concrete executor fields.
`persistence::history::HistoryStore` is the store for request history and server log
events. `storage::SqliteHistory`, `storage::PostgresHistory` and
`persistence::history::memory::MemoryHistory` implement it, and every implementation runs `persistence::history::conformance::run`.
Use concrete functions for fixed operations that need no interchangeable implementation.

`protocol/json_output.rs` builds generated JSON objects for HTTP envelopes and Home
messages. String fields use the shared JSON encoder; raw fields retain their JSON
spelling and whitespace. Both consumers use the same object builder.

Prefer `pub(crate)` for interfaces used only inside the library. Public items support
the executable and integration tests; they are not a published library API. Add another crate only for a demonstrated independent build
target or external consumer.

Source builds use `cliproxy-internal/media-relay` and `cliproxy-internal/pprof` for
the optional backend features. Module-scoped `RUST_LOG` filters also follow the new
paths, for example `cliproxy_internal::providers=debug` replaces `cpa_exec=debug`.
Level-only filters such as `RUST_LOG=debug` keep the same behavior.

## Dashboard

`gateway/dashboard/` renders the dashboard on the server with
[maud](https://maud.lambda.xyz/) templates. `dashboard::router` is merged into the
management router, so it shares its listener, body limits and CORS policy (none).

| Path | Screen or action |
| --- | --- |
| `/dashboard/`, `/dashboard/sign-in`, `/dashboard/sign-out`, `/dashboard/theme`, `/dashboard/ping` | Sign-in (with a validated return path), sign-out, appearance, keeping a session alive during a long edit |
| `/dashboard/activity`, `/dashboard/activity/server` | Live requests and request detail; the server log and log files |
| `/dashboard/usage` | History totals per hour or day, and the twenty ten-minute buckets per account |
| `/dashboard/accounts`, `/dashboard/accounts/{key}` | Accounts, limits, routing fields, batch actions |
| `/dashboard/add-account`, `/dashboard/add-account/{login}` | Sign-in flows, API keys and uploads |
| `/dashboard/tools`, `/dashboard/tools/keys`, `/dashboard/tools/address` | Client keys and tool configuration; the shown address changes only through its form |
| `/dashboard/settings`, `/dashboard/settings/{section}` | General, provider keys, models, payload rules, config drafts, system |
| `/dashboard/static/{file}` | `dashboard.css`, `dashboard.js`, `legacy.js`, the font, its licence and the favicon |
| `/management.html` | Forwards the former panel's address and hash routes to `dashboard/` |

- `session.rs` and `auth.rs`: sign-in through `Management::authenticate_key`, the
  in-memory sessions (random 256-bit ids, idle and absolute expiry), per-session CSRF
  tokens and the same-origin check. Each session carries the fingerprint of the key
  that signed it in and is checked against the runtime's current key on every request,
  so every config publication path (management writes, the watcher, Home, startup)
  revokes it without the dashboard keeping key state of its own.
- `data.rs`: every read and write runs the Management API's own handler in process
  (`axum::handler::Handler::call`), so both front ends share their rules. Config writes
  are compare-and-swap: a digest of the value shown, a reread, then `If-Match`.
- `model.rs`, `diff.rs`, `fmt.rs`: account states and limits, request records and log
  lines, issues, line diffs and drafts. Pure functions with unit tests.
- `activity.rs`, `usage.rs`, `accounts.rs`, `tools.rs`, `settings.rs`, `charts.rs`: the
  screens and their inline SVG charts.
- `assets/`: plain CSS (the theme tokens; dark by default), one script that only
  enhances (live refresh without overlapping reads, theme, copy, unsaved-edit warning)
  and `legacy.js` for `/management.html`. Pages allow no inline script or style.

Every link is relative, so the dashboard works under a reverse-proxy prefix. The visual
system: colour means state (green ready, amber limited, red failed, blue live), Host
Grotesk at 14 px with tabular figures, 44 px touch targets up to tablet width, tabs at the
bottom on phones, and a detail beside its list from 1100 px or as a sheet below that.
`tests/gateway_dashboard.rs` covers sign-in, sessions, CSRF, headers, every screen and
fragment, the 412 conflict page and the sign-in flows against local fake providers.

## Run the relevant tests

Unit tests live beside their modules. Integration targets use concern prefixes such
as `gateway_`, `translation_`, `protocol_` and `storage_`. Each target remains a
separate process so tests that replace process-wide model catalogs stay isolated.
Fixtures live under `tests/<concern>/fixtures`; their original provenance is retained.

```sh
cargo test -p cliproxy-internal providers::xai
cargo test -p cliproxy-internal --test gateway_soonest_reset
cargo test -p cliproxy-internal --test translation_request_pair_contract
cargo test -p cliproxy-internal --test gateway_dashboard
```

Use private auth directories, local peers and an environment that blocks external
network access while retaining loopback. The full required checks and optional
PostgreSQL setup are in [Contributing](../CONTRIBUTING.md#building-and-testing).
The `test-support` feature exposes local peers and protocol fixtures for integration
tests. `media-relay` and `pprof` retain their existing opt-in behavior.
