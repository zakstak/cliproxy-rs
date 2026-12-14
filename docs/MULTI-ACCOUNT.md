# Several accounts

This guide covers routing across your own accounts and API keys, for use on your own machines. Do not pool other people's subscriptions. Read [Accounts and provider terms](../README.md#accounts-and-provider-terms). It assumes the proxy is already running ([INSTALL.md](INSTALL.md)).

## Add the accounts

Sign in to each account once, from the dashboard (Connect account) or the command line (`--claude-login`, `--codex-login`). Every sign-in becomes one file in `auth-dir`, and every file is one account in the rotation.

The provider's sign-in page uses whatever account your browser is logged into. To add a second Claude account, log out of claude.ai first, or open the sign-in link in a private window or another browser profile; `--no-browser` prints the link instead of opening it. The dashboard's Accounts page lists every account with its state, and lets you disable one without deleting it.

### Sign one account in again

When one account's sign-in has expired or was revoked, sign that account in again without touching the others. Start the sign-in through the Management API with the account's file name:

```sh
curl -H "Authorization: Bearer $MANAGEMENT_KEY" \
  "http://127.0.0.1:8317/v8/management/oauth/auth-url?name=work-claude.json"
```

`name` takes the file name or credential ID shown on the Accounts page, or use `auth_index`. The v0 routes (`anthropic-auth-url`, `codex-auth-url`, `xai-auth-url`, `meta-auth-url`) take the same parameters. `provider` is optional and, when given, must be the account's provider. The answer is the usual sign-in link and `state`; finish the sign-in as for a new account. This works for Claude, Codex, xAI and Muse (`meta`) accounts.

The signed-in account must be the one the file stores (the same account ID, organization or email, where the file records them). The proxy then updates that file in place: it keeps the file name and every setting in it (priority, weight, label, `proxy_url`, `disabled`, a custom `base_url`, a Claude account's device identity and the rest), and replaces the tokens and what the sign-in reports about the account. If the browser signed in to another account, or the file records no account identity to compare with, nothing is saved and the sign-in reports why without naming either account. The sign-in's own requests to the provider go through the account's `proxy_url` (else `requests.proxy-url`), the way its other requests do.

## Routing strategies

`routing.strategy` decides which ready account serves the next request.

| Strategy | What it does | Use it when |
|---|---|---|
| `round-robin` | Takes the accounts in turn, one request each. | The accounts are alike and you want the load even. |
| `fill-first` | Uses one account until it cools down or reaches a limit, then the next. | You prefer one account and keep another as a fallback. |
| `weighted-round-robin` | Takes the accounts in turn in proportion to each account's `weight`. An account with weight 0 is left out. | The plans differ in size. |
| `soonest-reset` (default, alias `reset-first`, a cliproxy-rs addition) | Selects the account whose weekly window resets soonest, until it cools down or reaches a limit, then the next soonest. An account without a known reset gets one request to learn it. | You have several subscriptions and want each one's quota used before its week resets. |

`soonest-reset` is the strategy when `routing.strategy` is unset or empty. It spends the subscription whose weekly window frees up soonest, so quota that would expire at the reset is used first. Reset times come from the usage headers of each account's last response (`anthropic-ratelimit-unified-*` for Claude, `x-codex-*` for Codex). Among the ready accounts of the highest priority:

- Accounts that have used up a usage window come last.
- An account without a known reset gets one request to learn it, then ranks by what that response reported.
- Accounts with a known reset go earliest reset first. Accounts whose responses report no reset come after them.
- Accounts that rank the same take turns, one request each.

Accounts that never report a reset, such as API keys and providers without usage headers, each get their one probe request and then rank the same, so after the first request each they take turns as with `round-robin`. When several providers serve the same model, the first provider in the request's provider order is used until none of its accounts is ready, as with `fill-first`; `round-robin` spreads requests across the providers instead.

With session affinity on, a conversation stays on the account that served its first request while that account is ready. The strategy picks the account for new conversations and for a conversation whose account cools down or reaches a limit.

To take the accounts in turn as before, set the strategy explicitly:

```yaml
routing:
  strategy: round-robin
```

CLIProxyAPI has no `soonest-reset`: it reads that value, and an unset strategy, as `round-robin`.

`soonest-reset` ranks accounts by the usage headers of their last responses. An account whose one-hour rest after a stated reset has ended (see [Cooldowns and limits](#cooldowns-and-limits)) still reports its window as used up, so it sorts last and is checked only when the other accounts are used up or cooling.

You can change the strategy on the dashboard's Configuration page, or in `config.yaml`.

Each account can also have a `priority` (default 0). The proxy only uses the accounts with the highest priority among those that are ready, and falls back to lower ones when all of those are cooling down or disabled. Set Priority and Weight per account on the dashboard's Accounts page, or as top-level `"priority"` and `"weight"` fields in the account's file.

## Session affinity

To enable affinity, set this in `config.yaml`:

```yaml
routing:
  session-affinity: true
```

With affinity on, a conversation stays on the account that served its first request. Providers keep a prompt cache per account, so the next turn of a conversation on the same account reads the long shared beginning from cache: it is cheaper against your limits and the reply starts sooner. Moving a conversation to another account throws that cache away. The proxy recognises a conversation from the session headers that Claude Code, Codex, OpenCode and similar tools send. When a request has none, the proxy matches its messages against the conversations it has seen for the same client key and model: a conversation that grows keeps its account, a branch of an earlier conversation stays on that conversation's account, and a conversation whose early history was summarised (compacted) is recognised from the turns it kept. A request that matches no earlier conversation starts a new one, which its next turns are matched against. Message matching needs a client key (`access.api-keys`) and at least one message that is not a system message; a request without either is identified by its instructions and first user message instead, and when it has no user message, by a hash of its first messages.

When `session-affinity` is omitted, both cliproxy-rs and CLIProxyAPI default to off. Affinity works with the routing strategy: a bound conversation keeps its account; new conversations follow the strategy. When the bound account cools down or is disabled, the conversation moves to another account. `session-affinity-ttl` (default `"1h"`) controls how long an idle conversation keeps its account. `session-affinity-subagents` (default `true`) binds child sessions to their parent's account too, for the same model and only when the child comes with the same client key as the parent's conversation. A Codex Guardian reviewer (the approval reviewer Codex runs with `x-openai-subagent: guardian` and `x-codex-parent-thread-id`) usually runs on another model, so it takes the account its parent used most recently on any model, if that account can serve the reviewer's model and is ready. A reviewer that already has an account of its own keeps it.

### Never move a conversation

By default a conversation moves to another ready account when its own account cools down, fails or is disabled, so the request succeeds but the prompt cache starts again. To keep every conversation on its first account instead, opt in:

```yaml
routing:
  session-affinity: true
  session-affinity-rebind-on: never
```

With `never`, a bound conversation is served only by its account:

- When that account fails during a request, the client gets the account's own error. Retry rounds (`routing.retry.request-retry`) retry only that account, and `routing.retry.max-retry-interval` waits only for that account's cooldown.
- While that account cannot serve the conversation (it is cooling down, out of quota, disabled, removed, or its sign-in was refused), requests in the conversation fail with status 503 and code `session_auth_unavailable` (`error.code` on OpenAI routes; the start of the message on Claude routes). The response names no account. While the account's cooldown has a known end, the response has a `Retry-After` header with the remaining seconds.
- A failure, a removed account file and the Reset cooldown button keep the binding. An account that comes back under the same file serves its conversations again. Bindings are kept per set of providers that serve the model, so removing the last account of one provider changes that set: when another provider also serves the model, the conversation starts there; when none does, the request fails as one for an unknown model.
- The binding ends `session-affinity-ttl` after the last request the account served. Failed requests do not extend it. After that, the conversation's next request picks an account by the routing strategy.
- Bindings are per model: the same conversation on another model picks its own account. A fork or a subagent that would only inherit its parent's account picks by the strategy when that account is unavailable.
- Changing `strategy`, `session-affinity`, `session-affinity-ttl` or `session-affinity-subagents` clears every binding. Changing `session-affinity-rebind-on` keeps them.

To leave a stuck conversation, start a new session in the client or [release it](#release-a-conversation). `any` is the default. CLIProxyAPI's `quota` value is not supported and works as `any`. Home mode picks accounts remotely and ignores this setting.

To keep only some models' conversations in place, list them instead. Other models then follow `session-affinity-rebind-on`:

```yaml
routing:
  session-affinity: true
  session-affinity-rebind-on: any
  session-affinity-rebind-on-models:
    - claude-opus-4-6
```

A listed model behaves as under `never`, including when its account is removed or its cooldown is reset; other models' conversations move as usual. Name the model as clients request it: for a model alias, list the alias, not the upstream model behind it. Letter case and a thinking suffix such as `claude-opus-4-6(high)` are ignored. Changing the list keeps existing bindings. With `session-affinity-rebind-on: never`, the list changes nothing. Home mode ignores the list too.

### Release a conversation

An operator can free a conversation from its account without changing the routing policy or restarting. Name the session ID the client sends, for example Claude Code's session UUID:

```bash
curl -X DELETE -H "Authorization: Bearer $MANAGEMENT_KEY" \
  "http://127.0.0.1:8317/v8/management/routing/session-affinity?session_id=$SESSION_ID"
```

To free every conversation bound to one account, pass its `auth_index`, or its `name` (the file name or ID), instead of `session_id`. The answer counts the bindings removed: `cache_removed` for sessions, `lcp_removed` for conversations matched by their messages.

```json
{"status": "ok", "session_id": "6f0e8a51-3c2d-4b7a-9e10-2a4b6c8d0e1f", "removed": 1, "cache_removed": 1, "lcp_removed": 0, "active": true}
```

What each selector releases:

- `session_id` releases the session's bindings on every model and client key, with the aliases bound together with it: a prompt-cache key and its conversation ID name the same binding. A bare ID also matches its client-prefixed forms (`claude:<id>`, `codex:<id>` and the like); a prefixed ID matches only itself. The session's subagents and forks have bindings of their own and keep them. A subagent or fork released by its own ID can take its parent's account again while the parent is bound.
- `session_id` does not release a conversation the proxy recognises by its messages (a request without a session header or field). Release its account instead.
- `auth_index` or `name` releases every session and message-matched conversation bound to that account, whatever `session-affinity-rebind-on` says. The account stays available, with its cooldowns, and other accounts' bindings stay.

After a release, the conversation's next request picks an account by the routing strategy and is bound to it. Requests already in flight finish on their account and do not bind the released conversation to it again. An open Responses WebSocket connection keeps its account until it closes.

Passing both `session_id` and an account, or neither, answers `400`; an unknown account answers `404`. With `session-affinity` off, the answer has `"active": false` and removes nothing. The route exists only under `/v8/management`, and a Home mode node serves no Management API.

## Cooldowns and limits

When a provider answers 429 (too many requests, or a used-up limit), the proxy rests that account for that model and sends the request to the next ready account:

- If the provider says when to try again (a `Retry-After` header or a stated reset), the account rests that long, at least 10 seconds, but at most one hour at first ([`max-trusted-cooldown`](CONFIGURATION.md#routing)). Then the next request checks the account; while that check is out, other requests go elsewhere. If it is still limited, the next rest doubles, never past the stated reset. The dashboard shows such an account as "Limited until" the stated reset, with the time of the next check.
- Without that, the rest starts at one second and doubles on each further 429, up to 30 minutes.
- An error that says the whole account is out of quota rests the account for every model.
- A rejected token (401 or 403) rests the account for 30 minutes, and the dashboard marks it "Sign in again" when the sign-in has expired or was revoked.
- A successful request on the account clears its cooldown for that model.

`routing.retry.request-retry` (default 0) adds rounds over the accounts when every attempt in a round failed, and `routing.retry.max-retry-interval` (seconds, default 0) lets the proxy wait for an account to come out of cooldown instead of failing at once. The Reset cooldown button on the Accounts page clears the proxy's own record only; it does not give back any provider limit.

The optional [fail over only on 429 preset](CONFIGURATION.md#optional-preset-fail-over-only-on-429) keeps 429 failover for OAuth accounts. It stops ordinary failover after a failed attempt for the listed non-429 statuses. Credential-preparation failures and an enabled `requests.streaming.bootstrap-retries` can still cause another attempt.

## Read the quota view

The Accounts page asks each account's provider for its usage when you press Check quota (or Check limits on the Overview). For a Claude account it shows the rows Claude Code's own `/usage` shows:

- Current session: the 5-hour window.
- Current week (all models): the weekly limit.
- Current week (Fable only), (Opus only) and so on: a separate weekly cap for one model, when the plan has one.
- Extra usage: paid usage beyond the plan, in dollars, when it is turned on.

Each row shows how much is used and when it resets. Codex accounts show their 5-hour and weekly windows. Between checks, the proxy also reads the limit headers that Codex sends with every reply, so the Overview can show Codex limits without a check.

## Per-account proxies and request shaping

These settings go in the account's file in `auth-dir` (the server reloads it when the file changes):

```json
{
  "proxy_url": "socks5://user:pass@proxy.example.com:1080"
}
```

`proxy_url` sends that account's requests through its own proxy (`http://`, `https://`, `socks5://` or `socks5h://`); `"direct"` skips every proxy. Without it, the account uses `requests.proxy-url` from `config.yaml`. When neither is set, Claude accounts and the Codex chatgpt.com transport connect directly; standard transports for other endpoints can inherit environment proxies. For an API key in `config.yaml`, the same setting is `proxy-url` on the key's entry.

Claude request shaping follows CLIProxyAPI's rules. Its default `auto` mode can rewrite system prompts for non-native clients. To turn it off, set `"cloak_mode": "never"` in the account's file, or `oauth.providers.claude.disable-claude-cloak-mode: true` in `config.yaml`. The rewrite does not make using a Claude subscription in another tool permitted; use an API key or a supported cloud provider there.

## Codex over WebSocket

Codex accounts can talk to OpenAI over a WebSocket, the transport the Codex CLI itself uses, instead of one HTTPS request per turn. Turn it on per account with a top-level field in the account's file:

```json
{
  "websockets": true
}
```

For a Codex API key, set `websockets: true` on the key's entry under `api-keys.codex`.

## Reach the proxy from other machines

The simplest safe way is [Tailscale](https://tailscale.com/), which puts your machines on a private network:

1. Install Tailscale on the machine running the proxy and on the machines that use it.
2. In `config.yaml`, set `server.host` to the proxy machine's Tailscale address (the `100.x.y.z` address from `tailscale ip -4`), so only your tailnet can connect, and restart. Keep `access.api-keys` set.
3. On the other machines, use `http://<machine-name>:8317` (or the `100.x.y.z` address) as the base URL.

If you use `tailscale serve` to add HTTPS, it forwards from `127.0.0.1`, so also set `server.trusted-proxies: [127.0.0.1, "::1"]`. To open the dashboard from another machine, set `management.allow-remote: true`. Never expose the proxy to the internet, with Tailscale Funnel or any other tunnel, unless `access.api-keys` is set. Without client keys the proxy refuses requests from other machines and from tunnels that add forwarding headers, unless `access.allow-open-access: true` is set, in which case anyone who finds the address can use your accounts.

## A worked example: three Claude and two Codex accounts

This example is for one person using their own accounts on their own machines. The Claude Max account takes requests first. Two Claude Pro accounts take over while it cools down. Conversations stay on one account while it is ready, and both Codex accounts use WebSocket. Use Claude subscriptions only in native Anthropic applications, as described in [Accounts and provider terms](../README.md#accounts-and-provider-terms).

`config.yaml`:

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
  strategy: fill-first
  session-affinity: true
  session-affinity-ttl: "1h"
  retry:
    request-retry: 1
    max-retry-interval: 30
```

Sign in five times (three Claude accounts, two Codex accounts), then set these fields on the Accounts page, or add them to the files in `~/.cliproxy-rs/auth`:

| Account file | Fields | Why |
|---|---|---|
| Claude Max | `"priority": 10` | Used first. |
| Claude Pro, first | `"priority": 0` | Used when the Max account is cooling down. |
| Claude Pro, second | `"priority": 0` | Used when the Max account is cooling down. |
| Codex, first | `"websockets": true` | WebSocket transport. |
| Codex, second | `"websockets": true` | WebSocket transport. |

With `fill-first`, each provider's top-priority account serves requests until it cools down, then the next ready account takes over. A bound conversation stays on its account while that account is ready. Swap `fill-first` for `soonest-reset` to order accounts by reset time, or for `weighted-round-robin` with `weight` fields to split requests by plan size.
