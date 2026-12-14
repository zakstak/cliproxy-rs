# Claude plan source evidence

Source evidence for the Claude plan fields that `crates/cliproxy-internal/src/providers/oauth.rs`
keeps (`PLAN_KEYS`) and the v8 Management API lists (#257). The provider-first
compatibility policy in [AGENTS.md](../../../../../../AGENTS.md) applies.

## Provenance

| Item | Value |
| --- | --- |
| Client | `claude` 2.1.337 (Claude Code), native binary installed on the reading host |
| Binary SHA-256 | `e102f5752019657477a0f39f9c8eed2bab7bf99e6adbbe4be10f939a8990e282` |
| Date | Read 2026-12-10 |
| Method | Static reading of the JavaScript bundled in the binary. The client was not run for this record, and no OAuth or profile request was sent |
| Credentials | None |

## Bundled source

Excerpts, minified names kept:

```js
// The plan names Claude Code derives from organization_type; others map to null.
var USs = new Map([["claude_max","max"],["claude_pro","pro"],["claude_enterprise","enterprise"],["claude_team","team"]]);
function W_t(e) { return (e !== void 0 ? USs.get(e) : void 0) ?? null }

// WC/Eur/yPe: GET `${BASE_API_URL}/api/oauth/profile` with the access token.
// Dvo: the plan of a login or refresh, read from that profile only.
async function Dvo(e) { let o = await Eur(e), s = o?.profile, h = {
  subscriptionType: W_t(s?.organization?.organization_type),
  rateLimitTier: s?.organization?.rate_limit_tier ?? null, ... } }

// Login: the plan comes from Dvo (the profile); the token response gives identity only.
let p = r?.skipProfileFetch ? null : await Dvo(h.access_token);
formatTokens(h, { subscriptionType: p?.subscriptionType ?? null, rateLimitTier: p?.rateLimitTier ?? null, ... })
formatTokens(e, ...) { ... tokenAccount: e.account ? { uuid: e.account.uuid,
  emailAddress: e.account.email_address, organizationUuid: e.organization?.uuid,
  organizationName: e.organization?.name, ... } : void 0 }

// Refresh: a failed profile read (le undefined) keeps the stored tier.
rateLimitTier: le?.rateLimitTier ?? Se?.rateLimitTier ?? null

// The upgrade prompt compares both fields.
p = t?.organization?.organization_type === "claude_max" && t?.organization?.rate_limit_tier === "default_claude_max_20x"
```

## Reading

- The plan is `organization.organization_type` (for example `claude_max`, `claude_pro`,
  `claude_team`, `claude_enterprise`) and `organization.rate_limit_tier` (for example
  `default_claude_max_20x`) of the OAuth profile response.
- Claude Code reads them from the profile after a login and after a refresh. It reads
  only `account` and the organization's `uuid` and `name` from the token response.
- When the profile read fails, a refresh keeps the stored plan.
- The bundle also reads `seat_tier`, `billing_type`, `has_extra_usage_enabled` and
  onboarding and trial fields from the same object. These describe billing and product
  state rather than the plan.

## What cliproxy-rs adopts

- `organization_type` and `rate_limit_tier` from a successful profile read, under those
  names at the top level of the credential file, where Go v8.1.19 (`e9b7e9ac`) stores them.
  Each value is trimmed and kept only if it is an identifier of at most 64 ASCII letters,
  digits, `_`, `-` or `.`.
- A failed or skipped profile read (a refresh whose profile call fails, an identity
  preparation answered 403, a setup token) keeps the saved plan.
- The v8 credential listing shows both fields for Claude credentials when they hold such
  an identifier.

## What cliproxy-rs does not adopt

- The token response as a plan source. Go v8.1.19 reads `organization.organization_type`
  and `organization.rate_limit_tier` from it when the profile read fails. Claude Code does
  not, and no reading here shows Anthropic sending them there.
- Keeping the previous tier when a successful profile read omits it. Claude Code's
  `le?.rateLimitTier ?? Se?.rateLimitTier` falls back to the stored tier even then, which
  can pair a new plan with the old plan's tier. A successful profile read decides both
  fields, as in Go v8.1.19.
- The other organization fields (`seat_tier`, `billing_type`, `has_extra_usage_enabled`,
  trial and onboarding state). The issue asks for the plan only.
- Claude Code's derived plan names (`max`, `pro`). The files and the API keep the
  upstream identifiers, as Go does; the dashboard derives a label from them.
