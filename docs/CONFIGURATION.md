# Configuration

cliproxy-rs reads one YAML file, `config.yaml`. Pass its path with `--config`; without it, the server reads `config.yaml` in the current directory. It accepts CLIProxyAPI's v8 layout (shown here) and the older flat layout for supported features. Removed providers, native plugins, and some Codex settings are refused; see [Moving from Go](MIGRATING-FROM-GO.md) and the [Codex settings contract](codex/CONTRACT.md#settings).

The server watches the file and applies most changes within a second, without a restart. `server.host`, `server.port`, `server.tls` and `server.trusted-proxies` are read at start, so restart after changing them. When the dashboard or the Management API changes a setting, only that key is rewritten; the rest of the file, comments included, stays as it was. The first such save of a file in an older layout moves its settings to the current layout, with their comments, and writes Windows (CRLF) line endings as LF. Saves through the older `/v0/management` setting endpoints are the exception: as in CLIProxyAPI, they keep a file that has no current-layout sections in its older layout. When the file uses YAML that cannot be moved line by line, such as anchors, that save writes the file again from its values: the comments at the top are kept, and other comments may be lost.

Unknown settings, such as a misspelled name or a CLIProxyAPI setting cliproxy-rs does not have, do nothing. The server still starts, and one log warning at start and after each reload names all of them, never their values. Names are given in the current layout. `*` stands for a name that may be your own data: a map key such as a header or an OAuth channel, or an unknown key that could be a client key, such as any directly under `api-keys`. A change saved by the dashboard or the v8 Management API turns unknown settings into comments at the end of the file, with their values. An unknown setting inside a list entry is not moved: those saves are refused until you remove it.

To check a file without starting the server, run `cliproxy -check-config -config config.yaml`. It prints the unknown settings, then the first error if there is one, and exits with 1 on an error and 0 otherwise. It checks what a start would refuse, including the TLS certificate and key files, but not whether the port is free or the history database opens. It writes no files (a plain `management.secret-key` is not hashed), opens no ports and ignores `.env` and `-log-file`.

## A complete small example

```yaml
config-version: 8
server:
  host: "127.0.0.1"
  port: 8317
access:
  api-keys:
    - "your-client-key"
management:
  secret-key: "your-management-key"
oauth:
  auth-dir: "~/.cliproxy-rs/auth"
routing:
  strategy: round-robin
  session-affinity: true
  retry:
    request-retry: 2
observability:
  logs:
    logging-to-file: true
```

## server

| Setting | What it does |
|---|---|
| `host` | The address to listen on. `"127.0.0.1"` accepts only this computer; `""` listens on every interface. |
| `port` | The port, `8317` by default. |
| `tls.enable`, `tls.cert`, `tls.key` | Serve HTTPS on the same port with this certificate and key file. |
| `max-request-body-bytes` | The largest request body accepted, in bytes; `0` (the default) or a negative value sets no limit. A larger body gets `413` before it is processed: on the client routes and the Management API. As in Go, a streamed body whose JSON value or multipart form ends before the limit is handled from the bytes before it. Changes apply to the next request. The client routes also stop at 64 MiB whatever this says. The older top-level `max-request-body-bytes` also works; the one under `server` wins. |
| `shutdown-timeout` | How long a shutdown lets running requests finish, in whole seconds. `0` (the default) or a negative value closes at once, as before. With a positive value the server stops accepting connections on SIGINT or SIGTERM, lets running requests and Responses WebSocket turns finish and reach their clients, and closes whatever still runs when the time is up, within a few more seconds. A second signal closes everything at once. The value is read at shutdown, so a reloaded config applies. Ignored in Home mode. The older top-level `shutdown-timeout` also works; the one under `server` wins. See [Differences from Go](DIFFERENCES-FROM-GO.md#shutdown-drain). |
| `github-token` | A GitHub token. CLIProxyAPI sends it to the GitHub API ahead of the `GITHUB_TOKEN` environment variable: on its release checks, its panel downloads and plugin store requests that no `plugins.store-auth` rule covers. cliproxy-rs keeps the setting but sends it nowhere: its release check sends no token, its dashboard is built in, and it has no plugin store. Management API config reads show it, as in CLIProxyAPI. The older top-level `github-token` also works; the one under `server` wins. |
| `trusted-proxies` | Addresses of reverse proxies or tunnels whose `X-Forwarded-For` header is trusted. Set it when a tunnel on the same machine forwards requests, for example `[127.0.0.1, "::1"]`. See [running it safely](INSTALL.md#running-it-safely). |

## access

| Setting | What it does |
|---|---|
| `api-keys` | The client keys your tools send, as `Authorization: Bearer <key>`, `x-api-key`, `x-goog-api-key` or `?key=`. Keep at least one. With an empty list, only programs on this computer can use the proxy, and browser requests from websites are refused; see `allow-open-access`. To serve other machines, set a key. |
| `allow-open-access` | A cliproxy-rs addition, `false` by default. It applies only while `api-keys` is empty. With `false`, a request must come from a loopback address (127.0.0.0/8 or `::1`) and carry none of the headers a tunnel or reverse proxy adds (`Forwarded`, `X-Forwarded-For`, `X-Real-IP`, `CF-Connecting-IP`). A relay on this computer that adds none of them, such as an SSH port forward, looks local, so anyone who can use it can use the proxy. It must be addressed to `localhost`, a `.localhost` name or a loopback address (its `Host`), so a web page on a domain that resolves to 127.0.0.1 is refused. A browser request from another website is refused too: one whose `Origin` is not http(s) on `localhost` or a loopback address, or whose `Sec-Fetch-Site` is `cross-site` or `same-site`. A local web app on another port, and a desktop app that sends an `app://` or `null` origin, count as other websites; give them a client key instead. Refused requests get `403`, and only loopback origins get CORS headers. With `true`, anyone who can reach the port can use the proxy and any website can read its answers, as with CLIProxyAPI. Changes apply without a restart. Home mode is always open, since Home checks every request's key. See [Differences from Go](DIFFERENCES-FROM-GO.md#keyless-proxy-and-browser-requests). |

## management

| Setting | What it does |
|---|---|
| `secret-key` | The dashboard and Management API password. A plaintext value is replaced by its bcrypt hash on first start. The `MANAGEMENT_PASSWORD` environment variable works too. When neither is set, the management API is off. |
| `allow-remote` | `false` (the default) accepts management requests from this computer only. Whatever its value, a browser request from another website is refused with `403` before the key is checked, and management answers carry no CORS headers. The dashboard served from the proxy's own address, scripts and the TUI keep working. Five wrong keys from one address block it for 30 minutes; a request with no key does not count. |
| `disable-control-panel` | `true` stops serving the dashboard at `/management.html`; the Management API keeps working. |

## oauth

| Setting | What it does |
|---|---|
| `auth-dir` | The folder for account sign-in files, `~/.cli-proxy-api` by default. `~` is expanded. The server watches it, so a file added, edited or removed there takes effect without a restart. |
| `providers.codex.signin-with-chatgpt-identifier` | The agent name sent when binding Sign in with ChatGPT tokens to a Codex credential (`POST /v8/management/oauth/siwc/bind`), `CLIProxyAPI` when empty. It is shown on the consent screen only. SIWC requests use the [Codex identity policy](codex/IDENTITY.md). Legacy spelling: `codex.signin-with-chatgpt-identifier`. |
| `providers.codex.header-defaults.user-agent` | Refused when set (legacy spelling `codex-header-defaults.user-agent`). Codex requests send the caller's own `User-Agent` or `cliproxy-rs/<version>`, and no setting chooses another identity ([docs/codex/IDENTITY.md](codex/IDENTITY.md)). A file that sets it does not load, a reload that adds it keeps the running config, and a Management API write that sets it is refused. CLIProxyAPI accepts it. `providers.codex.header-defaults.beta-features` still applies. |
| `providers.codex.chatgpt-keep-alive` | A cliproxy-rs addition, `true` by default (also when absent or null). Ordinary Codex HTTP requests reuse idle connections: up to 2 to `chatgpt.com` per proxy, kept for 90 seconds, so later requests skip the TCP and TLS handshake. `false` opts out: every Codex request opens its own connection, as CLIProxyAPI does, and pooled connections close at the next Codex HTTP request. Requests under a client authority always open their own connection. A change applies from the next request, without a restart. Go starts with the key in the file and ignores it. A config edit through Go's v8 Management API moves the key into a comment, so an explicit `false` no longer applies when you return to cliproxy-rs. Edits through Go's v0 endpoints keep it. Setting the key through Go's v8 API is refused, as for any key Go does not know. |

## upstream

Provider settings shared by account sign-ins and provider API keys. Settings left under `oauth.providers`, such as `oauth.providers.codex.header-defaults`, apply to sign-ins only.

| Setting | What it does |
|---|---|
| `codex.stream-bootstrap-buffering`, `codex.stream-bootstrap-timeout`, `codex.model-level-cooling` | Codex stream start-up (leading events are held, never changed) and cooldown scope. |
| `codex.response-steering` | Keeps a Codex WebSocket connection's upstream socket open after the first response, so later client frames (`response.create`, `response.steer`) go upstream unchanged on the same socket. A `response.append` frame is refused on Codex credentials. |
| `codex.disable-codex-cloaking` | No longer changes the request identity, which cliproxy-rs never fabricates ([docs/codex/IDENTITY.md](codex/IDENTITY.md)); `true` still makes a native WebSocket handshake carry the client's own session headers. |
| `codex.orphan-delegation-compatibility`, and `client.codex.optimize-multi-agent-v2` | Rewrite a Codex client's request for a provider that is not Codex. They never change a request served by a Codex credential ([docs/codex/CONTRACT.md](codex/CONTRACT.md#settings)). |
| `claude.model-level-cooling`, `claude.disable-cloaking-model-list`, `claude.disable-claude-cloak-mode`, `claude.header-defaults.*` | Claude cooldown scope, cloaking and the fallback request headers (`user-agent`, `package-version`, `runtime-version`, `os`, `arch`, `timeout`, `timezone`, `stabilize-device-profile`). `header-defaults.native-entrypoints` lists further Claude Code entrypoint names whose requests pass through as Claude Code's own, such as `[t3-code]` for T3 Code; a value that is not a list of names (ASCII letters, digits, `.`, `_`, `-`) is refused. |
| `claude.tool-search` | `false` by default. `true` turns Codex client `tool_search` on Responses requests to Claude into Anthropic native tool search (`defer_loading` tools and `tool_reference` results) on credentials that support it: Anthropic's own API, or a Claude API key with `native-tool-search: true`. Other credentials and models that predate tool search get the request without `tool_search`. The Codex model catalog then advertises the search tool for a Claude model only when every credential serving it supports native tool search. |
| `claude.server-side-fallback` | `false` by default. `true` adds Claude Code's server-side refusal fallback to cloaked requests that name no `fallbacks`: `claude-opus-5-5` falls back to `claude-opus-4-8`, and `claude-fable-5-1` to `claude-opus-5`. A client's own `fallbacks`, including `[]` and `"default"`, is always sent as written. Whatever the setting, when Anthropic reports a fallback, translated answers name the model that served and each hop: Chat Completions in `model` and `choices[0].delta.fallback`/`fallbacks` (streamed) or `choices[0].message.fallback`/`fallbacks`, Responses in `model` and `response.fallback`/`fallbacks`. Usage records name the serving model. Native Messages answers are unchanged. |
| `xai.inject-x-search` | Adds the `x_search` tool to xAI requests. |

Older files spell these as `oauth.providers.codex.*`, `oauth.providers.claude.*` (with `claude-code.disable-cloaking-model-list`) and `oauth.providers.xai.*`, or as the flat `codex`, `claude`, `claude-code`, `disable-claude-cloak-mode`, `claude-header-defaults` and `xai` keys. They load the same way; when a setting appears more than once, `upstream` wins, then `oauth.providers`, then the flat key. The next save through the dashboard or the v8 Management API writes it under `upstream`. The Management API reads and writes these at `/v8/management/config/upstream/...`. It also accepts the `oauth/providers/...` paths, as CLIProxyAPI does: a read there shows the current value, and a write or delete there changes it under `upstream`. The same goes for `client.codex.optimize-multi-agent-v2` at its older `oauth/providers/codex`, `providers/codex` and `codex` paths.

## api-keys

Provider API keys, as opposed to account sign-ins, go here, grouped by provider: `claude`, `codex`, `xai` and `meta`. The dashboard's Provider keys page edits them. For example:

```yaml
api-keys:
  claude:
    - base-url: "https://api.anthropic.com"
      keys:
        - api-key: "sk-ant-..."
      models:
        - name: "claude-sonnet-5-5"
          alias: "sonnet"
```

The `gemini`, `interactions`, `vertex` and `openai-compatibility` groups (and their legacy `gemini-api-key`, `interactions-api-key`, `vertex-api-key` and `openai-compatibility` spellings) belong to providers this build removed. A config that fills one of them does not load, a reload that adds one keeps the running config, and a Management API write that sets one is refused, each with a message naming the setting. The same applies to `oauth.providers.antigravity`, `devin`, `aistudio` (`ws-auth`), `kimi`, `gemini`, `gemini-cli` and `vertex`, to `models.devin-catalog`, and to a removed provider's entry under `oauth.model-alias` or `oauth.excluded-models`. Empty values, as in CLIProxyAPI's example config, load. See [DIFFERENCES-FROM-GO.md](DIFFERENCES-FROM-GO.md#removed-providers).

A `models` entry with an `alias` is a per-file model alias in any auth file, like `model_aliases`.

`is-compat: true` on a `codex` key's model is refused: a file that sets it does not load, a reload that adds it keeps the running config, and a Management API write that sets it is refused. Codex requests are never rewritten for a compatible upstream; a `codex` key on another host already gets the client's request as sent. Other providers keep `is-compat`. CLIProxyAPI accepts it.

## routing

How the server picks an account for each request. [MULTI-ACCOUNT.md](MULTI-ACCOUNT.md) explains these in detail.

| Setting | What it does |
|---|---|
| `strategy` | `soonest-reset` (alias `reset-first`, the default when unset: select the account whose weekly window resets soonest), `round-robin`, `fill-first` or `weighted-round-robin`. Set `round-robin` to take the accounts in turn as Go does. [Routing strategies](MULTI-ACCOUNT.md#routing-strategies) explains each one. |
| `session-affinity` | `true` keeps a conversation on the account that served its first request. If omitted, the server default is `false`, as in Go. |
| `session-affinity-ttl` | How long a conversation stays bound to its account, `"1h"` by default. |
| `session-affinity-rebind-on` | `any` (default) moves a conversation to another account when its account cools down, fails or is disabled. `never` keeps it on its account and fails its requests while that account is unavailable. Needs `session-affinity: true`. [Never move a conversation](MULTI-ACCOUNT.md#never-move-a-conversation) explains it. |
| `session-affinity-rebind-on-models` | A list of models whose conversations are never moved, as with `never`, while other models follow `session-affinity-rebind-on`. Name the model as clients request it; letter case and a thinking suffix such as `(high)` are ignored. Empty by default. Needs `session-affinity: true`. |
| `retry.request-retry` | Extra rounds over the accounts after a failed attempt, `0` by default. |
| `retry.max-retry-credentials` | At most this many accounts tried per round; `0` means all of them. |
| `retry.max-retry-interval` | The longest wait, in seconds, for an account to come out of cooldown before retrying; `0` means do not wait. |
| `cooldown.disable-cooling` | `true` keeps failing accounts in rotation instead of resting them. |
| `cooldown.transient-error-cooldown-seconds` | How long to rest an account after a temporary upstream error; `0` means 60 seconds, a negative value turns it off. |
| `cooldown.save-cooldown-status` | `true` keeps cooldowns in `.cds` files in `auth-dir`, so a restart does not forget them. |
| `cooldown.max-trusted-cooldown` | A cliproxy-rs addition. When an account hits its usage limit, the provider says when it resets, sometimes days ahead, and the account rests until then. Providers often reset early, so cliproxy-rs trusts the stated time for at most this long (`"1h"` by default; a Go duration such as `"90m"`, or a bare number meaning seconds; at least 10 seconds), then lets the next request through to check. If the account is still limited, the next rest is twice as long, and never longer than the stated reset. `0` trusts the stated reset, as CLIProxyAPI does. An unreadable value is logged and the default is used. See [differences from Go](DIFFERENCES-FROM-GO.md#deliberate-differences). |

### Optional preset: fail over only on 429

This commented preset keeps 429 cooldown and failover for Claude and Codex OAuth accounts. It stops ordinary failover after a failed attempt for the listed non-429 statuses, without adding a cooldown. Credential-preparation failures and an enabled `requests.streaming.bootstrap-retries` can still cause another attempt. Unlisted statuses keep normal handling. The preset applies only to OAuth accounts and leaves plan limits and provider checks unchanged. A credential's own `request_scoped_errors` rules take precedence.

Uncomment the block to use it. `oauth-request-scoped-errors` is the legacy spelling of `oauth.request-scoped-errors`; use only one. `(?s).*` matches any body, including an empty one. Rules need a body matcher; status alone does not match.

```yaml
# oauth-request-scoped-errors:
#   claude: &plan-limits-only
#     - {status: 429, match-regexr: ["(?s).*"], action: continue-and-cooldown}
#     - {status: 400, match-regexr: ["(?s).*"], action: stop}
#     - {status: 401, match-regexr: ["(?s).*"], action: stop}
#     - {status: 402, match-regexr: ["(?s).*"], action: stop}
#     - {status: 403, match-regexr: ["(?s).*"], action: stop}
#     - {status: 404, match-regexr: ["(?s).*"], action: stop}
#     - {status: 408, match-regexr: ["(?s).*"], action: stop}
#     - {status: 500, match-regexr: ["(?s).*"], action: stop}
#     - {status: 502, match-regexr: ["(?s).*"], action: stop}
#     - {status: 503, match-regexr: ["(?s).*"], action: stop}
#     - {status: 504, match-regexr: ["(?s).*"], action: stop}
#   codex: *plan-limits-only
```

## requests

| Setting | What it does |
|---|---|
| `proxy-url` | An outbound proxy for every upstream request and for remote model catalog downloads (`models`), such as `socks5://127.0.0.1:1080` or `http://proxy:3128`. `direct` or `none` bypasses every proxy, including `HTTPS_PROXY` and `HTTP_PROXY`. A single account can use its own proxy instead for its upstream requests; see [per-account proxies](MULTI-ACCOUNT.md#per-account-proxies-and-request-shaping). |
| `tls-handshake-timeout-seconds` | Seconds a new connection to `api.anthropic.com` (Claude) or `chatgpt.com` (Codex) may take to be ready, so a server that accepts the connection but never answers the TLS handshake fails the attempt and request retry can engage. The default `0` waits indefinitely. It never limits a request once connected. In cliproxy-rs it also covers the DNS lookup, the TCP connect and a proxy's CONNECT, which Go leaves unbounded. |

`payload` rules (`default`, `default-raw`, `override`, `override-raw`, `filter`) change the body sent to every provider except Codex: a request served by a Codex credential reaches it as the client sent it, whatever the rule's model or protocol ([docs/codex/CONTRACT.md](codex/CONTRACT.md#settings)). The `codex` protocol still matches other providers that speak it, such as xAI. With `multimedia.disable-image-generation` on, a Codex request that carries an `image_generation` tool is refused instead of having the tool removed. The mode is global: Go v8.1's per-credential `disable-image-generation` on an API key or key group is refused when the config loads ([DIFFERENCES-FROM-GO.md](DIFFERENCES-FROM-GO.md#per-credential-image-generation-mode)).

Claude accounts ignore `HTTPS_PROXY` and `HTTP_PROXY`. Without an explicit proxy, they connect directly. Set `requests.proxy-url` or the account's `proxy_url` when you need one. Claude API keys pointed at a custom, non-Anthropic base URL use the standard transport, which can inherit environment proxies.

## observability

| Setting | What it does |
|---|---|
| `logs.logging-to-file` | `true` writes the log to `main.log` in a `logs` folder, rotated, instead of standard output. |
| `logs.logs-max-total-size-mb` | The most disk space the log files may use. |
| `logs.request-log` | `true` writes one file per request with client and upstream request/response sections. Recognised sensitive headers and URL fields are masked, but bodies can contain credentials, including Realtime client secrets, as well as private prompts and output. Keep the logs private. |
| `usage.claude-cache-telemetry` | A cliproxy-rs addition, `false` by default. With `usage.usage-statistics-enabled: true` and management enabled, adds content-free final-wire Claude cache observations to the existing usage queue and RESP channel. No tokenizer or maintenance requests run. Hashes rotate on restart; additional records without returned usage have `usage_observed: false`. Large payloads add parsing and hashing work before upstream send. See [Claude cache telemetry](CLAUDE-CACHE-TELEMETRY.md). Go ignores the setting at startup, preserves it on v0 saves, and archives it on v8 edits. |
| `pprof.enable` | `false` by default. `true` starts a separate plain-HTTP debug listener, without API keys, management authentication or TLS. Keep it on loopback: its command-line route can expose arguments, and profiling consumes CPU. Changes apply without a restart. |
| `pprof.addr` | The debug listener address, `"127.0.0.1:8316"` by default, also used for an empty or whitespace-only value. Changes move the listener without a restart. A bind failure is logged without stopping the main server; another config publication retries it. |

The legacy top-level `pprof` mapping works too. `/debug/pprof/` lists the routes;
`cmdline` returns NUL-separated arguments and `symbol` accepts program counters in
the raw query or a POST body, separated by `+`. Go runtime profiles return plain-text
`501` answers. CPU `profile?seconds=30` requires a Unix build with
`cargo build --release -p cliproxy --features cliproxy-internal/pprof` and returns a pprof
protobuf. Default builds and the local Docker image exclude the
profiler and symbol resolver. Their `symbol` route consumes POST bodies but returns
only `num_symbols: 1`, without resolving any names, including shared-library names.
With the feature, an unstripped build gives more symbol names. Do not use another
SIGPROF profiler in the same process. Listener changes allow five seconds for active
requests to finish. On timeout, the error is logged, active requests continue, and
no replacement starts until another config publication. Temporary accept errors
keep the listener open and back off from 5 ms to one second; config changes and
shutdown interrupt the wait. Addresses require numeric ports; unlike Go, `:` and
service-name ports such as `:http` are not accepted.

## storage

The history store keeps what the server records about its own operation: one row per upstream attempt the usage tracker settles (time, request ID, provider, model, account, status, token counts, latency) and every server log line. An attempt that ended before the provider reported usage is kept with its token counts marked unknown, including the ones the usage queue leaves out (on Claude and xAI, which need provider usage). The dashboard reads it, so request history and the server log survive a restart. Rows never hold a client key, a provider key, a client address or a prompt: an API-key credential is recorded by its `auth_index` only.

| Setting | What it does |
|---|---|
| `backend` | `sqlite` (the default) keeps the history in an embedded SQLite file. `postgres` keeps it in PostgreSQL. `none` records nothing. Any other value stops the server at start. |
| `sqlite-path` | The SQLite file. By default `history.db` in `$WRITABLE_PATH` when it is set, otherwise in the auth directory. The file is created with owner-only permissions; SQLite keeps `-wal` and `-shm` files beside it. |
| `postgres-dsn` | Required with `backend: postgres`: a `postgres://` URL or `key=value` connection string. Unset parts come from the libpq environment (`PGHOST`, `PGUSER`, `PGPASSWORD`, `PGSSLMODE` and so on); keep the password in `PGPASSWORD` rather than in `config.yaml`, which the Management API can read. |
| `postgres-schema` | The schema for the history tables (`cliproxy_history_requests`, `cliproxy_history_events`, `cliproxy_history_schema`), created when missing. Empty uses the connection's search path, usually `public`. One server per schema: two servers appending to the same tables could make the dashboard skip a row. |
| `retention-days` | Rows older than this many days are deleted, hourly. `30` by default; `0` keeps everything. Changes apply without a restart. |

`backend`, `sqlite-path`, `postgres-dsn` and `postgres-schema` are read at start; change them and restart. A database whose history schema is newer than the server supports is refused. When the store cannot be opened (for example a read-only directory), the server logs an error and serves without recording. Writes happen in the background in batches: a slow disk never delays a request, and entries that do not fit the bounded queue are dropped and counted rather than waited for. An orderly shutdown waits up to five seconds for queued entries to be written. Home mode records nothing, as it has no dashboard.

While a history store is open, every upstream attempt is tracked as if `observability.usage.usage-statistics-enabled` were on. The usage queue, its RESP channel and the live feed still follow that setting. Tracking also sends a request body to an HTTP/1.1 upstream in 64 KiB pieces, with the same bytes and `Content-Length`.

## models

| Setting | What it does |
|---|---|
| `catalog`, `codex-catalog` | Where the model catalog (`models.json`) and the Codex client catalog come from: an absolute local path or an `http`/`https` URL. Empty keeps the default. Any other value, such as a relative path, `~/models.json` or a `file://` URL, refuses the config, as in CLIProxyAPI v8.0.35. Each catalog is read at start (the default Codex client catalog when it is first needed) and every three hours. A failed read is tried again after 30 seconds, then at doubling intervals up to 10 minutes. A URL, and the default, is downloaded through `proxy-url`; if `proxy-url` is not a usable proxy URL, the download fails and the last valid catalog stays. See [DIFFERENCES-FROM-GO.md](DIFFERENCES-FROM-GO.md). |

To read both catalogs now instead of waiting for the next three-hourly read, send `POST /v8/management/models/refresh` (or `POST /v8/management/routing/model-definitions/refresh`) with the management key:

```sh
curl -X POST -H "Authorization: Bearer $MANAGEMENT_KEY" http://127.0.0.1:8317/v8/management/models/refresh
```

The answer names each catalog's source, whether it was read, and the providers whose models changed. It is 200 when every catalog was read or skipped, and 502 when one failed. A failed catalog keeps its last valid data. A catalog whose source is `embed` (`--local-model`) or `disabled` (models.json in Home mode) is skipped. Requests sent while a read is running wait for that read instead of starting another.

A refresh reads only these two catalogs. It never asks a provider account which models it serves, so no provider credential is sent.

## worker-threads

`worker-threads: 4` at the top level sets how many threads serve requests. Without it, cliproxy-rs uses the smaller of the CPU count and two, which is plenty for one person: a coding-agent request with a 300 KB prompt costs about 20 to 30 ms of CPU (a small chat request about 1 ms), and most of a request's time is spent waiting on the provider. Each extra thread can keep its own pool of freed memory, so more threads mean a larger resident size. The `TOKIO_WORKER_THREADS` environment variable overrides it.

The key is read once at start from the `-config` file (`./config.yaml` by default), before Home supplies a config. It has no effect in the config Home supplies (the local `-config` file still applies); set `TOKIO_WORKER_THREADS` there. A value there that differs from the running thread count logs a warning.

This setting exists only in cliproxy-rs. CLIProxyAPI starts with it in the file and keeps it through v0 Management API saves, but any v8 configuration write comments it out, and uploading a whole `config.yaml` that contains it is refused. With a config shared between the two servers, use `TOKIO_WORKER_THREADS`. See [DIFFERENCES-FROM-GO.md](DIFFERENCES-FROM-GO.md).

## plugins (not supported)

This fork has no native plugin support. A `plugins` section, in either layout and whatever it holds (`plugins: {enabled: false}` included), makes the config invalid: the server does not start, a reload keeps the running config, and a Management API write that adds one is refused. Delete the section; [MIGRATING-FROM-GO.md](MIGRATING-FROM-GO.md#native-plugins) lists the built-in replacements.

## Environment

- `MANAGEMENT_PASSWORD`: the management key, instead of `management.secret-key`.
- `TOKIO_WORKER_THREADS`: the number of request threads, instead of `worker-threads`.
- `RUST_LOG`: overrides the log level, for example `RUST_LOG=debug`. Module filters use the current Rust paths, such as `RUST_LOG=info,cliproxy_internal::providers=debug`.
- `CLIPROXY_NO_UPDATE_CHECK=1`: disables explicit checks for the upstream Rust project's latest release.
- A `.env` file in the working directory is loaded at start, as in CLIProxyAPI.
- `PGSTORE_DSN`, `OBJECTSTORE_ENDPOINT` and `GITSTORE_GIT_URL` (CLIProxyAPI's remote config and credential stores) are not supported: when one is set, the server logs how to move off it and stops. Keep `config.yaml` and the auth directory on a persistent volume instead. The request history can live in PostgreSQL; see [storage](#storage).
