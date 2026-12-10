# Features this fork does not adopt

These Go features were researched under the selective upstream trackers for
v8.0.67 ([#66](https://github.com/zakstak/cliproxy-rs/issues/66)) and v8.1.19
([#266](https://github.com/zakstak/cliproxy-rs/issues/266)) and declined.
Each section names the Go feature, the current Rust behavior, the reason, and what would
reopen the decision. Paths refer to this repository.

Two rules decide most of these. The proxy stays transparent to providers: beyond the
rewrites it already carries, such as Claude cloaking
(`crates/cliproxy-internal/src/providers/claude/cloak.rs`), it adds no new tools, instructions or replayed
provider content to requests. And a feature needs a retained client or deployment that
uses it.

## Claude web-search result replay (C6, #74)

Go caches Claude web-search results and replays them, encrypted, into later requests. The
v8.0.67 fixes scope that cache to the upstream credential and drop citations whose results
are missing.

Rust has no web-search result cache. Its only web-search edit removes empty
`allowed_domains` and `blocked_domains` lists from `web_search_*` tools
(`sanitize_for_upstream` in `crates/cliproxy-internal/src/providers/claude.rs`). The fixes have nothing to
apply to.

**Reason:** adding the cache would make the proxy send provider content from an earlier
response in a later request. That breaks provider transparency.

**Reconsider when:** a retained client fails without replayed search results, and the
provider documents replay as the client's job that a proxy may take on.

## Persistent Claude session date pins (C7, #75)

Go stores the date pinned to each cloaked Claude session in a bbolt key-value store, so
the pin survives a restart.

Rust keeps the pin in the session's in-memory continuity entry (`pin_date` in
`crates/cliproxy-internal/src/providers/claude/session.rs`). The entry expires an hour after the session's
last request and is evicted at 4,096 entries. Only cloaked requests read the pin
(`crates/cliproxy-internal/src/providers/claude.rs`, the `pin_date` call inside the `cloak` branch).

**Reason:** a lost pin matters only for a cloaked session that started on an earlier date
and continues after a restart. That session loses its cached prefix once. Persistence
would add a store, retention and corruption handling, and rules for several processes, to
save that one cache miss.

**Reconsider when:** restarts during long cloaked sessions are frequent enough that the
cache misses show up in usage data.

## Muse reminder tool (M3, #83)

Go adds a Muse reminder decision tool to every Muse request that carries tools.

Rust's Meta executor edits tools the caller sent, for example removing
`search_content_types` from `web_search` tools, which Meta rejects. It adds no tools and
has no Muse reminder tool (`crates/cliproxy-internal/src/providers/meta.rs`).

**Reason:** the proxy would add a tool the caller did not send. That breaks provider
transparency. Go cites one Muse 1.4.12 capture; no checked official source says the tool
is required.

**Reconsider when:** Meta documents the tool as required, or the official Muse Code client
is shown to add it to its own requests. In that case the client sends it, and the proxy
still should not.

## Durable Codex refresh claims and receipts (A5, #93)

Go writes a durable claim before it sends a Codex token refresh and a receipt after, so
that after a crash no process reuses a refresh token whose outcome is unknown. Its claims
never expire, and its receipts contain the new credentials.

Rust has no durable refresh journal. On one node, a Codex refresh runs as one transaction
under a per-credential preparation lock and the credential file's `<file>.lock`, reads the
file again under that lock, and adopts tokens another process already rotated
(`refresh_codex_file` in `crates/cliproxy-internal/src/runtime/mod.rs`). Shutdown waits for a grant
in flight to be written. Claude refresh is single-flighted per token endpoint and refresh
token (`crates/cliproxy-internal/src/providers/oauth.rs`). A4
([#92](https://github.com/zakstak/cliproxy-rs/issues/92)) made renewal and quarantine
correct. A crash between the refresh request and the file write can still lose the new
tokens.

**Reason:** a real guarantee needs a new persistence protocol for credential files, with
operator recovery for stuck claims and protected storage for receipts. That is extra-large work, and Go's version keeps credentials in receipts and
claims that never expire. The locking above covers single-node deployments.

**Reconsider when:** this fork runs several nodes against shared credentials, or a lost
refresh after a crash is observed.

## Weighted routing fairness with session affinity (R3, #96)

Go's weighted routing counts requests that session affinity pins, so each account's share
of all requests follows its weight.

Rust's `weighted-round-robin` advances its counters only on requests it picks itself.
A request bound to an account by session affinity skips the pick (`pick_legacy` and the
LCP branch in `crates/cliproxy-internal/src/runtime/scheduler.rs`). With affinity on, weights split new
conversations, not requests. The default strategy is `soonest-reset`
(`crates/cliproxy-internal/src/runtime/scheduler.rs`, [Several accounts](MULTI-ACCOUNT.md)).

**Reason:** no deployment of this fork uses weighted routing; they use the
`soonest-reset` default. Request-level fairness under affinity needs its own state model
and starvation bounds.

**Reconsider when:** a deployment needs a request-level weighted split with session
affinity on.

## Full-chain compression (P1, #106)

Go compresses Codex upstream requests with zstd, compresses downstream HTTP responses,
negotiates downstream WebSocket compression, and resends a request uncompressed after a
400 or 415.

Rust already decodes compressed traffic on these paths: zstd client request bodies on the
OpenAI-format routes (`decode_body` in `crates/cliproxy-internal/src/gateway/openai.rs`), compressed upstream responses
(`crates/cliproxy-internal/src/providers/upstream.rs`) and permessage-deflate frames on the upstream Codex
socket (`crates/cliproxy-internal/src/providers/codex_ws_deflate.rs`). It sends upstream requests and
downstream responses uncompressed (`hop_by_hop` in `crates/cliproxy-internal/src/gateway/respond.rs`
drops `Content-Encoding`). A zstd body from the first-party Codex client
([Codex contract](codex/CONTRACT.md#transport-matrix)) is decoded and sent upstream
uncompressed.

**Reason:** this fork runs on LAN and tailnet gateways, where bandwidth is not the limit.
Encoders add memory per open stream. The resend after a 400 or 415 can run a request twice
when the provider did execute the first one.

**Reconsider when:** a deployment serves clients over a slow link and measures a benefit,
or a provider requires compressed requests.

## Per-account connection pools (P2, #107)

Go can give each API key its own upstream connection pool. It later disabled default
connection reuse for Claude (Go `2c5b01f4`).

Rust shares clients per effective proxy in a bounded 64-entry LRU, not per credential
(`crates/cliproxy-internal/src/providers/proxy.rs`, `crates/cliproxy-internal/src/providers/tls.rs`). Codex reuses chatgpt.com
connections by default since [#151](https://github.com/zakstak/cliproxy-rs/pull/151)
(`CHATGPT_KEEP_ALIVE_DEFAULT` in `crates/cliproxy-internal/src/providers/codex_request.rs`).

**Reason:** no measured benefit. One pool per credential grows connections and file
descriptors with every rotated or added account, and needs retirement rules for each.

**Reconsider when:** a measurement shows a handshake or latency cost that per-credential
pools remove, with memory and descriptor bounds.

## Home cluster rebalance and latency probing (D2, #109)

Go adds planned rebalance handoff between Home nodes, latency probes, reused-turn usage
and release fencing.

Rust's Home mode is a node that takes its config and credential dispatch from a Home
control plane (`crates/cliproxy-internal/src/home/mod.rs`). It has none of these coordination messages.

**Reason:** this is an extra-large distributed-systems feature that needs a mixed-version
protocol design. No deployment of this fork runs a multi-node Home cluster.

**Reconsider when:** this fork runs as several Home nodes and rebalancing is needed.

## Draft gateway discovery and mDNS cache (D3, #110)

Go replaces its discovery TXT schema with the nine keys of the individual Internet-Draft
`draft-su-ai-gateway-discovery-00`, rewrites its mDNS browser with per-interface bounded
caches to resolve split responses, and deprecates `advertise-management` (the draft never
advertises management endpoints).

Rust keeps Go v8.0.35's discovery: the `discover` command and an advertisement that is off
unless `server.discovery.enabled` is set. `advertise-management` defaults to `false`
(`crates/cliproxy/src/discovery/mod.rs`).

**Reason:** this fork's deployments do not use LAN discovery. The draft is a `-00`
individual draft that can still change, and switching schemas changes what peers and
`discover` read. Management is already not advertised by default.

**Reconsider when:** a deployment uses LAN discovery, or the draft is adopted by a working
group.

## Named WebSocket lanes, `stream_id` (FP6, #120)

The OpenAI Responses WebSocket guide documents concurrent named lanes on one socket,
selected by `stream_id`.

Rust has no `stream_id` state. A Codex socket has one queue of pending creates, and a
`response.created` starts the oldest one (`crates/cliproxy-internal/src/providers/codex_duplex.rs`). The
[Codex contract](codex/CONTRACT.md#transport-matrix) lists lanes as not used by the pinned
client.

**Reason:** current official codex-rs does not send `stream_id`, so no retained client
needs it. Correct support needs pending queues, active responses, interrupts, failures and
usage per lane: an extra-large state model.

**Reconsider when:** a first-party client sends `stream_id`.

## Per-credential Codex image generation mode (#247)

Go v8.1 (`a44702ef`, Go issue #5874) lets one Codex credential override the global
`multimedia.disable-image-generation` mode. The setting is `disable-image-generation` on
a `codex-api-key` entry or on a v8 `api-keys.codex` group or key, and the
`codex_disable_image_generation` attribute of a credential that Home dispatches. Go
applies the credential's mode when it adds the image tool to that credential's requests
or strips it from them. On the Images API, Go skips credentials whose mode is `true`,
and a credential whose mode allows images can serve when the global mode is `true`.

Rust has only the global mode, and it changes no Codex body. A Codex request that
carries an `image_generation` tool, or a `tool_choice` that names it, is refused with a
400 before dispatch when that mode would strip the tool. The Images API keeps its own
`true` refusal ([Codex settings](codex/CONTRACT.md#settings)). Go's per-credential
setting is refused instead of ignored. The config does not load, a reload keeps the
running config, a Management API write is refused, and a Codex credential that Home
dispatches with the attribute fails with `502 invalid_auth`. A null value on a key,
which Go reads as no override, still loads from `config.yaml`.

**Reason:** the problem Go fixed does not exist in this fork. Go added
`{"type":"image_generation"}` to every Codex request by default. Azure OpenAI Responses
endpoints behind `codex-api-key` reject that tool without an
`x-ms-oai-image-generation-deployment` header, so every request to such a key failed.
The override turned off that addition for one key. This fork never adds the tool to a
request a client sends (#28,
[Permitted transformations](codex/CONTRACT.md#permitted-transformations)). An
`image_generation` tool reaches a credential in two cases only: a client puts it in its
own Responses, Chat Completions or Claude request, or a client calls the Images API and
the Images adapter builds the tool request for that image
([Token counts and images](codex/CONTRACT.md#token-counts-and-images)). The pinned
first-party client never puts the tool in a turn. Its image generation is its own
`image_gen.imagegen` function tool, which calls the provider's Images API, and it offers
that tool only on a Codex-backend sign-in that is not on the Free plan, or with an OpenAI
actor authorization header, for a
model that accepts image input (`codex-rs/ext/image-generation` and
`image_generation_available` in `codex-rs/core/src/tools/spec_plan.rs` at
`44ccf394573c`). Both cases are image requests the client made, which the global mode
governs. A per-credential mode in
this fork would not strip the tool. It would have to decide which credential may serve
a request from the request's body, on native HTTP, native WebSocket, the translated
route and the Images API. If that check ran after the scheduler picked a credential, the
same request could pass or be refused depending on the credential picked. A Responses
WebSocket connection stays on one credential
([Socket and account ownership](codex/CONTRACT.md#socket-and-account-ownership)), so a
later turn that adds the tool could not move and would have to be refused in the middle
of a conversation. No deployment of this fork serves one model name from both
credentials that can generate images and credentials that cannot, and no operator has
asked for that.

Accounts that differ do exist. A Sign in with ChatGPT credential does not accept image
generation, and its refusal is a request fault that no other account retries
([SIWC Responses profile](codex/CONTRACT.md#siwc-responses-profile)). An operator who
holds such a credential, or an Azure-backed key, beside ChatGPT logins can keep them
apart by model name: a `prefix` or `models` aliases on the key, or `excluded-models`.
Clients then choose a capable pool by the model they name. To refuse image tools on
every Codex route, set `multimedia.disable-image-generation`.

**Reconsider when:** a deployment must serve one model name from credentials with
different image capability, and a retained client sends `image_generation` to that
name. A provider-documented signal for an account's image capability would also reopen
this. The design would then be a credential filter that the scheduler applies before
it picks a credential, never a body edit. When no credential qualifies, the request is
refused with a 400. A bound WebSocket connection whose credential does not qualify
refuses the turn with a 400 instead of moving.
