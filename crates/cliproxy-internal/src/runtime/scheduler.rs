//! Credential routing policy. Config parsing remains owned by config; integration
//! publishes this policy through Runtime::publish_policy.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::credential::Credential;
#[cfg(test)]
use crate::execution::FailureScope;
use crate::execution::{ExecError, RenewalRejection};
use crate::text::GoStr;
use serde::Deserialize;
use serde_json::Value;

use crate::runtime::{Outcome, Selection};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    #[default]
    RoundRobin,
    FillFirst,
    WeightedRoundRobin,
    /// cliproxy-rs addition (`soonest-reset`, alias `reset-first`) and the default for
    /// an unset strategy: spend the account whose weekly window resets soonest first,
    /// until it cools or a usage window runs out, then the next soonest. Go has no such
    /// strategy and reads it, like an unset one, as round-robin.
    SoonestReset,
}

/// What `soonest-reset` knows about a credential's usage windows, from its latest
/// passive quota observation (Claude `anthropic-ratelimit-unified-*`, Codex
/// `x-codex-*`). The default is "nothing known".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Windows {
    /// When the long (weekly) window resets, while that is still ahead.
    pub weekly_reset: Option<SystemTime>,
    /// The long window's reset once it has passed: the window rolled over, so what was
    /// learned about it is stale and the credential may be probed again. Only a reset
    /// upstream stated (an absolute time, or a delay above zero) identifies a rollover;
    /// a zero delay would make every answer's observation time a new one.
    pub rolled_over: Option<Rollover>,
    /// A window (Claude 5-hour or 7-day, Codex primary or secondary) is used up and has
    /// not reset yet: upstream would refuse until it does.
    pub exhausted: bool,
}

/// Which window a rollover belongs to. Probe markers are kept per window, so a
/// rollover of one window is never compared with a probe made for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowId {
    Claude7d,
    Claude5h,
    CodexPrimary,
    CodexSecondary,
}

/// A long window that rolled over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rollover {
    pub window: WindowId,
    /// The stated reset that passed.
    pub at: SystemTime,
    /// How far apart two rollovers of this window must be to count as different ones:
    /// half its length (five hours when unknown), which absorbs the rounding of
    /// relative resets around a boundary.
    pub gap: Duration,
}

/// How long a used-up window without a usable reset or length is assumed to hold.
const FALLBACK_WINDOW: Duration = Duration::from_secs(5 * 3600);

/// One usage window read from quota signals; each part may be missing.
#[derive(Debug, Clone, Copy)]
struct Window {
    id: WindowId,
    used_up: bool,
    reset: Option<SystemTime>,
    /// `reset` when it can identify a rollover (not synthesized from a zero delay).
    stated_reset: Option<SystemTime>,
    /// The window length, when one was reported and can be represented.
    length: Option<Duration>,
}

impl Window {
    /// Until when a used-up window holds: its reset, else its length (or five hours)
    /// after the observation. `None` when it is not used up.
    fn exhausted_until(&self, observed_at: SystemTime) -> Option<SystemTime> {
        if !self.used_up {
            return None;
        }
        self.reset.or_else(|| {
            self.length
                .and_then(|l| observed_at.checked_add(l))
                .or_else(|| observed_at.checked_add(FALLBACK_WINDOW))
        })
    }
}

/// A window length in minutes, when positive and representable as a deadline from
/// `observed_at`; otherwise the missing-length policy applies.
fn window_length(minutes: f64, observed_at: SystemTime) -> Option<Duration> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return None;
    }
    let length = Duration::try_from_secs_f64(minutes * 60.0).ok()?;
    observed_at.checked_add(length).map(|_| length)
}

/// A reset signal: epoch seconds (fractions allowed) or an RFC 3339 time.
fn reset_time(raw: &str) -> Option<SystemTime> {
    let raw = raw.trim();
    if let Ok(seconds) = raw.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.0)
            .then(|| Duration::try_from_secs_f64(seconds).ok())
            .flatten()
            .and_then(|d| SystemTime::UNIX_EPOCH.checked_add(d));
    }
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(SystemTime::from)
}

impl Windows {
    /// Reads a snapshot's `signals` (header name to value), observed at `observed_at`,
    /// for `provider` (`claude` or `codex`; anything else knows nothing).
    pub fn observed(
        provider: &str,
        signals: &std::collections::BTreeMap<String, String>,
        observed_at: SystemTime,
        now: SystemTime,
    ) -> Self {
        let get = |name: &str| {
            signals
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim())
        };
        let number = |name: &str| get(name).and_then(|v| v.parse::<f64>().ok()).filter(|n| n.is_finite());
        let codex = provider.trim().eq_ignore_ascii_case("codex");
        let (long, short) = match provider.trim().to_ascii_lowercase().as_str() {
            "claude" => {
                let window = |id: WindowId, label: &str, minutes: f64| Window {
                    id,
                    used_up: get(&format!("anthropic-ratelimit-unified-{label}-status"))
                        .is_some_and(|s| s.eq_ignore_ascii_case("rejected"))
                        || number(&format!("anthropic-ratelimit-unified-{label}-utilization"))
                            .is_some_and(|u| u >= 1.0),
                    reset: get(&format!("anthropic-ratelimit-unified-{label}-reset")).and_then(reset_time),
                    stated_reset: get(&format!("anthropic-ratelimit-unified-{label}-reset")).and_then(reset_time),
                    length: window_length(minutes, observed_at),
                };
                (
                    Some(window(WindowId::Claude7d, "7d", 7.0 * 24.0 * 60.0)),
                    Some(window(WindowId::Claude5h, "5h", 300.0)),
                )
            }
            "codex" => {
                // Usage, reset and length are read independently; a window exists when
                // any of them was reported.
                let window = |id: WindowId, label: &str| {
                    let p = format!("x-codex-{label}-");
                    let used = number(&format!("{p}used-percent"));
                    let absolute = get(&format!("{p}reset-at")).and_then(reset_time);
                    let after = number(&format!("{p}reset-after-seconds")).filter(|s| *s >= 0.0);
                    let relative = after.and_then(|a| observed_at.checked_add(Duration::try_from_secs_f64(a).ok()?));
                    let reset = absolute.or(relative);
                    // A zero delay still ends an exhausted window now, but its time is
                    // just the observation's, so it names no rollover.
                    let stated_reset = absolute.or(relative.filter(|_| after.is_some_and(|a| a > 0.0)));
                    let length = number(&format!("{p}window-minutes")).and_then(|m| window_length(m, observed_at));
                    (used.is_some() || reset.is_some() || length.is_some()).then_some(Window {
                        id,
                        used_up: used.is_some_and(|u| u >= 100.0),
                        reset,
                        stated_reset,
                        length,
                    })
                };
                let day = Duration::from_secs(24 * 3600);
                match (
                    window(WindowId::CodexPrimary, "primary"),
                    window(WindowId::CodexSecondary, "secondary"),
                ) {
                    // The longer window is the weekly one, whichever header carries it;
                    // without lengths, secondary is weekly.
                    (Some(p), Some(s)) if p.length.unwrap_or(Duration::ZERO) > s.length.unwrap_or(Duration::MAX) => {
                        (Some(p), Some(s))
                    }
                    (Some(p), Some(s)) => (Some(s), Some(p)),
                    (Some(p), None) if p.length.is_some_and(|l| l >= day) => (Some(p), None),
                    (None, Some(s)) if s.length.is_none_or(|l| l >= day) => (Some(s), None),
                    (only, None) | (None, only) => (None, only),
                }
            }
            _ => (None, None),
        };
        let windows = [long, short];
        let until = windows
            .iter()
            .flatten()
            .filter_map(|w| w.exhausted_until(observed_at))
            .max();
        // `X-Codex-Limit-Reached` lasts as long as the used-up windows do; when none is
        // used up, until the soonest reset any window reports; with no reset at all,
        // five hours from the observation.
        let flag_until = (codex && get("x-codex-limit-reached").is_some_and(|v| v.eq_ignore_ascii_case("true")))
            .then(|| {
                until
                    .or_else(|| windows.iter().flatten().filter_map(|w| w.reset).min())
                    .or_else(|| observed_at.checked_add(FALLBACK_WINDOW))
            })
            .flatten();
        let long_reset = long.and_then(|w| w.reset);
        Self {
            weekly_reset: long_reset.filter(|r| *r > now),
            rolled_over: long.and_then(|w| {
                let at = w.stated_reset.filter(|r| *r <= now)?;
                Some(Rollover {
                    window: w.id,
                    at,
                    gap: w.length.unwrap_or(FALLBACK_WINDOW) / 2,
                })
            }),
            exhausted: until.max(flag_until).is_some_and(|u| u > now),
        }
    }

    /// `soonest-reset` order. Usable accounts come before used-up ones. Among them, an
    /// account without a known reset that has not been probed since its long window
    /// last rolled over gets one probe request, then known resets go earliest first,
    /// then accounts whose probe taught nothing.
    fn order(&self, probed: bool) -> (bool, u8, Option<SystemTime>) {
        let class = match (self.weekly_reset, probed) {
            (Some(_), _) => 1,
            (None, false) => 0,
            (None, true) => 2,
        };
        (self.exhausted, class, self.weekly_reset)
    }
}

/// A credential's `soonest-reset` probes: present once its probe for an unknown reset
/// was spent, with the last rollover probed for, per window.
type Probes = HashMap<WindowId, SystemTime>;

/// Whether a credential was already probed for what it reports now. A probe holds
/// until its long window rolls over after it: a reset of that same window that passed
/// and is more than the window's gap later than the rollover last probed for it.
fn probed(record: Option<&Probes>, rolled_over: Option<Rollover>) -> bool {
    match (record, rolled_over) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(markers), Some(r)) => markers
            .get(&r.window)
            .is_some_and(|at| at.checked_add(r.gap).is_none_or(|limit| r.at <= limit)),
    }
}

/// A credential's [`Windows`] for one pick.
pub type Ranks<'a> = dyn Fn(&Credential) -> Windows + 'a;

#[derive(Debug, Clone)]
pub struct Policy {
    pub strategy: Strategy,
    /// routing.retry.request-retry: int, default 0 (additional rounds).
    pub request_retry: usize,
    /// routing.retry.max-retry-credentials: int, default 0 (unlimited per round).
    pub max_retry_credentials: usize,
    /// routing.retry.max-retry-interval: int seconds, default 0 (no positive waits).
    pub max_retry_interval: Duration,
    /// routing.cooldown.disable-cooling: bool, default false.
    pub disable_cooling: bool,
    /// routing.cooldown.transient-error-cooldown-seconds: int, 0 = 60s, negative disables.
    pub transient_error_cooldown_seconds: i64,
    /// routing.session-affinity: bool, default false.
    pub session_affinity: bool,
    /// routing.session-affinity-ttl: duration string, default 1h.
    pub session_affinity_ttl: Duration,
    pub session_affinity_subagents: bool,
    /// routing.session-affinity-rebind-on and routing.session-affinity-rebind-on-models
    /// (with affinity on): which bound sessions never move ([`Rebind::never`]). Default
    /// [`Rebind::Any`].
    pub session_affinity_rebind: Rebind,
    /// routing.cooldown.save-cooldown-status: persist cooldowns as `.cds` files in
    /// `auth-dir` (cooldown_store.rs), never in credential files.
    pub save_cooldown_status: bool,
    /// routing.cooldown.max-trusted-cooldown (cliproxy-rs only): the first bound on a
    /// quota reset an upstream states ([`trusted`]); zero trusts every reset, as Go does.
    pub max_trusted_cooldown: Duration,
    /// routing.force-model-prefix: bool, default false.
    pub force_model_prefix: bool,
    /// OAuth-only `oauth.request-scoped-errors` channels; API keys must not inherit these.
    pub oauth_request_scoped_errors: HashMap<String, Vec<ErrorRule>>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            strategy: Strategy::RoundRobin,
            request_retry: 0,
            max_retry_credentials: 0,
            max_retry_interval: Duration::ZERO,
            disable_cooling: false,
            transient_error_cooldown_seconds: 0,
            session_affinity: false,
            session_affinity_ttl: Duration::from_secs(3600),
            session_affinity_subagents: true,
            session_affinity_rebind: Rebind::Any,
            save_cooldown_status: false,
            max_trusted_cooldown: DEFAULT_TRUSTED_COOLDOWN,
            force_model_prefix: false,
            oauth_request_scoped_errors: HashMap::new(),
        }
    }
}

/// Raw config values, independent of the config stream's RoutingConfig type.
#[derive(Default)]
pub struct RawRouting<'a> {
    pub strategy: &'a str,
    pub force_model_prefix: bool,
    pub session_affinity: bool,
    pub session_affinity_ttl: &'a str,
    pub session_affinity_subagents: Option<bool>,
    pub session_affinity_rebind_on: &'a str,
    pub session_affinity_rebind_on_models: &'a [String],
    pub request_retry: i64,
    pub max_retry_credentials: i64,
    pub max_retry_interval: i64,
    pub disable_cooling: bool,
    pub save_cooldown_status: bool,
    pub transient_error_cooldown_seconds: i64,
    pub max_trusted_cooldown: &'a str,
}

// ponytail: OAuth-provider disable-cooling and request-scoped-error maps stay empty until
// the config stream synthesizes provider overrides; per-credential metadata still applies.
impl From<&crate::config::RoutingConfig> for Policy {
    fn from(r: &crate::config::RoutingConfig) -> Self {
        normalize(RawRouting {
            strategy: &r.strategy,
            force_model_prefix: r.force_model_prefix,
            session_affinity: r.session_affinity,
            session_affinity_ttl: &r.session_affinity_ttl,
            session_affinity_subagents: r.session_affinity_subagents,
            session_affinity_rebind_on: &r.session_affinity_rebind_on,
            session_affinity_rebind_on_models: &r.session_affinity_rebind_on_models,
            request_retry: r.retry.request_retry,
            max_retry_credentials: r.retry.max_retry_credentials,
            max_retry_interval: r.retry.max_retry_interval,
            disable_cooling: r.cooldown.disable_cooling,
            save_cooldown_status: r.cooldown.save_cooldown_status,
            transient_error_cooldown_seconds: r.cooldown.transient_error_cooldown_seconds,
            max_trusted_cooldown: &r.cooldown.max_trusted_cooldown,
        })
    }
}

pub fn normalize(raw: RawRouting<'_>) -> Policy {
    let ttl = crate::config::parse_duration(raw.session_affinity_ttl.trim())
        .filter(|d| *d > 0)
        .map(|n| Duration::from_nanos(n as u64).max(Duration::from_secs(1)))
        .unwrap_or(Duration::from_secs(3600));
    Policy {
        strategy: match raw.strategy.trim().to_ascii_lowercase().as_str() {
            "weighted-round-robin" | "weightedroundrobin" | "wrr" => Strategy::WeightedRoundRobin,
            "fill-first" | "fillfirst" | "ff" => Strategy::FillFirst,
            // An unset strategy is reset first; Go reads it as round-robin.
            "" | "soonest-reset" | "soonestreset" | "reset-first" | "resetfirst" => Strategy::SoonestReset,
            _ => Strategy::RoundRobin,
        },
        force_model_prefix: raw.force_model_prefix,
        session_affinity: raw.session_affinity,
        session_affinity_ttl: ttl,
        session_affinity_subagents: !raw.session_affinity || raw.session_affinity_subagents.unwrap_or(true),
        session_affinity_rebind: if !raw.session_affinity {
            Rebind::Any
        } else if never_rebind(raw.session_affinity_rebind_on) {
            Rebind::Never
        } else {
            Rebind::models(raw.session_affinity_rebind_on_models)
        },
        request_retry: raw.request_retry.max(0) as usize,
        max_retry_credentials: raw.max_retry_credentials.max(0) as usize,
        max_retry_interval: Duration::from_secs(raw.max_retry_interval.max(0) as u64),
        disable_cooling: raw.disable_cooling,
        save_cooldown_status: raw.save_cooldown_status,
        transient_error_cooldown_seconds: raw.transient_error_cooldown_seconds,
        max_trusted_cooldown: trusted_cooldown(raw.max_trusted_cooldown),
        ..Policy::default()
    }
}

const DEFAULT_TRUSTED_COOLDOWN: Duration = Duration::from_secs(3600);

/// Which bound sessions never move to another credential (#97, #255). A session that
/// never moves stays on its credential: while that one cannot serve, the session's
/// requests fail ([`NoPick::Bound`]) instead of moving, and failures, removals and
/// cooldown resets keep the binding. Bindings still end when they expire or the routing
/// policy changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Rebind {
    /// `session-affinity-rebind-on: any` (Go's default): every bound session moves.
    #[default]
    Any,
    /// `session-affinity-rebind-on: never`: no bound session moves.
    Never,
    /// `session-affinity-rebind-on-models` under `any`: sessions of these route models
    /// never move; the others do. Keys are [`rebind_model_key`]s; never empty.
    Models(std::sync::Arc<std::collections::BTreeSet<String>>),
}

impl Rebind {
    /// `session-affinity-rebind-on-models` under the global `any`: the listed models,
    /// or [`Rebind::Any`] when none is named.
    fn models(raw: &[String]) -> Self {
        let keys: std::collections::BTreeSet<String> = raw
            .iter()
            .map(|m| rebind_model_key(m))
            .filter(|k| !k.is_empty())
            .collect();
        if keys.is_empty() {
            Rebind::Any
        } else {
            Rebind::Models(std::sync::Arc::new(keys))
        }
    }

    /// The setting that keeps a refused session on its credential.
    pub fn rule(&self) -> NeverRule {
        match self {
            Rebind::Models(_) => NeverRule::Model,
            Rebind::Any | Rebind::Never => NeverRule::Global,
        }
    }

    /// Whether a session bound on route model `model` stays on its credential.
    pub fn never(&self, model: &str) -> bool {
        self.never_canonical(canonical_model(model))
    }

    /// [`Self::never`] for a model already without its thinking suffix, as bindings keep
    /// it: stripping again would cut a name that ends in parentheses.
    fn never_canonical(&self, canonical: &str) -> bool {
        match self {
            Rebind::Any => false,
            Rebind::Never => true,
            Rebind::Models(keys) => keys.contains(&canonical.to_ascii_lowercase()),
        }
    }
}

/// Which setting kept a session on its unavailable credential ([`NoPick::Bound`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeverRule {
    /// `session-affinity-rebind-on: never`.
    Global,
    /// The route model is listed in `session-affinity-rebind-on-models`.
    Model,
}

/// The key `session-affinity-rebind-on-models` matches route models by: without a
/// thinking suffix (`model(high)` is `model`) and ASCII case-insensitive, since model
/// IDs are protocol tokens. A provider prefix or an alias is part of the route model and
/// is not resolved: list the name clients request.
pub fn rebind_model_key(model: &str) -> String {
    canonical_model(model).to_ascii_lowercase()
}

/// `session-affinity-rebind-on`: `never` keeps bound sessions; empty and `any` move them.
/// Go's `quota` mode is not implemented and, like any other value, reads as `any`, with
/// a warning (Go reads unknown values as `any` silently).
fn never_rebind(raw: &str) -> bool {
    let mode = raw.trim().go_lower();
    match mode.as_str() {
        "never" => true,
        "" | "any" => false,
        _ => {
            static WARNED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
            let mut last = WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *last != mode {
                mode.clone_into(&mut last);
                tracing::warn!(
                    "routing.session-affinity-rebind-on {raw:?} is not supported; using \"any\" \
                     (supported: \"any\", \"never\")"
                );
            }
            false
        }
    }
}

/// `max-trusted-cooldown`: a Go duration (`"90m"`) or a bare number of seconds. Empty
/// means the one-hour default and zero or negative turns the bound off; a positive value
/// is at least Go's 10 s quota floor. An unreadable value (`"1d"`, `false`, `"1.5"`)
/// keeps the default and is logged once per value.
fn trusted_cooldown(raw: &str) -> Duration {
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_TRUSTED_COOLDOWN;
    }
    let nanos = match raw.parse::<i64>() {
        Ok(seconds) => seconds.saturating_mul(1_000_000_000),
        Err(_) => match crate::config::parse_duration(raw) {
            Some(nanos) => nanos,
            None => {
                static WARNED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
                let mut last = WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *last != raw {
                    raw.clone_into(&mut last);
                    tracing::warn!(
                        "routing.cooldown.max-trusted-cooldown {raw:?} is not a duration (\"90m\") or a \
                         number of seconds; using 1h"
                    );
                }
                return DEFAULT_TRUSTED_COOLDOWN;
            }
        },
    };
    match nanos {
        ..=0 => Duration::ZERO,
        n => Duration::from_nanos(n as u64).max(Duration::from_secs(10)),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ErrorRule {
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub r#match: Vec<String>,
    #[serde(default, rename = "match-regexr")]
    pub match_regex: Vec<String>,
    #[serde(default)]
    pub action: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ErrorAction {
    /// A configured request-scoped rule decided this outcome.
    pub matched: bool,
    pub stop: bool,
    pub cooldown: bool,
    pub force_cooldown: bool,
}

fn metadata<'a>(c: &'a Credential, key: &str) -> Option<&'a Value> {
    // Canonical presence wins even for false, zero and null.
    c.metadata
        .get(key)
        .or_else(|| c.metadata.get(key.replace('_', "-").as_str()))
}

fn integer(c: &Credential, key: &str) -> Option<i64> {
    c.attributes
        .get(key)
        .filter(|_| key == "priority")
        .and_then(|s| s.trim().parse().ok())
        .or_else(|| {
            [key.to_owned(), key.replace('_', "-")].iter().find_map(|key| {
                let v = c.metadata.get(key)?;
                v.as_i64()
                    .or_else(|| v.as_str()?.trim().parse().ok())
                    .or_else(|| v.as_f64().map(|n| n as i64))
            })
        })
}

fn boolean(c: &Credential, key: &str) -> Option<bool> {
    let parse = |s: &str| match s.trim() {
        "true" | "True" | "TRUE" | "1" | "t" | "T" => Some(true),
        "false" | "False" | "FALSE" | "0" | "f" | "F" => Some(false),
        _ => None,
    };
    [key.to_owned(), key.replace('_', "-")].iter().find_map(|key| {
        let v = c.metadata.get(key)?;
        v.as_bool()
            .or_else(|| parse(v.as_str()?))
            .or_else(|| v.as_f64().map(|n| n != 0.0))
    })
}

fn oauth(c: &Credential) -> bool {
    c.str("api_key").is_none() && !c.attributes.contains_key("api_key")
}

impl Policy {
    pub fn retry_limit(&self, c: &Credential) -> usize {
        integer(c, "request_retry")
            .filter(|n| *n >= 0)
            .map(|n| n as usize)
            .unwrap_or(self.request_retry)
    }

    /// Go `quotaCooldownDisabledForAuthWithConfig`: the credential's `disable_cooling`
    /// metadata, then global (Go's OpenAI-compatibility entry override went with that
    /// provider, issue #49).
    pub(crate) fn cooling_disabled(&self, c: &Credential) -> bool {
        boolean(c, "disable_cooling").unwrap_or(self.disable_cooling)
    }

    pub fn error_action(&self, c: &Credential, error: &ExecError) -> ErrorAction {
        let file_rules: Option<Vec<ErrorRule>> =
            metadata(c, "request_scoped_errors").and_then(|v| serde_json::from_value(v.clone()).ok());
        let rules = file_rules.as_ref().filter(|r| !r.is_empty()).or_else(|| {
            oauth(c)
                .then(|| self.oauth_request_scoped_errors.get(&c.provider.trim().go_lower()))
                .flatten()
        });
        if let Some(rules) = rules {
            let body = crate::runtime::classify::rule_text(error);
            let status = i64::from(crate::runtime::classify::go_status(error));
            for rule in rules {
                if rule.status <= 0 || rule.status != status {
                    continue;
                }
                let matches = rule.r#match.iter().any(|s| !s.is_empty() && body.contains(s))
                    || rule
                        .match_regex
                        .iter()
                        .any(|s| !s.is_empty() && regex::Regex::new(s).is_ok_and(|re| re.is_match(&body)));
                if !matches {
                    continue;
                }
                let (stop, cooldown) = match rule.action.trim().to_ascii_lowercase().as_str() {
                    "stop" => (true, false),
                    "stop-and-cooldown" => (true, true),
                    "continue" => (false, false),
                    "continue-and-cooldown" => (false, true),
                    _ => continue,
                };
                return ErrorAction {
                    matched: true,
                    stop,
                    cooldown,
                    force_cooldown: cooldown,
                };
            }
        }
        let request = crate::runtime::classify::is_request_invalid(error);
        ErrorAction {
            matched: false,
            stop: request,
            cooldown: !crate::runtime::classify::skips_cooldown(error),
            force_cooldown: false,
        }
    }
}

/// Go `isCredentialRetryRoundStatus`.
pub fn retry_status(status: u16) -> bool {
    matches!(status, 403 | 408 | 429 | 500 | 502 | 503 | 504)
}

fn weight(c: &Credential) -> i64 {
    let value = if let Some(s) = c.attributes.get("weight").filter(|s| !s.trim().is_empty()) {
        s.trim().parse::<i64>().ok()
    } else if let Some(v) = metadata(c, "weight") {
        v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()).or_else(|| {
            let n = v.as_f64()?;
            (n.fract() == 0.0 && n <= 1_000_000.0).then_some(n as i64)
        })
    } else {
        Some(1)
    };
    value.filter(|n| *n <= 1_000_000).unwrap_or(0).max(0)
}

pub use crate::catalog::dynamic::canonical_model;

#[derive(Default)]
struct Rotation {
    last: String,
    weights: HashMap<String, i64>,
    current: HashMap<String, i64>,
}

pub(crate) struct Cooldown {
    pub deadline: Instant,
    pub level: u32,
    pub status: u16,
    /// Quota-style cooldown (429 or Cloudflare): reported as a model cooldown.
    pub quota: bool,
    /// The failure that set it (Go `ModelState.LastError`), for error summaries.
    pub error: String,
    /// When it was set (Go `ModelState.UpdatedAt`), for `save-cooldown-status`.
    pub since: SystemTime,
    /// A model quota inherited from a credential-wide quota (Go reason
    /// `credential_quota` on sibling model states).
    pub credential: bool,
    /// Bounded trust of a stated quota reset (cliproxy-rs only); `level` stays Go's.
    pub trust: Trust,
    /// What the quota is when `quota` is set: the status that set it and its reason as
    /// `records` names it (a Cloudflare challenge can answer 429).
    pub quota_kind: Option<QuotaKind>,
    /// A live quota block (its end and kind) that this non-quota failure answered: Go
    /// keeps `ModelState.Quota` when it records a 401, and a recovery that clears the 401
    /// keeps the block. Not saved: a record saved meanwhile is the failure's alone, and
    /// a restore keeps a live block from the entry it merges with.
    pub quota_under: Option<(Instant, QuotaKind)>,
    /// The dispatch watermark when a failure last recorded this entry (Go
    /// `cooldownRecordedSeq`): a success from a dispatch at or before it predates the
    /// failure and leaves a live cooldown alone. Zero after a restart, as in Go.
    pub recorded: u64,
    /// The deadline whose end [`Scheduler::note_ended`] has noted.
    pub ended: Option<Instant>,
    /// The rejected Anthropic unified quota headers of the Claude 429 that set this
    /// quota cooldown's deadline (Go v8.0.67 `cooldownSignals`, cb70eacf), shown on local
    /// cooldown 429s and saved with the cooldown; empty for every other cause, and
    /// dropped when another failure takes the deadline over.
    pub signals: std::collections::BTreeMap<String, String>,
    /// [`evidence_account`] of the account those signals came from: evidence answers
    /// only while the same account holds the credential ID.
    pub signals_account: String,
    /// The exact deadline a request-scoped `*-and-cooldown` rule forced (Go v8.0.67
    /// `forceCooldownUntil`, 9d7d012b). It outlives `disable-cooling`, reloads and
    /// restarts, and an ordinary failure that extends the cooldown never inflates it.
    pub force_until: Option<Instant>,
}

/// The account a credential's quota evidence belongs to, as a one-way fingerprint (no
/// identifier or key is kept): a Claude OAuth login's `account_uuid`, else its API key.
/// Empty when neither is known, and then no evidence is kept. A token refresh keeps the
/// account, so its evidence stays; a different account under the same file name does
/// not inherit it.
pub(crate) fn evidence_account(c: &Credential) -> String {
    use sha2::{Digest, Sha256};
    let value = |key: &str| {
        c.attributes
            .get(key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| c.str(key).map(str::trim).filter(|s| !s.is_empty()))
    };
    let identity = match (value("account_uuid"), value("api_key")) {
        (Some(account), _) => format!("account_uuid\0{account}"),
        (None, Some(key)) => format!("api_key\0{key}"),
        (None, None) => return String::new(),
    };
    let digest = Sha256::digest(format!("cliproxy-rs claude quota evidence\0{identity}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QuotaKind {
    pub status: u16,
    pub reason: &'static str,
}

impl Cooldown {
    /// Reduces this cooldown to exactly its live forced portion (Go
    /// `clearDisabledCooldownStateForAuth`): the forced deadline, without the ordinary
    /// quota window, bounded trust and evidence that belonged to ordinary answers. A live
    /// probe reservation stays with its generation, so its own lease still answers it
    /// and an older one cannot. False when nothing forced is live.
    fn keep_forced_portion(&mut self, now: Instant) -> bool {
        let Some(force) = self.force_until.filter(|f| *f > now) else {
            return false;
        };
        self.deadline = force;
        let reservation = self.trust.probe.filter(|p| *p > now);
        self.trust = Trust {
            generation: if reservation.is_some() {
                self.trust.generation
            } else {
                0
            },
            probe: reservation,
            ..Trust::default()
        };
        self.quota = false;
        self.quota_kind = None;
        self.quota_under = None;
        self.signals.clear();
        self.signals_account.clear();
        true
    }

    /// The live forced deadline, which no ordinary answer may undercut.
    fn live_force(&self, now: Instant) -> Option<Instant> {
        self.force_until.filter(|f| *f > now)
    }

    /// The live quota block this entry is or carries.
    fn quota_block(&self, now: Instant) -> Option<(Instant, QuotaKind)> {
        let block = if self.quota {
            self.quota_kind.map(|k| (self.deadline, k))
        } else {
            self.quota_under
        };
        block.filter(|(end, _)| *end > now || self.trust.stated.is_some_and(|r| r > now))
    }
}

/// Bounded trust of one cooldown (`max-trusted-cooldown`, docs/DIFFERENCES-FROM-GO.md).
/// Costs nothing until a stated reset is cut: then one comparison per 429 and, per
/// recorded result, a probe check on the two keys the result touches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Trust {
    /// Exponent of the latest bounded window, which lasted `cap << window`. Kept after
    /// the window ends, so the next cut window doubles; a success clears it.
    pub window: Option<u32>,
    /// The scheduler's generation when this bounded window opened or its probe was
    /// reserved ([`Scheduler::reserve_probe`]). A lease picked before it holds an older
    /// answer, which neither ends the window nor frees the reservation. Cost: four
    /// bytes here and on each lease, one comparison per key a result touches.
    pub generation: u32,
    /// The deadline is the bound's: a concurrent 429 inside it keeps it.
    pub bounded: bool,
    /// A probe the upstream accepted (a stream started) answered this ended bounded
    /// window: it no longer reserves probes, but keeps its generation, so an older
    /// lease's late answer still cannot replace it. Fits in existing padding.
    pub accepted: bool,
    /// The upstream's stated reset behind a bounded deadline (Go's recovery time).
    pub stated: Option<Instant>,
    /// An unanswered probe request holds the ended window until this instant.
    pub probe: Option<Instant>,
}

impl Trust {
    /// The window's probe was accepted ([`Scheduler::accept_probe_picked`]).
    fn accept(&mut self) {
        self.bounded = false;
        self.accepted = true;
        self.probe = None;
    }
}

/// Longest a probe reserves an ended bounded window. A 429 arrives within seconds; a
/// probe still unanswered after this is being served, and its result clears it anyway.
const PROBE_HOLD: Duration = Duration::from_secs(30);
/// Largest trust exponent: `cap << 20` is over a century for any cap of 1 h or more.
const MAX_TRUST_WINDOW: u32 = 20;

impl Cooldown {
    /// When this entry stops blocking picks: its deadline, or an unanswered probe.
    fn until(&self, now: Instant) -> Option<Instant> {
        let live = (self.deadline > now).then_some(self.deadline);
        live.max(self.trust.probe.filter(|p| *p > now))
    }

    /// A bounded window (still armed, or answered by an accepted probe) that opened, or
    /// had its probe reserved, after the lease picked at generation `picked`: that
    /// lease's answer does not answer it.
    fn newer_than(&self, picked: u32) -> bool {
        // Serial-number order, so the wrapping counter compares right while a lease is
        // fewer than 2^31 generations old. A probe reservation counts by itself: one
        // carried over a merge or a forced reduction keeps its gate without the bounded
        // window it was reserved on (#95). Before, a reservation implied `bounded`.
        (self.trust.bounded || self.trust.accepted || self.trust.probe.is_some())
            && (self.trust.generation.wrapping_sub(picked) as i32) > 0
    }
}

#[derive(Default)]
pub(crate) struct Scheduler {
    rotations: HashMap<(String, String), Rotation>,
    /// Mixed-provider round-robin cursors (Go `mixedCursors`).
    cursors: HashMap<(String, String), usize>,
    pub(crate) cooldowns: HashMap<(String, String), Cooldown>,
    /// Session affinity bindings (Go `SessionAffinitySelector.cache`).
    affinity: crate::runtime::affinity::Cache,
    /// Bindings of requests without an explicit session (Go
    /// `SessionAffinitySelector.matcher`).
    lcp: crate::gateway::lcp::Matcher,
    /// `soonest-reset` probes by credential, reserved when the probe request is picked
    /// (under the scheduler lock, so concurrent picks never probe twice). See [`probed`].
    probes: HashMap<String, Probes>,
    /// The live policy turned session affinity off: results of leases picked while it
    /// was on no longer bind anything (Go's replacement selector has no affinity).
    affinity_off: bool,
    /// The live rebind policy ([`Policy::session_affinity_rebind`]): removing a credential
    /// or resetting its cooldowns keeps its bindings of models that never move.
    rebind: Rebind,
    /// Bounded windows opened, probes reserved and key migrations; each lease carries
    /// the value at its pick ([`Trust::generation`]).
    generation: u32,
    /// Where model-key migrations moved each credential's cooldowns (#95): `(credential,
    /// from)` to its moves, oldest first. A lease picked before a move answers the key
    /// its cooldown moved to ([`Self::result_key`]), whatever aliases were published
    /// since. Kept for the credential revision it moved under; dropped with that revision,
    /// the credential, or after 2^30 generations.
    moved: HashMap<(String, String), Vec<Moved>>,
    /// Upstream dispatches so far (Go `Manager.executionSeq`): each dispatch takes the
    /// next value ([`Self::dispatch`]); a recorded failure stamps the current one.
    dispatched: u64,
    /// The newest dispatch each credential's last reset or recovery answers, by model;
    /// `None` is the whole credential (a reset, or an ended credential-wide cooldown). A
    /// failure dispatched at or before it cools nothing ([`Self::recovered_since`]).
    /// Dropped with the credential.
    recovered: HashMap<(String, Option<String>), u64>,
    /// Credentials whose refresh after an upstream 401 failed with `invalid_grant`
    /// while the refused tokens were still current, as they were then (Go
    /// `hasUnauthorizedAuthFailure` from `refreshAuthForRequestAtEpoch`). Neither
    /// selected nor refreshed until their tokens change ([`Self::tokens_rejected`]).
    rejected: HashMap<String, std::sync::Arc<Credential>>,
    /// Terminal Claude renewal failures. A still-valid access token can serve after an
    /// expired refresh token, but the failed grant is never sent again.
    claude_renewal: HashMap<String, (std::sync::Arc<Credential>, RenewalRejection)>,
    /// Operator releases of a credential's bindings (#254): the LCP access generation
    /// ([`crate::gateway::lcp::Matcher::generation`]) at the credential's latest release.
    /// A lease whose LCP match is not newer was picked before it, and its success does
    /// not bind its sequence again ([`Self::session_result`]). One entry per credential,
    /// dropped with the credential.
    lcp_released: HashMap<String, u64>,
}

/// What an operator release removed (#254): live session-cache groups (a session and
/// its aliases on one scope and model) and live conversation-prefix sequences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Release {
    pub cache: usize,
    pub lcp: usize,
}

/// Why [`Scheduler::pick_session`] picked nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoPick {
    /// No candidate (or none the strategy accepts).
    Empty,
    /// Under `session-affinity-rebind-on: never`, the session is bound to this credential,
    /// which cannot serve it now. The ID stays server-side: clients never see it.
    Bound(String),
}

/// One model-key migration of a credential's cooldown ([`Scheduler::migrate_model_keys`]).
#[derive(Debug, Clone)]
struct Moved {
    /// The scheduler generation the migration took: leases picked before it follow it.
    generation: u32,
    /// The credential revision it moved under; results come only from that revision.
    revision: u64,
    to: String,
}

/// History older than this many generations is dropped, so the wrapping generation
/// counter never compares it the wrong way round.
const MOVED_HORIZON: u32 = 1 << 30;

/// A selection's affinity keys: the session, and its parent or alias when distinct.
struct SessionKeys {
    primary: crate::runtime::affinity::Key,
    fallback: Option<crate::runtime::affinity::Key>,
    /// The raw parent/alias session, for Go `isSubagentSession`.
    parent: String,
}

fn session_keys(selection: &Selection) -> Option<SessionKeys> {
    let primary = selection.session.as_deref().filter(|s| !s.is_empty())?;
    let scope = selection.provider_keys().join(",");
    let model = canonical_model(&selection.model).to_owned();
    let parent = selection.session_parent.clone().unwrap_or_default();
    let fallback = (!parent.is_empty() && parent != primary).then(|| (scope.clone(), model.clone(), parent.clone()));
    Some(SessionKeys {
        primary: (scope, model, primary.to_owned()),
        fallback,
        parent,
    })
}

/// Go `nextQuotaCooldown`: 1s doubling to 30m.
fn quota_backoff(level: u32) -> (Duration, u32) {
    let seconds = (1u64 << level.min(11)).min(1800);
    if seconds >= 1800 {
        (Duration::from_secs(1800), level)
    } else {
        (Duration::from_secs(seconds), level + 1)
    }
}

/// Bounded trust for a stated quota reset (docs/DIFFERENCES-FROM-GO.md): a reset longer
/// than the window's bound is cut to it, so the next ordinary request after the bound
/// probes the account and an early provider reset is noticed within the bound. The
/// first window is `cap`; each cut window after one that ended without a success is
/// twice the last (`window` is the last exponent). Returns the bound and its exponent,
/// or `None` when the stated reset is trusted as it is (it fits, or `cap` is zero).
fn bound(stated: Duration, cap: Duration, window: Option<u32>) -> Option<(Duration, u32)> {
    if cap.is_zero() {
        return None;
    }
    let step = window.map_or(0, |w| w.saturating_add(1)).min(MAX_TRUST_WINDOW);
    let bound = cap.saturating_mul(1 << step);
    (stated > bound).then_some((bound, step))
}

/// Go `recoverableFailureRetryAfterWithHint`.
fn transient(policy: &Policy, hint: Option<Duration>, disabled: bool) -> Option<Duration> {
    if disabled || policy.transient_error_cooldown_seconds < 0 {
        return None;
    }
    if let Some(hint) = hint.filter(|d| !d.is_zero()) {
        return Some(hint);
    }
    Some(Duration::from_secs(match policy.transient_error_cooldown_seconds {
        0 => 60,
        s => s as u64,
    }))
}

impl Scheduler {
    pub fn configure(&mut self, previous: &Policy, next: &Policy) {
        self.affinity_off = !next.session_affinity;
        self.rebind = next.session_affinity_rebind.clone();
        if previous.strategy != next.strategy
            || previous.session_affinity != next.session_affinity
            || previous.session_affinity_ttl != next.session_affinity_ttl
            || previous.session_affinity_subagents != next.session_affinity_subagents
        {
            self.rotations.clear();
            self.cursors.clear();
            self.affinity.clear();
            // Go builds a new selector, and with it a new matcher on the new TTL. Unlike
            // Go, access generations keep counting (docs/DIFFERENCES-FROM-GO.md).
            self.lcp.reset(crate::gateway::lcp::Limits {
                ttl: next.session_affinity_ttl,
                ..Default::default()
            });
            self.probes.clear();
        }
    }

    /// Session affinity under `policy`, unless the live policy has since turned it off.
    fn affinity(&self, policy: &Policy) -> bool {
        policy.session_affinity && !self.affinity_off
    }

    pub fn quota_cooling(&self, c: &Credential, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        [model, ""].into_iter().any(|m| {
            self.cooldowns
                .get(&(c.id.clone(), m.to_owned()))
                .is_some_and(|s| s.quota && s.until(now).is_some())
        })
    }

    pub fn wait(&self, c: &Credential, model: &str, now: Instant) -> Option<Duration> {
        let model = canonical_model(model);
        [model, ""]
            .into_iter()
            .filter_map(|model| {
                self.cooldowns
                    .get(&(c.id.clone(), model.to_owned()))
                    .and_then(|s| s.until(now)?.checked_duration_since(now))
                    .filter(|d| !d.is_zero())
            })
            .max()
    }

    /// Whether a cooldown deadline (not a probe reservation) is ahead for `model`.
    pub fn cooling(&self, c: &Credential, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        [model, ""].into_iter().any(|m| {
            self.cooldowns
                .get(&(c.id.clone(), m.to_owned()))
                .is_some_and(|s| s.deadline > now)
        })
    }

    /// The retained quota evidence of the live cooldown that sets `model`'s wait
    /// ([`Self::wait`]: the later of the model's and the credential-wide deadline; on a
    /// tie, the entry that has evidence). Empty when that cooldown has none.
    pub fn cooldown_signals(
        &self,
        c: &Credential,
        model: &str,
        now: Instant,
    ) -> &std::collections::BTreeMap<String, String> {
        static NONE: std::sync::LazyLock<std::collections::BTreeMap<String, String>> =
            std::sync::LazyLock::new(Default::default);
        let model = canonical_model(model);
        let account = evidence_account(c);
        let governing = [model, ""]
            .into_iter()
            .filter_map(|m| self.cooldowns.get(&(c.id.clone(), m.to_owned())))
            .filter_map(|s| Some((s, s.until(now)?)))
            .max_by_key(|(s, until)| (*until, s.quota && !s.signals.is_empty() && s.signals_account == account));
        match governing {
            Some((s, _)) if s.quota && !account.is_empty() && s.signals_account == account => &s.signals,
            _ => &NONE,
        }
    }

    /// The last failure recorded for this credential and model, if any.
    pub fn last_error(&self, c: &Credential, model: &str) -> Option<&Cooldown> {
        let model = canonical_model(model);
        self.cooldowns
            .get(&(c.id.clone(), model.to_owned()))
            .or_else(|| self.cooldowns.get(&(c.id.clone(), String::new())))
    }

    pub fn retry_eligible(&self, c: &Credential, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        // A bounded window or an unanswered probe is not waited for: the probe answers
        // for everyone, and holding requests to the window's end would release them
        // together as a burst of probes.
        [model, ""].into_iter().all(|model| {
            self.cooldowns.get(&(c.id.clone(), model.to_owned())).is_none_or(|s| {
                let probing = s.trust.probe.is_some_and(|p| p > now);
                !probing && (s.deadline <= now || (retry_status(s.status) && !s.trust.bounded))
            })
        })
    }

    /// [`Self::accept_probe_picked`] for a lease picked just now.
    #[cfg(test)]
    pub fn accept_probe(&mut self, c: &Credential, model: &str, now: Instant) {
        self.accept_probe_picked(c, model, self.generation, now);
    }

    /// The upstream accepted the attempt that probes `model` (a stream's first chunk),
    /// picked at generation `picked`: the ended bounded window has its answer, so other
    /// picks may go through while the stream runs. Only expired bounded entries that
    /// are not newer than the lease change; their count stays until the stream's own
    /// outcome is recorded. When the credential-wide window ended, the model keys that
    /// share its deadline (its copies) are disarmed too; a model's own window is not.
    /// A probe reservation a key migration carried onto another deadline owner (#95) is
    /// released the same way, generation-fenced, whatever owns the deadline: the owner's
    /// deadline, provenance and evidence stay as they are.
    /// Cost: two lookups, and a scan of the cooldown table only when the credential-wide
    /// window ended.
    pub fn accept_probe_picked(&mut self, c: &Credential, model: &str, picked: u32, now: Instant) {
        let key = self.result_key(c, canonical_model(model), picked);
        let model = key.as_ref();
        let mut credential_window = None;
        for m in [model, ""] {
            let Some(s) = self.cooldowns.get_mut(&(c.id.clone(), m.to_owned())) else {
                continue;
            };
            if s.newer_than(picked) {
                continue;
            }
            if s.trust.bounded && s.deadline <= now {
                s.trust.accept();
                if m.is_empty() {
                    credential_window = Some(s.deadline);
                }
            } else if s.trust.probe.is_some() {
                // A reservation carried onto another deadline owner: answered, so it keeps
                // its generation as a fence against older leases, as an accepted bounded
                // window does. The owner's deadline, quota and evidence stay.
                s.trust.probe = None;
                s.trust.accepted = true;
            }
        }
        if let Some(ended) = credential_window {
            for ((id, m), s) in &mut self.cooldowns {
                if *id == c.id && !m.is_empty() && s.trust.bounded && s.deadline == ended && !s.newer_than(picked) {
                    s.trust.accept();
                }
            }
        }
    }

    /// Reserves the probe of `c` for `model` when its pick ends a bounded window: until
    /// the probe's result is recorded (or [`PROBE_HOLD`] passes), the window's keys keep
    /// cooling, so concurrent requests do not each go upstream. Returns the generation
    /// the pick's lease carries; a reservation takes a new one, so only its own lease's
    /// result frees it. Cost per pick: two lookups.
    pub fn reserve_probe(&mut self, c: &Credential, model: &str, now: Instant) -> u32 {
        let model = canonical_model(model);
        let next = self.generation.wrapping_add(1);
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(c.id.clone(), m.to_owned()))
                && s.trust.bounded
                && s.deadline <= now
            {
                s.trust.probe = now.checked_add(PROBE_HOLD);
                s.trust.generation = next;
                self.generation = next;
            }
        }
        self.generation
    }

    /// Picks among ready candidates, each paired with its provider key (Go
    /// `SessionAffinitySelector.Pick` over the configured selector).
    ///
    /// An established binding outranks credential priority; a session's parent (or
    /// prompt-cache conversation alias) binding is inherited by forks and, when
    /// `session-affinity-subagents` allows, by subagents.
    #[cfg(test)]
    pub fn pick<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        selection: &Selection,
        policy: &Policy,
        now: Instant,
    ) -> Option<&'a Credential> {
        self.pick_ranked(candidates, selection, policy, &|_| Windows::default(), now)
    }

    /// [`Self::pick`] with each credential's usage windows, for `soonest-reset`.
    #[cfg(test)]
    pub fn pick_ranked<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        selection: &Selection,
        policy: &Policy,
        ranks: &Ranks<'_>,
        now: Instant,
    ) -> Option<&'a Credential> {
        self.pick_session(candidates, selection, policy, ranks, now)
            .ok()
            .map(|(c, _)| c)
    }

    /// [`Self::pick_ranked`], with the LCP binding of a request without an explicit
    /// session (Go `pickLCP`): its session identity, lineage and access generation.
    ///
    /// When [`Policy::session_affinity_rebind`] never moves the model, a session bound to a credential
    /// that is not among `candidates` (which may then be empty) is refused with
    /// [`NoPick::Bound`] and keeps its binding. Forks and subagents that would only
    /// inherit their parent's binding are new sessions and pick as usual.
    pub fn pick_session<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        selection: &Selection,
        policy: &Policy,
        ranks: &Ranks<'_>,
        now: Instant,
    ) -> Result<(&'a Credential, Option<crate::gateway::lcp::Match>), NoPick> {
        let never = self.affinity(policy) && policy.session_affinity_rebind.never(&selection.model);
        if candidates.is_empty() && !never {
            return Err(NoPick::Empty);
        }
        if let Some(request) = selection.lcp.as_deref().filter(|_| self.affinity(policy)) {
            let namespace = request.namespace(&selection.model);
            // A known trajectory stays on its credential while that one is available. Under
            // `never` the lookup does not extend the pin; a served request's success does.
            let found = if never {
                self.lcp.peek(&namespace, request.prepared(), now)
            } else {
                self.lcp.find(&namespace, request.prepared(), now)
            };
            if let Some(found) = found {
                if let Some((c, _)) = candidates.iter().find(|(c, _)| c.id == found.auth) {
                    return Ok((c, Some(found)));
                }
                if never && !found.fork {
                    return Err(NoPick::Bound(found.auth));
                }
            }
            let picked = self
                .pick_unbound(candidates, selection, policy.strategy, ranks)
                .ok_or(NoPick::Empty)?;
            let bound = self.lcp.bind(&namespace, request.prepared(), &picked.id, now);
            return Ok((picked, bound));
        }
        self.pick_legacy(candidates, selection, policy, never, ranks, now)
            .map(|c| (c, None))
    }

    /// Go `SessionAffinitySelector.Pick` after the LCP step.
    fn pick_legacy<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        selection: &Selection,
        policy: &Policy,
        never: bool,
        ranks: &Ranks<'_>,
        now: Instant,
    ) -> Result<&'a Credential, NoPick> {
        let ttl = policy.session_affinity_ttl;
        let Some(keys) = self.affinity(policy).then(|| session_keys(selection)).flatten() else {
            return self
                .pick_unbound(candidates, selection, policy.strategy, ranks)
                .ok_or(NoPick::Empty);
        };
        self.affinity.sweep(now, ttl);
        let fork = selection.session_fork;
        let subagent = !fork && crate::protocol::session::is_subagent_session(&keys.primary.2, &keys.parent);
        let bind_keys = match &keys.fallback {
            Some(fallback) if !subagent && !fork => vec![keys.primary.clone(), fallback.clone()],
            _ => vec![keys.primary.clone()],
        };
        let find = |id: &str| candidates.iter().find(|(c, _)| c.id == id).map(|(c, _)| *c);
        // Under `never`, a refused request does not refresh the binding: it expires one
        // TTL after the last request its credential served.
        let primary = if never {
            self.affinity.get(&keys.primary, now)
        } else {
            self.affinity.get_and_refresh(&keys.primary, now, ttl)
        };
        let reuse = match primary {
            // A bound credential that is no longer available is replaced, not inherited.
            Some(id) => match find(&id) {
                None if never => return Err(NoPick::Bound(id)),
                found => found,
            },
            None => {
                // A fork's or subagent's fallback is its parent, whose binding it inherits
                // only from the same caller; otherwise it is the session's own alias.
                let inherits = subagent || fork;
                // A Guardian reviewer usually runs on another model than its parent, so it
                // inherits the parent's newest eligible binding on any model (#113).
                let guardian = (subagent && selection.session_guardian && policy.session_affinity_subagents)
                    .then(|| {
                        self.affinity
                            .latest(&keys.parent, &selection.caller, now, |id| find(id).is_some())
                    })
                    .flatten();
                let bound = match guardian {
                    Some(id) => Some(id),
                    None => keys.fallback.as_ref().and_then(|fallback| {
                        if inherits {
                            self.affinity.get_for(fallback, &selection.caller, now)
                        } else {
                            self.affinity.get(fallback, now)
                        }
                    }),
                };
                match bound {
                    // The session's own conversation alias (not a fork's or subagent's parent).
                    Some(id) if never && !inherits && find(&id).is_none() => return Err(NoPick::Bound(id)),
                    bound => bound
                        .filter(|_| !subagent || policy.session_affinity_subagents)
                        .and_then(|id| find(&id)),
                }
            }
        };
        let picked = match reuse {
            Some(c) => c,
            None => self
                .pick_unbound(candidates, selection, policy.strategy, ranks)
                .ok_or(NoPick::Empty)?,
        };
        let owner = crate::runtime::affinity::Owner {
            caller: selection.caller.clone(),
            thread: selection.session_thread.clone(),
        };
        self.affinity.bind(&picked.id, &owner, &bind_keys, now, ttl);
        Ok(picked)
    }

    /// Go `SessionAffinitySelector.OnResult`: success refreshes the session's bindings to
    /// this credential, a credential-attributed failure releases them. Request-scoped
    /// and transport failures leave them alone.
    ///
    /// A request without an explicit session refreshes its LCP sequence on success; a
    /// credential failure removes that exact sequence unless a newer request refreshed
    /// it after `lcp`'s generation. Such a request never touches the session cache.
    pub fn session_result(
        &mut self,
        c: &Credential,
        selection: &Selection,
        outcome: &Outcome,
        policy: &Policy,
        lcp: Option<&crate::gateway::lcp::Match>,
        now: Instant,
    ) {
        if !self.affinity(policy) {
            return;
        }
        let success = match outcome {
            Outcome::Success | Outcome::Counted => true,
            // Under `never`, a failure keeps the session on its credential.
            Outcome::Failure(_) if policy.session_affinity_rebind.never(&selection.model) => return,
            Outcome::Failure(error) if policy.error_action(c, error).cooldown => false,
            _ => return,
        };
        if let Some(request) = selection.lcp.as_deref() {
            let namespace = request.namespace(&selection.model);
            // A touch binds a missing sequence: a lease picked before an operator released
            // its credential must not bind the released sequence again.
            let released = self
                .lcp_released
                .get(&c.id)
                .is_some_and(|at| lcp.is_none_or(|m| m.access <= *at));
            if success {
                if !released {
                    self.lcp.touch(&namespace, request.prepared(), &c.id, now);
                }
            } else {
                let generation = lcp.map_or(0, |m| m.access);
                self.lcp
                    .remove(&namespace, &request.prepared().fingerprints, &c.id, generation, now);
            }
            if lcp.is_some() {
                return;
            }
        }
        let Some(keys) = session_keys(selection) else {
            return;
        };
        let mut targets = vec![keys.primary.clone()];
        if let Some(fallback) = keys.fallback
            && !crate::protocol::session::is_subagent_session(&keys.primary.2, &keys.parent)
        {
            targets.push(fallback);
        }
        for key in &targets {
            if success {
                self.affinity.touch(key, &c.id, now, policy.session_affinity_ttl);
            } else {
                self.affinity.compare_and_delete(key, &c.id);
            }
        }
    }

    fn pick_unbound<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        selection: &Selection,
        strategy: Strategy,
        ranks: &Ranks<'_>,
    ) -> Option<&'a Credential> {
        let model = canonical_model(&selection.model).to_owned();
        let provider_keys = selection.provider_keys();
        let providers_key = provider_keys.join(",");
        let tier = candidates
            .iter()
            .map(|(c, _)| integer(c, "priority").unwrap_or(0))
            .max()?;
        let mut ready: Vec<(&Credential, &str)> = candidates
            .iter()
            .copied()
            .filter(|(c, _)| integer(c, "priority").unwrap_or(0) == tier)
            .collect();
        ready.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        // Providers that have ready candidates, in the request's provider order.
        let mut groups: Vec<(&str, Vec<&Credential>)> = Vec::new();
        for provider in provider_keys
            .iter()
            .map(String::as_str)
            .chain(ready.iter().map(|(_, p)| *p))
        {
            if groups.iter().any(|(p, _)| *p == provider) {
                continue;
            }
            let members: Vec<&Credential> = ready.iter().filter(|(_, p)| *p == provider).map(|(c, _)| *c).collect();
            if !members.is_empty() {
                groups.push((provider, members));
            }
        }
        if self.rotations.len() >= 4096 {
            self.rotations.clear();
            self.cursors.clear();
        }
        let picked = if groups.len() == 1 {
            let (provider, members) = &groups[0];
            self.pick_within(provider, &model, members, strategy, ranks)
        } else {
            match strategy {
                Strategy::FillFirst => groups[0].1[0],
                // Like fill-first: the first provider group, then its soonest reset.
                Strategy::SoonestReset => {
                    let (provider, members) = &groups[0];
                    self.pick_within(provider, &model, members, Strategy::SoonestReset, ranks)
                }
                Strategy::WeightedRoundRobin => {
                    let all: Vec<&Credential> = ready.iter().map(|(c, _)| *c).collect();
                    self.pick_within(&providers_key, &model, &all, Strategy::WeightedRoundRobin, ranks)
                }
                Strategy::RoundRobin => {
                    // Go `pickMixed`: a cursor over provider segments sized by their ready
                    // counts, then that provider's own round-robin.
                    let total: usize = groups.iter().map(|(_, m)| m.len()).sum();
                    let cursor = self.cursors.entry((providers_key.clone(), model.clone())).or_default();
                    let slot = *cursor % total;
                    *cursor = slot + 1;
                    let mut start = 0;
                    let mut index = 0;
                    for (i, (_, members)) in groups.iter().enumerate() {
                        if slot < start + members.len() {
                            index = i;
                            break;
                        }
                        start += members.len();
                    }
                    let (provider, members) = &groups[index];
                    self.pick_within(provider, &model, members, Strategy::RoundRobin, ranks)
                }
            }
        };
        Some(picked)
    }

    fn pick_within<'a>(
        &mut self,
        scope: &str,
        model: &str,
        members: &[&'a Credential],
        strategy: Strategy,
        ranks: &Ranks<'_>,
    ) -> &'a Credential {
        let state = self.rotations.entry((scope.to_owned(), model.to_owned())).or_default();
        match strategy {
            Strategy::FillFirst => members[0],
            Strategy::SoonestReset => {
                let probes = &mut self.probes;
                let ranked: Vec<_> = members
                    .iter()
                    .map(|c| {
                        let windows = ranks(c);
                        let order = windows.order(probed(probes.get(&c.id), windows.rolled_over));
                        (order, windows.rolled_over, *c)
                    })
                    .collect();
                let best = ranked.iter().map(|(order, ..)| *order).min().expect("members");
                // Equal ranks take turns.
                let tied: Vec<_> = ranked.iter().filter(|(o, ..)| *o == best).collect();
                let (order, rolled_over, picked) = *tied
                    .iter()
                    .find(|(.., c)| c.id > state.last)
                    .copied()
                    .unwrap_or(tied[0]);
                if order.1 == 0 {
                    // Its one probe, spent whatever the answer: the next pick ranks it
                    // by what the answer reports, if anything.
                    let markers = probes.entry(picked.id.clone()).or_default();
                    if let Some(r) = rolled_over {
                        markers.insert(r.window, r.at);
                    }
                }
                state.last.clone_from(&picked.id);
                picked
            }
            Strategy::RoundRobin => {
                let picked = members
                    .iter()
                    .find(|c| c.id > state.last)
                    .copied()
                    .unwrap_or(members[0]);
                state.last.clone_from(&picked.id);
                picked
            }
            Strategy::WeightedRoundRobin => {
                if members
                    .iter()
                    .any(|c| state.weights.get(&c.id).is_some_and(|w| *w != weight(c)))
                {
                    state.current.clear();
                }
                if state.weights.len() > 1024 || state.current.len() > 1024 {
                    state.weights.retain(|id, _| members.iter().any(|c| c.id == *id));
                    state.current.retain(|id, _| members.iter().any(|c| c.id == *id));
                }
                let mut total = 0i64;
                let mut best = i64::MIN;
                let mut picked = members[0];
                for c in members {
                    let w = weight(c);
                    state.weights.insert(c.id.clone(), w);
                    let current = state.current.entry(c.id.clone()).or_default();
                    *current = current.saturating_add(w);
                    total = total.saturating_add(w);
                    if *current > best {
                        best = *current;
                        picked = c;
                    }
                }
                let current = state.current.get_mut(&picked.id).unwrap();
                *current = current.saturating_sub(total);
                picked
            }
        }
    }

    pub fn admits(&self, c: &Credential, policy: &Policy) -> bool {
        policy.strategy != Strategy::WeightedRoundRobin || weight(c) > 0
    }

    /// Records that neither of `c`'s tokens can recover without a new sign-in.
    pub(crate) fn reject_tokens(&mut self, c: std::sync::Arc<Credential>) {
        self.rejected.insert(c.id.clone(), c);
    }

    pub(crate) fn note_claude_renewal(&mut self, c: std::sync::Arc<Credential>, reason: RenewalRejection) {
        self.claude_renewal.insert(c.id.clone(), (c, reason));
    }

    pub(crate) fn clear_claude_hold(&mut self, c: &Credential) {
        if self.claude_renewal(c) == Some(RenewalRejection::AccountOnHold) {
            self.claude_renewal.remove(&c.id);
        }
    }

    pub(crate) fn claude_renewal(&self, c: &Credential) -> Option<RenewalRejection> {
        let (old, reason) = self.claude_renewal.get(&c.id)?;
        (c.provider == "claude"
            && crate::providers::oauth::refresh_token(old) == crate::providers::oauth::refresh_token(c))
        .then_some(*reason)
    }

    /// Whether `c` still holds the tokens [`Self::reject_tokens`] recorded: the block lifts
    /// once the token set requests use changes ([`crate::runtime::active_tokens_changed`];
    /// Go v8.0.35 `updateInternalLocked` lifts it on any `CredentialsChanged`, Go v8.0.67
    /// a96e640d keeps it across a refresh that leaves the refused token in place).
    pub(crate) fn tokens_rejected(&self, c: &Credential) -> bool {
        self.rejected
            .get(&c.id)
            .is_some_and(|r| !crate::runtime::active_tokens_changed(r, c))
            || match self.claude_renewal(c) {
                Some(RenewalRejection::AccountOnHold) => true,
                Some(RenewalRejection::RefreshTokenExpired) => {
                    c.str("access_token").is_none_or(|s| s.trim().is_empty())
                        || crate::credential::access_token_expiry(c).is_some_and(|expiry| expiry <= SystemTime::now())
                }
                None => false,
            }
    }

    /// [`Self::record_picked`] for an attempt picked just now.
    #[cfg(test)]
    pub fn record(&mut self, c: &Credential, model: &str, outcome: &Outcome, policy: &Policy, now: Instant) {
        self.record_picked(c, model, outcome, policy, self.generation, now);
    }

    /// [`Self::record_dispatched`] for a result without a dispatch stamp.
    #[cfg(test)]
    pub fn record_picked(
        &mut self,
        c: &Credential,
        model: &str,
        outcome: &Outcome,
        policy: &Policy,
        picked: u32,
        now: Instant,
    ) {
        self.record_dispatched(c, model, outcome, policy, picked, 0, now);
    }

    /// Stamps one upstream dispatch of `c` for `model`, picked at generation `picked`.
    pub fn dispatch_to(&mut self, c: &Credential, model: &str, picked: u32, now: Instant) -> u64 {
        let key = self.result_key(c, canonical_model(model), picked);
        self.note_ended(c, &key, now);
        self.dispatch()
    }

    /// Stamps one upstream dispatch (Go `nextExecutionSeq`).
    fn dispatch(&mut self) -> u64 {
        self.dispatched += 1;
        self.dispatched
    }

    /// Applies one attempt's outcome (Go `MarkResult`). `picked` is the generation its
    /// lease was picked at ([`Self::reserve_probe`]): a bounded window or probe
    /// reservation newer than that is not answered by it. `seq` is its dispatch stamp
    /// ([`Self::dispatch`], 0 when unknown): a success leaves alone a live cooldown that
    /// a failure recorded after the dispatch (Go 35af74f9), and a failure cools nothing
    /// that was reset or recovered after the dispatch (Go 811425bc).
    #[allow(clippy::too_many_arguments)]
    pub fn record_dispatched(
        &mut self,
        c: &Credential,
        model: &str,
        outcome: &Outcome,
        policy: &Policy,
        picked: u32,
        seq: u64,
        now: Instant,
    ) {
        let key = self.result_key(c, canonical_model(model), picked);
        let model = key.as_ref();
        let late = self.recovered_since(c, model, seq, now);
        let outcome = match outcome {
            // The caller has checked the credential's revision, so a refused token is the
            // one in use: no reset or recovery answers that. Any other late failure is
            // like a cancelled attempt: it ends only its own probe.
            Outcome::Failure(error)
                if late
                    && !crate::runtime::classify::names_unauthorized(error)
                    && !crate::runtime::classify::is_invalid_grant(
                        crate::runtime::classify::go_status(error),
                        &crate::runtime::classify::error_text(error),
                    ) =>
            {
                &Outcome::Cancelled
            }
            outcome => outcome,
        };
        self.apply(c, model, outcome, policy, picked, seq, now);
        // Go stamps the failing state with the dispatch watermark; a credential-wide 429
        // also stamps the credential and every sibling state. A credential-level failure
        // stamps the credential even when it skips the cooldown (Go's auth-level branch
        // has no skip).
        if let Outcome::Failure(error) = outcome {
            let action = policy.error_action(c, error);
            if action.cooldown || model.is_empty() {
                let disabled = policy.cooling_disabled(c) && !action.force_cooldown;
                let all = crate::runtime::classify::credential_scoped(error) && !disabled;
                for ((id, m), s) in &mut self.cooldowns {
                    if *id == c.id && (all || m == model) {
                        s.recorded = self.dispatched;
                    }
                }
            }
        }
    }

    /// Whether `c` was reset, or recovered for `model`, after dispatch `seq`.
    fn recovered_since(&mut self, c: &Credential, model: &str, seq: u64, now: Instant) -> bool {
        self.note_ended(c, model, now);
        seq > 0
            && [Some(model.to_owned()), None].into_iter().any(|scope| {
                self.recovered
                    .get(&(c.id.clone(), scope))
                    .is_some_and(|mark| seq <= *mark)
            })
    }

    /// The end of a cooldown is a recovery from every dispatch so far. Noted once, before
    /// the first dispatch or result that finds it ended, or a restore or migration that
    /// replaces it, so later dispatches are not fenced.
    fn note_ended(&mut self, c: &Credential, model: &str, now: Instant) {
        // The model-less key is the credential-wide one.
        let own = (!model.is_empty()).then(|| (model, Some(model.to_owned())));
        for (key, scope) in own.into_iter().chain([("", None)]) {
            if let Some(s) = self.cooldowns.get_mut(&(c.id.clone(), key.to_owned()))
                && s.deadline <= now
                && s.ended != Some(s.deadline)
            {
                s.ended = Some(s.deadline);
                self.note_recovery(&c.id, scope, self.dispatched);
            }
        }
    }

    /// Raises a recovery watermark to `seq`.
    fn note_recovery(&mut self, id: &str, scope: Option<String>, seq: u64) {
        let mark = self.recovered.entry((id.to_owned(), scope)).or_default();
        *mark = seq.max(*mark);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        c: &Credential,
        model: &str,
        outcome: &Outcome,
        policy: &Policy,
        picked: u32,
        seq: u64,
        now: Instant,
    ) {
        let key = (c.id.clone(), model.to_owned());
        // Any answer ends a probe reservation on the keys it touches, except one taken
        // after its lease was picked (a later probe's, once this one's hold lapsed).
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(c.id.clone(), m.to_owned()))
                && !s.newer_than(picked)
            {
                s.trust.probe = None;
            }
        }
        let error = match outcome {
            Outcome::Success | Outcome::Counted => {
                // Active credential quota survives success on an in-flight sibling.
                let global = (c.id.clone(), String::new());
                if self.cooldowns.get(&global).is_some_and(|s| s.quota && s.deadline > now) {
                    return;
                }
                // A live cooldown recorded after this attempt was dispatched: the success
                // predates the failure and proves no recovery (Go `retainModelCooldown`,
                // `retainAuthCooldown`).
                if seq > 0
                    && self
                        .cooldowns
                        .get(&key)
                        .is_some_and(|s| s.deadline > now && s.recorded >= seq)
                {
                    return;
                }
                if matches!(outcome, Outcome::Success) {
                    self.note_recovery(&c.id, Some(model.to_owned()), seq);
                }
                // A request that started before a bounded window opened leaves it for the
                // window's own probe.
                if let Some(ended) = self
                    .cooldowns
                    .get(&global)
                    .filter(|s| s.deadline <= now && !s.newer_than(picked))
                    .map(|s| s.deadline)
                {
                    self.cooldowns.remove(&global);
                    // The credential recovered: model keys that a credential-wide window
                    // escalated forget it too (their Go state is left as Go keeps it). A
                    // model's own ended bounded window still waits for its probe, and one
                    // a newer probe reserved or answered keeps its state.
                    for ((id, _), s) in &mut self.cooldowns {
                        if *id == c.id
                            && s.deadline <= now
                            && (!s.trust.bounded || s.deadline == ended)
                            && !s.newer_than(picked)
                        {
                            s.trust = Trust::default();
                        }
                    }
                }
                if !self.cooldowns.get(&key).is_some_and(|s| s.newer_than(picked)) {
                    self.cooldowns.remove(&key);
                }
                return;
            }
            Outcome::Cancelled | Outcome::Neutral(_) => return,
            Outcome::Failure(error) => error,
        };
        let action = policy.error_action(c, error);
        if !action.cooldown {
            return;
        }
        let credential_quota = crate::runtime::classify::credential_scoped(error);
        let key = if credential_quota {
            (c.id.clone(), String::new())
        } else {
            key
        };
        // A forced cooldown applies the normal policy even when cooling is disabled.
        let disabled = policy.cooling_disabled(c) && !action.force_cooldown;
        let status = crate::runtime::classify::go_status(error);
        let text = crate::runtime::classify::error_text(error);
        // What the cooldown keeps and later shows (a "last error" to other clients, the
        // management API): never an upstream authentication value
        // (`Delivery::Confidential`), while `text` still classifies the failure.
        let stored = crate::runtime::classify::stored_error_text(error, &text);
        let prev = self.cooldowns.get(&key);
        // An ended bounded window that a newer probe took over, or that opened after this
        // attempt was picked, waits for its own probe: this older answer neither renews
        // nor replaces it. Inside a live window the handling below applies.
        if prev.is_some_and(|s| s.deadline <= now && s.newer_than(picked)) {
            return;
        }
        let prev_deadline = prev.map(|s| s.deadline);
        let prev_live = prev.filter(|s| s.deadline > now).map(|s| s.deadline);
        let prev_trust = prev.map(|s| s.trust).unwrap_or_default();
        // The live entry's evidence, which stays only with the deadline it set.
        let prev_evidence = prev
            .filter(|s| s.deadline > now)
            .map(|s| (s.signals.clone(), s.signals_account.clone()))
            .unwrap_or_default();
        // The live entry's exact forced deadline, kept apart from ordinary extensions.
        let prev_force = prev.and_then(|s| s.force_until).filter(|f| *f > now);
        // A live quota block this failure answers, if it is not a quota failure itself.
        let quota_under = prev.and_then(|p| p.quota_block(now));
        let mut level = prev.filter(|s| s.quota).map(|s| s.level).unwrap_or(0);
        // Causes other than a cut reset keep the trust count: nothing recovered.
        let mut trust = Trust {
            window: prev_trust.window,
            ..Trust::default()
        };
        let hint = error.retry_after.filter(|d| !d.is_zero());
        let mut quota = false;
        let mut cloudflare = false;
        let duration = if crate::runtime::classify::is_model_support(status, &text) {
            (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200)))
        } else if crate::runtime::classify::is_cloudflare(status, &text) {
            quota = true;
            cloudflare = true;
            (!disabled).then(|| {
                let (d, next) = quota_backoff(level);
                level = next;
                d.max(Duration::from_secs(10))
            })
        } else if crate::runtime::classify::is_invalid_grant(status, &text)
            || crate::runtime::classify::is_credit_balance_too_low(status, &text)
        {
            // Go v8.0.67 d00267c3: an exhausted credit balance waits 30 minutes, like
            // a refused refresh token.
            (!disabled).then_some(Duration::from_secs(1800))
        } else {
            match status {
                401..=403 => (!disabled).then_some(Duration::from_secs(1800)),
                404 => (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200))),
                429 => {
                    quota = true;
                    if credential_quota && prev.is_none_or(|s| !s.quota) {
                        level = 0;
                    }
                    if disabled {
                        None
                    } else if let Some(hint) = error.retry_after {
                        // A present hint, even zero, gets the 10s floor (Go
                        // minQuotaCooldownFloor); only an absent one backs off.
                        let stated = hint.max(Duration::from_secs(10));
                        let cap = policy.max_trusted_cooldown;
                        if !cap.is_zero()
                            && let Some(window) = prev.filter(|s| s.trust.bounded && s.deadline > now)
                        {
                            // A concurrent answer inside a live bounded window: the probe
                            // deadline and the count stand, but an earlier stated reset
                            // moves the probe up to it.
                            let reset = now.checked_add(stated);
                            let old = window.deadline;
                            // An earlier reset never undercuts a live forced deadline.
                            let deadline = reset.map_or(old, |r| old.min(r)).max(prev_force.unwrap_or(now));
                            let mut window_trust = window.trust;
                            if let Some(slot) = self.cooldowns.get_mut(&key) {
                                slot.deadline = deadline;
                                if action.force_cooldown {
                                    slot.force_until = slot.force_until.max(Some(deadline));
                                }
                                slot.error = stored;
                                slot.trust.stated = reset.or(slot.trust.stated);
                                window_trust = slot.trust;
                            }
                            if credential_quota {
                                // Model keys that inherited this credential window (same
                                // deadline, bounded) follow it when it moves up; longer
                                // independent cooldowns stand.
                                for ((id, m), state) in &mut self.cooldowns {
                                    if *id == c.id && !m.is_empty() && state.trust.bounded && state.deadline == old {
                                        state.deadline = deadline.max(state.live_force(now).unwrap_or(deadline));
                                        state.trust.stated = window_trust.stated;
                                        state.trust.window = state.trust.window.max(window_trust.window);
                                    }
                                }
                                self.extend_siblings(c, deadline, None, now);
                            }
                            return;
                        }
                        Some(match bound(stated, cap, prev_trust.window) {
                            Some((bound, window)) => {
                                self.generation = self.generation.wrapping_add(1);
                                trust = Trust {
                                    window: Some(window),
                                    generation: self.generation,
                                    bounded: true,
                                    accepted: false,
                                    stated: now.checked_add(stated),
                                    probe: None,
                                };
                                bound
                            }
                            None => stated,
                        })
                    } else if let Some(prev) = prev.filter(|s| s.quota && s.deadline > now) {
                        // Go `quotaCooldownAfterFailure`: an active quota deadline is
                        // reused, not extended.
                        let deadline = prev.deadline;
                        if let Some(slot) = self.cooldowns.get_mut(&key) {
                            slot.error = stored;
                            if action.force_cooldown {
                                slot.force_until = slot.force_until.max(Some(deadline));
                            }
                        }
                        if credential_quota {
                            self.extend_siblings(c, deadline, None, now);
                        }
                        return;
                    } else {
                        let (d, next) = quota_backoff(level);
                        level = next;
                        Some(d)
                    }
                }
                408 | 500 | 502..=504 | 520..=526 => transient(policy, hint, disabled),
                _ => transient(policy, None, disabled),
            }
        };
        // Go falls back to the one-minute transient cooldown when a forced cooldown's
        // policy produced none (for example transient cooldowns disabled).
        let duration = match duration {
            None if action.force_cooldown => Some(Duration::from_secs(60)),
            d => d,
        };
        let Some(next) = duration.and_then(|d| now.checked_add(d)) else {
            // A failure that sets no cooldown (cooling disabled, transient cooldowns off)
            // ends an ordinary cooldown, but a live forced one keeps exactly its forced
            // portion (Go v8.0.67 9d7d012b, interleaved errors).
            let forced = self
                .cooldowns
                .get_mut(&key)
                .is_some_and(|slot| slot.keep_forced_portion(now));
            if !forced {
                self.cooldowns.remove(&key);
            }
            return;
        };
        // This failure's own forced deadline, merged with a live one it does not shorten.
        let this_force = action.force_cooldown.then_some(next);
        let force = this_force.max(prev_force);
        let deadline = prev_live.map_or(next, |p| p.max(next));
        // An answer from a request already in flight (a 503, a 401) inside a live bounded
        // quota window that outlasts it: the window stands as it is, quota and all, so
        // its saved record keeps the stated reset and count. Only bounded windows; Go's
        // own cooldowns merge as Go does.
        if prev_live == Some(deadline)
            && let Some(slot) = self.cooldowns.get_mut(&key).filter(|s| s.quota && s.trust.bounded)
        {
            slot.force_until = force;
            slot.error = stored;
            // Go's level still counts a Cloudflare challenge (unchanged for other causes).
            slot.level = level;
            return;
        }
        // Provenance follows the deadline: a longer earlier cooldown that stands keeps
        // its own bounded flag and stated reset.
        let provenance = |deadline: Instant| {
            if deadline == next {
                trust
            } else if prev_live == Some(deadline) {
                Trust {
                    probe: None,
                    ..prev_trust
                }
            } else {
                Trust {
                    window: trust.window,
                    ..Trust::default()
                }
            }
        };
        let kind = |reason| {
            quota.then_some(QuotaKind {
                status: error.status,
                reason,
            })
        };
        let own_reason = if cloudflare { "cloudflare challenge" } else { "quota" };
        // Only a Claude quota rejection is evidence a client can act on; a Cloudflare
        // challenge, a per-minute limit or a 429 without a rejected window is none.
        let account = evidence_account(c);
        let signals = if quota
            && !cloudflare
            && error.status == 429
            && !account.is_empty()
            && c.provider.trim().eq_ignore_ascii_case("claude")
        {
            crate::providers::claude::rejected_cooldown_signals(&error.headers, &error.body)
        } else {
            Default::default()
        };
        // Evidence goes with the deadline it set: this failure's when its own deadline
        // stands, the live entry's when that longer deadline stands, else none.
        let evidence = |deadline: Instant| {
            if deadline == next {
                (signals.clone(), account.clone())
            } else if prev_live == Some(deadline) {
                prev_evidence.clone()
            } else {
                Default::default()
            }
        };
        let state = |deadline, reason| Cooldown {
            deadline,
            level,
            status: error.status,
            quota,
            error: stored.clone(),
            since: SystemTime::now(),
            credential: false,
            trust: provenance(deadline),
            quota_kind: kind(reason),
            quota_under: quota_under.filter(|_| !quota),
            recorded: 0,
            ended: None,
            signals: evidence(deadline).0,
            signals_account: evidence(deadline).1,
            force_until: force,
        };
        let reason = if credential_quota {
            "credential_quota"
        } else {
            own_reason
        };
        self.cooldowns.insert(key, state(deadline, reason));
        if credential_quota {
            self.extend_siblings(c, deadline, prev_deadline, now);
            // Go also records the failing model's own quota state (reason `quota`).
            if !model.is_empty() {
                let own = (c.id.clone(), model.to_owned());
                // `extend_siblings` above already took a live own key to the credential's
                // deadline, unless it is longer, the model's own bounded window, or the
                // credential's window is bounded: then the own deadline stands.
                let own_deadline = self
                    .cooldowns
                    .get(&own)
                    .filter(|s| s.deadline > now)
                    .map_or(deadline, |s| s.deadline);
                let own_trust = self.cooldowns.get(&own).map(|s| s.trust).unwrap_or_default();
                // The model's own live forced deadline stays with it; the credential's
                // force (or its absence) is not the model's (#95).
                let own_force = this_force.max(self.cooldowns.get(&own).and_then(|s| s.live_force(now)));
                let own_deadline = own_deadline.max(own_force.unwrap_or(own_deadline));
                let own_evidence = self
                    .cooldowns
                    .get(&own)
                    .filter(|s| s.deadline > now)
                    .map(|s| (s.signals.clone(), s.signals_account.clone()))
                    .unwrap_or_default();
                let own_window = own_trust.window;
                let mut own_state = state(own_deadline, own_reason);
                // The model's own longer window keeps its own evidence.
                (own_state.signals, own_state.signals_account) = if own_deadline == next {
                    (signals.clone(), account.clone())
                } else {
                    own_evidence
                };
                if own_deadline != deadline {
                    // The model's own window (longer, or bounded) wins: its provenance
                    // goes with it.
                    own_state.trust = Trust {
                        probe: None,
                        ..own_trust
                    };
                } else {
                    own_state.trust = provenance(deadline);
                }
                own_state.trust.window = own_state.trust.window.max(own_window);
                own_state.force_until = own_force;
                self.cooldowns.insert(own, own_state);
            }
        }
    }

    /// Go's credential-scoped 429: live sibling model states become quota cooldowns
    /// (`credential_quota`) lasting at least as long as the credential. Under a bounded
    /// credential window, and for a model's own bounded window under any, a model's own
    /// deadline is left as it is: the credential's key holds the model until the
    /// credential's probe anyway, and a copied deadline would follow the credential's
    /// when an earlier reset moves it up, before the model's own deadline (Go never
    /// shortens one). Only copies take the credential's deadline: the copies of the
    /// window this one `renews` (the credential's previous deadline) move onto it even
    /// when they ended, so no copy outlives the account's recovery.
    fn extend_siblings(&mut self, c: &Credential, deadline: Instant, renews: Option<Instant>, now: Instant) {
        let (level, trust, status) = self
            .cooldowns
            .get(&(c.id.clone(), String::new()))
            .map_or((0, Trust::default(), 429), |s| (s.level, s.trust, s.status));
        for ((id, model), state) in &mut self.cooldowns {
            if *id != c.id || model.is_empty() {
                continue;
            }
            let copy = state.trust.bounded && (state.deadline == deadline || Some(state.deadline) == renews);
            if state.deadline > now || copy {
                let window = state.trust.window.max(trust.window);
                if copy || !(state.trust.bounded || trust.bounded) {
                    if deadline >= state.deadline {
                        state.trust = Trust { probe: None, ..trust };
                    }
                    if deadline > state.deadline {
                        // The credential's window owns this deadline now; the model's
                        // own evidence described the shorter one.
                        state.signals.clear();
                        state.signals_account.clear();
                    }
                    state.deadline = state.deadline.max(deadline);
                }
                // A model further along its own escalation keeps its count.
                state.trust.window = window;
                state.quota = true;
                state.credential = true;
                state.level = level;
                state.quota_kind = Some(QuotaKind {
                    status,
                    reason: "credential_quota",
                });
            }
        }
    }

    /// Operator release of one explicit session (#254, Go `InvalidateSession`): the
    /// session-cache groups that have one of its [candidate
    /// keys](crate::protocol::session::affinity_candidates) as an alias, with their other
    /// aliases. Conversation-prefix (LCP) sequences have no explicit session and stay.
    /// A lease picked before cannot bind the session again: its success only refreshes
    /// a binding that is still there ([`crate::runtime::affinity::Cache::touch`]).
    pub fn release_session(&mut self, session: &str, now: Instant) -> Release {
        let candidates = crate::protocol::session::affinity_candidates(session);
        Release {
            cache: self.affinity.release(&candidates, now),
            lcp: 0,
        }
    }

    /// Operator release of every binding to one credential (#254, Go
    /// `InvalidateAuthSessionAffinity`): its session-cache groups and its LCP sequences,
    /// whatever the rebind policy. The credential, its cooldowns and other credentials'
    /// bindings stay. Leases picked before cannot bind its sequences again
    /// ([`Self::lcp_released`]).
    pub fn release_credential(&mut self, id: &str, now: Instant) -> Release {
        self.lcp_released.insert(id.to_owned(), self.lcp.generation());
        Release {
            cache: self.affinity.invalidate(id, now),
            lcp: self.lcp.invalidate(id, now),
        }
    }

    /// Clears every cooldown of one credential (Go `ResetQuota`), returning the models
    /// that were cooling.
    pub fn reset(&mut self, id: &str) -> Vec<String> {
        let mut models: Vec<String> = self
            .cooldowns
            .keys()
            .filter(|(cid, _)| cid == id)
            .map(|(_, m)| m.clone())
            .collect();
        self.cooldowns.retain(|(cid, _), _| cid != id);
        self.note_recovery(id, None, self.dispatched);
        let rebind = &self.rebind;
        self.affinity
            .retain(|auth, model| auth != id || rebind.never_canonical(model));
        self.lcp
            .retain(|auth, model| auth != id || rebind.never_canonical(model));
        self.probes.remove(id);
        models.sort();
        models
    }

    /// Go `cooldownStateRecordsForAuthLocked`: one record per live cooldown of `c`, by
    /// model (the credential-wide quota is the model-less record).
    pub fn records(&self, c: &Credential, now: Instant, wall: SystemTime) -> Vec<crate::persistence::cooldown::Record> {
        use crate::persistence::cooldown::{LastError, Quota, Record};
        let account = evidence_account(c);
        let mut out: Vec<Record> = self
            .cooldowns
            .iter()
            .filter(|((id, _), state)| *id == c.id && state.deadline > now)
            .map(|((_, model), state)| {
                let at = wall + (state.deadline - now);
                // Go's recovery time is the stated reset; the probe time is the retry.
                let recover = state
                    .trust
                    .stated
                    .filter(|r| state.trust.bounded && *r > state.deadline)
                    .map_or(at, |r| wall + (r - now));
                let reason = match (model.is_empty() || state.credential, state.quota, state.status) {
                    (true, true, _) => "credential_quota".to_owned(),
                    (false, true, 429) => "quota".to_owned(),
                    (false, true, _) => "cloudflare challenge".to_owned(),
                    (_, false, _) => state.error.clone(),
                };
                Record {
                    provider: c.provider.trim().to_owned(),
                    auth_id: c.id.clone(),
                    model: model.clone(),
                    status: "cooling".into(),
                    next_retry_after: Some(at),
                    quota: if state.quota {
                        Quota {
                            exceeded: true,
                            reason: reason.clone(),
                            next_recover_at: Some(recover),
                            backoff_level: state.level,
                            observed_at: None,
                            trust_windows: Some(state.trust.window.map_or(0, |w| w.saturating_add(1))),
                        }
                    } else {
                        Quota::default()
                    },
                    reason,
                    cooldown_signals: if state.quota && !state.signals.is_empty() && state.signals_account == account {
                        state.signals.clone()
                    } else {
                        Default::default()
                    },
                    cooldown_signals_account: if state.quota
                        && !state.signals.is_empty()
                        && state.signals_account == account
                    {
                        account.clone()
                    } else {
                        String::new()
                    },
                    // Go v8.0.67 `ForceCooldownUntil`/`ForceCooldownEvaluated`: the exact
                    // forced deadline, and a mark that a missing one means ordinary.
                    force_cooldown_until: state.force_until.filter(|f| *f > now).map(|f| wall + (f - now)),
                    force_cooldown_evaluated: true,
                    last_error: Some(LastError {
                        message: state.error.clone(),
                        http_status: u32::from(state.status),
                        ..LastError::default()
                    }),
                    updated_at: Some(state.since),
                    auth_file: match &c.source {
                        crate::credential::Source::File(path) => Some(path.clone()),
                        _ => None,
                    },
                }
            })
            .collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// Go `restoreCooldownRecordLocked` for one live record of `c`. A model-less record
    /// restores the credential-wide quota; other model-less records aggregate the model
    /// records (Go recomputes them) and apply only when `c` has no model records.
    #[cfg(test)]
    pub fn restore(
        &mut self,
        c: &Credential,
        record: &crate::persistence::cooldown::Record,
        has_model_records: bool,
        cap: Duration,
        now: Instant,
        wall: SystemTime,
    ) -> bool {
        self.restore_with(c, record, has_model_records, cap, now, wall, false)
    }

    /// [`Self::restore`] that may keep only a record's forced portion (Go v8.0.67
    /// 9d7d012b `restoreCooldownRecordLocked`): `forced_only` for a credential whose
    /// cooling the policy disables, or for a 401 record that a later token refresh
    /// answered (#261). Then only a record with a live forced deadline restores, as its
    /// forced portion: no quota window, no evidence. A record without Go's
    /// `force_cooldown_evaluated` mark (an older one) is ordinary, never forced.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_with(
        &mut self,
        c: &Credential,
        record: &crate::persistence::cooldown::Record,
        has_model_records: bool,
        cap: Duration,
        now: Instant,
        wall: SystemTime,
        forced_only: bool,
    ) -> bool {
        let force = record
            .force_cooldown_until
            .filter(|_| record.force_cooldown_evaluated)
            .filter(|f| *f > wall);
        if forced_only {
            let Some(force) = force else {
                return false;
            };
            let model = canonical_model(record.model.trim());
            if model.is_empty() && has_model_records && record.quota.reason != "credential_quota" {
                return false;
            }
            // A live cooldown keeps its own failure: the saved hold adds only its forced
            // deadline, which nothing undercuts (#261).
            if let Some(live) = self
                .cooldowns
                .get_mut(&(c.id.clone(), model.to_owned()))
                .filter(|s| s.deadline > now)
            {
                let force = now + force.duration_since(wall).unwrap_or_default();
                live.force_until = live.force_until.max(Some(force));
                if force > live.deadline {
                    // Evidence belongs to the deadline it set, which no longer stands.
                    live.deadline = force;
                    live.signals.clear();
                    live.signals_account.clear();
                }
                return true;
            }
            let mut forced = record.clone();
            forced.next_retry_after = Some(record.next_retry_after.map_or(force, |r| r.min(force)));
            forced.quota = crate::persistence::cooldown::Quota {
                reason: record.quota.reason.clone(),
                ..Default::default()
            };
            forced.cooldown_signals.clear();
            forced.cooldown_signals_account.clear();
            return self.restore_with(c, &forced, has_model_records, cap, now, wall, false);
        }
        // Go blocks until the later of the retry deadline and, for a quota state, the
        // quota recovery time (`availabilityBlock`); one deadline here.
        // Go restores only records whose retry deadline is still ahead.
        let Some(retry) = record.next_retry_after.filter(|at| *at > wall) else {
            return false;
        };
        let recover = record.quota.next_recover_at.filter(|_| record.quota.exceeded);
        let saved = record.quota.trust_windows.map(|n| n.min(MAX_TRUST_WINDOW + 1));
        let model = record.model.trim();
        if model.is_empty() && has_model_records && record.quota.reason != "credential_quota" {
            return false;
        }
        let since = |at: SystemTime| at.duration_since(wall).unwrap_or_default();
        let (remaining, trust) = match (record.quota.exceeded && !cap.is_zero(), saved) {
            // Written by cliproxy-rs: the saved retry is the deadline, as it is, whatever
            // set it (a bounded window, a trusted reset, or a longer cooldown from another
            // cause that a credential-wide quota marked), so a restart never cuts or
            // escalates it. A stated reset after the retry marks a bounded window.
            (true, Some(spent)) => {
                let stated = recover.filter(|r| *r > retry).map(|r| now + since(r));
                let trust = Trust {
                    window: spent.checked_sub(1),
                    generation: 0,
                    bounded: stated.is_some(),
                    accepted: false,
                    stated,
                    probe: None,
                };
                (since(retry), trust)
            }
            // A Go record, or one from before the bound: Go's deadline gets the first
            // bound. Go's `backoff_level` keeps its meaning and does not raise it.
            (true, None) => {
                let at = recover.map_or(retry, |r| retry.max(r));
                match bound(since(at), cap, None) {
                    Some((bound, window)) => (
                        bound,
                        Trust {
                            window: Some(window),
                            generation: 0,
                            bounded: true,
                            accepted: false,
                            stated: Some(now + since(at)),
                            probe: None,
                        },
                    ),
                    None => (since(at), Trust::default()),
                }
            }
            (false, _) => (since(recover.map_or(retry, |r| retry.max(r))), Trust::default()),
        };
        if remaining.is_zero() {
            return false;
        }
        let deadline = now + remaining;
        let error = record.last_error.clone().unwrap_or_default();
        let status = match error.http_status {
            0 if record.quota.exceeded => 429,
            s => u16::try_from(s).unwrap_or(0),
        };
        let key = (c.id.clone(), canonical_model(model).to_owned());
        self.note_ended(c, &key.1, now);
        let recorded = self.cooldowns.get(&key).map_or(0, |prev| prev.recorded);
        let prev = self.cooldowns.get(&key).filter(|prev| prev.deadline > now);
        let prev_wins = prev.is_some_and(|p| p.deadline > deadline);
        let deadline = prev.map_or(deadline, |prev| prev.deadline.max(deadline));
        let mut quota = (
            record.quota.exceeded,
            status,
            !model.is_empty() && record.quota.reason == "credential_quota",
        );
        let reason = match record.quota.reason.as_str() {
            "credential_quota" => "credential_quota",
            "cloudflare challenge" => "cloudflare challenge",
            _ => "quota",
        };
        let mut quota_kind = record.quota.exceeded.then_some(QuotaKind { status, reason });
        // A live quota block under the entry this merges with stays: a record saved while
        // a 401 answered a quota is the 401's alone.
        let quota_under = prev.and_then(|p| p.quota_block(now));
        // A live forced deadline under the entry this merges with stays (never shortened).
        let prev_force = prev.and_then(|p| p.force_until).filter(|f| *f > now);
        let mut trust = trust;
        // With bounded trust on either side, provenance and the quota classification come
        // from the entry that supplies the deadline, and the counts merge. Without it the
        // merge is Go's.
        if let Some(prev) = prev.filter(|p| p.trust != Trust::default() || trust != Trust::default()) {
            let window = prev.trust.window.max(trust.window);
            if prev_wins {
                trust = Trust {
                    probe: None,
                    ..prev.trust
                };
                quota = (prev.quota, prev.status, prev.credential);
                quota_kind = prev.quota_kind;
            }
            trust.window = window;
        }
        // A bounded window this restore installs is newer than every lease in flight (a
        // restore also runs while serving, when `save-cooldown-status` turns on or its
        // directory moves); a live window it keeps keeps its generation.
        if trust.bounded && !prev_wins {
            self.generation = self.generation.wrapping_add(1);
            trust.generation = self.generation;
        }
        let (quota, status, credential) = quota;
        // The restored forced deadline (never shortened by a live one), which no deadline
        // restored with it undercuts.
        let restored_force = force
            .map(|f| now + f.duration_since(wall).unwrap_or_default())
            .max(prev_force);
        let deadline = deadline.max(restored_force.unwrap_or(deadline));
        // The evidence follows the entry that supplies the deadline; a saved file is
        // sanitized again, so it can restore nothing a 429 could not have recorded.
        let account = evidence_account(c);
        let (signals, signals_account) = match prev.filter(|_| prev_wins) {
            Some(prev) => (prev.signals.clone(), prev.signals_account.clone()),
            // Saved evidence answers only for the account it was saved for.
            None if quota
                && c.provider.trim().eq_ignore_ascii_case("claude")
                && !account.is_empty()
                && record.cooldown_signals_account == account =>
            {
                (
                    crate::providers::claude::sanitize_cooldown_signals(record.cooldown_signals.clone()),
                    account,
                )
            }
            None => Default::default(),
        };
        self.cooldowns.insert(
            key,
            Cooldown {
                deadline,
                level: record.quota.backoff_level,
                status,
                quota,
                error: if error.message.is_empty() {
                    record.reason.clone()
                } else {
                    error.message
                },
                since: record.updated_at.unwrap_or(wall),
                credential,
                trust,
                quota_kind: quota_kind.filter(|_| quota),
                quota_under: quota_under.filter(|_| !quota),
                // Go `mergeModelState` keeps the live state's watermark.
                recorded,
                ended: None,
                signals,
                signals_account,
                force_until: restored_force,
            },
        );
        true
    }

    /// The key a result for `model` from a lease of `c` picked at generation `picked`
    /// answers: `model`, or where the migrations since that pick moved its cooldown,
    /// followed in the order they happened ([`Self::migrate_model_keys`]). Only moves
    /// under `c`'s revision count, so a replaced credential's history never applies; the
    /// caller has checked that the lease's revision is current. Resolution and the
    /// result's application happen under the scheduler lock, as migrations do, so a
    /// result never lands between a migration and its record. Cost: nothing without
    /// history; one lookup per move followed otherwise.
    fn result_key<'a>(&self, c: &Credential, model: &'a str, picked: u32) -> std::borrow::Cow<'a, str> {
        let mut key = std::borrow::Cow::Borrowed(model);
        if self.moved.is_empty() {
            return key;
        }
        let mut since = picked;
        let current = self.generation;
        // Each step follows a strictly later move, so this ends.
        while let Some(next) = self
            .moved
            .get(&(c.id.clone(), key.clone().into_owned()))
            .and_then(|history| {
                history
                    .iter()
                    .filter(|m| {
                        m.revision == c.revision
                            && current.wrapping_sub(m.generation) < MOVED_HORIZON
                            && (m.generation.wrapping_sub(since) as i32) > 0
                    })
                    .min_by_key(|m| m.generation.wrapping_sub(since))
            })
        {
            since = next.generation;
            key = std::borrow::Cow::Owned(next.to.clone());
        }
        key
    }

    /// Moves `c`'s model cooldowns to the keys their spellings resolve to now (#95, Go
    /// v8.0.67 098af7d5): `key_of` is the key a route model's cooldown lives under
    /// ([`crate::runtime::registry::cooldown_key`]). A key moves only to a spelling that is the
    /// same name under Go's `strings.ToLower` and maps to itself, so a cooldown never
    /// moves onto another model: an alias recorded before its mapping existed was
    /// earned by sending the alias itself and stays where it is. Two entries for one key
    /// merge ([`merge_cooldowns`]). Returns whether anything moved.
    pub fn migrate_model_keys(&mut self, c: &Credential, key_of: impl Fn(&str) -> String, now: Instant) -> bool {
        let moves: Vec<(String, String)> = self
            .cooldowns
            .keys()
            .filter(|(id, _)| *id == c.id)
            .filter_map(|(_, m)| migrated_key(m, &key_of).map(|to| (m.clone(), to)))
            .collect();
        let current = self.generation;
        self.moved.retain(|(id, _), history| {
            if *id == c.id {
                history.retain(|m| m.revision == c.revision && current.wrapping_sub(m.generation) < MOVED_HORIZON);
            }
            !history.is_empty()
        });
        if !moves.is_empty() {
            // Leases picked before this migration follow it; later ones were picked under
            // the new keys.
            self.generation = self.generation.wrapping_add(1);
        }
        for (from, to) in &moves {
            self.moved.entry((c.id.clone(), from.clone())).or_default().push(Moved {
                generation: self.generation,
                revision: c.revision,
                to: to.clone(),
            });
            self.note_ended(c, from, now);
            self.note_ended(c, to, now);
            if let Some(mark) = self.recovered.remove(&(c.id.clone(), Some(from.clone()))) {
                self.note_recovery(&c.id, Some(to.clone()), mark);
            }
            let Some(moved) = self.cooldowns.remove(&(c.id.clone(), from.clone())) else {
                continue;
            };
            let key = (c.id.clone(), to.clone());
            let merged = match self.cooldowns.remove(&key) {
                Some(existing) => merge_cooldowns(existing, moved, now),
                None => moved,
            };
            self.cooldowns.insert(key, merged);
        }
        !moves.is_empty()
    }

    /// Go `clearDisabledCooldownStates` (v8.0.67 9d7d012b): drops every cooldown of a
    /// disabled credential, and of a credential whose cooling the policy disables keeps
    /// only live forced cooldowns, reduced to their forced portion. Returns whether
    /// anything changed.
    pub fn clear_disabled(
        &mut self,
        credentials: &[std::sync::Arc<Credential>],
        policy: &Policy,
        now: Instant,
    ) -> bool {
        let mut changed = false;
        self.cooldowns.retain(|(id, _), s| {
            let Some(c) = credentials.iter().find(|c| c.id == *id) else {
                return true;
            };
            if !c.disabled && !policy.cooling_disabled(c) {
                return true;
            }
            let before = (s.deadline, s.trust, s.quota);
            let keep = !c.disabled && s.keep_forced_portion(now);
            changed |= !keep || before != (s.deadline, s.trust, s.quota);
            keep
        });
        changed
    }

    pub fn reconcile(&mut self, credentials: &[std::sync::Arc<Credential>]) {
        self.cooldowns
            .retain(|(id, _), _| credentials.iter().any(|c| c.id == *id));
        self.recovered
            .retain(|(id, _), _| credentials.iter().any(|c| c.id == *id));
        self.moved.retain(|(id, _), _| credentials.iter().any(|c| c.id == *id));
        // A session bound to a removed credential fails until its binding expires (or the
        // credential returns under the same ID) instead of moving.
        let rebind = &self.rebind;
        let keep = |id: &str, model: &str| rebind.never_canonical(model) || credentials.iter().any(|c| c.id == id);
        self.affinity.retain(keep);
        self.lcp.retain(keep);
        self.probes.retain(|id, _| credentials.iter().any(|c| c.id == *id));
        self.lcp_released
            .retain(|id, _| credentials.iter().any(|c| c.id == *id));
        self.rejected.retain(|id, _| credentials.iter().any(|c| c.id == *id));
        self.claude_renewal.retain(|id, (old, _)| {
            credentials.iter().any(|c| {
                c.id == *id
                    && c.provider == "claude"
                    && crate::providers::oauth::refresh_token(old) == crate::providers::oauth::refresh_token(c)
            })
        });
    }
}

/// Go `ErrorCodeForceCooldown`: what a forced hold that outlived its 401 is called.
const FORCE_COOLDOWN: &str = "force_cooldown";

/// A saved 401 record as new tokens leave it ([`Scheduler::clear_unauthorized`]): no
/// status, and error text that named the 401 names the forced hold instead. Restored
/// with `forced_only`, so only its forced deadline counts.
pub(crate) fn answered_record(record: &crate::persistence::cooldown::Record) -> crate::persistence::cooldown::Record {
    let mut record = record.clone();
    let credential_wide = record.model.trim().is_empty();
    let error = record.last_error.get_or_insert_with(Default::default);
    error.http_status = 0;
    if names_unauthorized(0, &error.message.to_ascii_lowercase(), credential_wide) {
        error.message = FORCE_COOLDOWN.into();
    }
    if names_unauthorized(0, &record.reason.to_ascii_lowercase(), credential_wide) {
        record.reason = FORCE_COOLDOWN.into();
    }
    record
}

/// Whether a cooldown's status and lowercased error text name an authorization failure
/// that new tokens answer ([`Scheduler::clear_unauthorized`]). Model keys match like Go
/// `clearUnauthorizedModelStates` (a 401, or "unauthorized" in the status message, which
/// is the error here); the credential-wide key like `isUnauthorizedError`. Go also
/// matches the error code `unauthorized`, which cooldowns do not keep.
pub(crate) fn names_unauthorized(status: u16, error: &str, credential_wide: bool) -> bool {
    status == 401
        || error.contains("status 401")
        || error.contains("401 unauthorized")
        || (!credential_wide && error.contains("unauthorized"))
}

/// The key a cooldown kept under model key `key` moves to now
/// ([`Scheduler::migrate_model_keys`]), or `None` when it stays: only to a spelling that
/// is the same name under Go's `strings.ToLower` and that `key_of` maps to itself.
pub(crate) fn migrated_key(key: &str, key_of: impl Fn(&str) -> String) -> Option<String> {
    use crate::text::GoStr;
    let key = canonical_model(key);
    if key.is_empty() {
        return None;
    }
    let to = canonical_model(&key_of(key)).to_owned();
    (!to.is_empty() && to != key && to.go_lower() == key.go_lower() && canonical_model(&key_of(&to)) == to)
        .then_some(to)
}

/// Two cooldowns of one key after a migration (Go `mergeModelState`): the entry with
/// the later deadline keeps its provenance, quota kind and evidence, which belong to that
/// deadline; the forced deadline, backoff level and dispatch watermark keep the most of
/// both, so neither is shortened. A live probe reservation is protection, not
/// provenance: the later-ending one stays, with the newer of the two generations, so
/// the deadline owner never frees it and an older lease cannot answer it (#95).
fn merge_cooldowns(a: Cooldown, b: Cooldown, now: Instant) -> Cooldown {
    let (mut owner, other) = if b.deadline > a.deadline { (b, a) } else { (a, b) };
    owner.force_until = owner.force_until.max(other.force_until);
    owner.level = owner.level.max(other.level);
    owner.recorded = owner.recorded.max(other.recorded);
    owner.trust.window = owner.trust.window.max(other.trust.window);
    let live = |t: &Trust| t.probe.filter(|p| *p > now);
    if let Some(held) = live(&other.trust).filter(|p| live(&owner.trust).is_none_or(|own| p > &own)) {
        owner.trust.probe = Some(held);
        let (g, o) = (owner.trust.generation, other.trust.generation);
        if (o.wrapping_sub(g) as i32) > 0 {
            owner.trust.generation = o;
        }
    }
    if let Some(force) = owner.live_force(now) {
        owner.deadline = owner.deadline.max(force);
    }
    owner
}

/// Time left until a bounded cooldown's stated reset, while it is ahead.
fn recover_after(s: &Cooldown, now: Instant) -> Option<Duration> {
    let stated = s
        .trust
        .stated
        .filter(|r| s.trust.bounded && *r > now && *r > s.deadline)?;
    Some(stated - now)
}

/// One active cooldown for management views (additive read API). `model` is empty for
/// a credential-wide cooldown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownState {
    pub model: String,
    /// Until the next attempt (zero once a bounded window ended and the next request
    /// probes the account).
    pub remaining: Duration,
    /// Until the upstream's stated reset, when the bound cut it (cliproxy-rs only).
    pub recover_in: Option<Duration>,
    pub level: u32,
    pub status: u16,
    pub quota: bool,
}

impl Scheduler {
    /// Unexpired cooldowns of one credential, model keys sorted, credential-wide first.
    pub(crate) fn cooldowns_of(&self, id: &str, now: Instant) -> Vec<CooldownState> {
        let mut out: Vec<CooldownState> = self
            .cooldowns
            .iter()
            .filter(|((cid, _), s)| cid == id && (s.deadline > now || recover_after(s, now).is_some()))
            .map(|((_, model), s)| CooldownState {
                model: model.clone(),
                remaining: s.deadline.saturating_duration_since(now),
                recover_in: recover_after(s, now),
                level: s.level,
                status: s.status,
                quota: s.quota,
            })
            .collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// Clears every cooldown of one credential; returns the model keys that had one.
    pub(crate) fn reset_cooldowns(&mut self, id: &str) -> Vec<String> {
        let mut models: Vec<String> = self
            .cooldowns
            .keys()
            .filter(|(cid, model)| cid == id && !model.is_empty())
            .map(|(_, model)| model.clone())
            .collect();
        models.sort();
        self.cooldowns.retain(|(cid, _), _| cid != id);
        self.note_recovery(id, None, self.dispatched);
        // A reset credential is probed again under `soonest-reset`; affinity is kept.
        self.probes.remove(id);
        models
    }

    /// The unauthorized part of Go `BindCodexSIWC`: the 401 cooldowns of one
    /// credential are dropped, except that a quota block still live under one stays, as
    /// a quota cooldown again with its quota reason (Go clears only `LastError` and keeps
    /// the retry time), and a live forced deadline stays as exactly its forced portion
    /// (Go v8.1.19 `clearUnauthorizedModelStates`, #261): an operator's
    /// `*-and-cooldown` rule forced it, and new tokens do not answer a rule. Returns
    /// whether anything changed.
    pub(crate) fn clear_unauthorized(&mut self, id: &str, now: Instant) -> bool {
        self.rejected.remove(id);
        let mut changed = false;
        self.cooldowns.retain(|(cid, model), c| {
            let error = c.error.to_ascii_lowercase();
            if cid != id || !names_unauthorized(c.status, &error, model.is_empty()) {
                return true;
            }
            changed = true;
            let Some((end, kind)) = c.quota_block(now) else {
                let forced = c.keep_forced_portion(now);
                if forced {
                    // Go clears `LastError` and names the hold in the status message, so
                    // nothing reads the kept hold as a refused token.
                    c.status = 0;
                    if names_unauthorized(0, &error, model.is_empty()) {
                        c.error = FORCE_COOLDOWN.into();
                    }
                }
                return forced;
            };
            c.quota = true;
            c.quota_kind = Some(kind);
            c.quota_under = None;
            c.deadline = c.deadline.max(end);
            c.status = kind.status;
            // Go clears `LastError` and puts the quota reason in a status message that
            // names the failure.
            if error.contains("unauthorized") {
                c.error = kind.reason.into();
            }
            true
        });
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The quota a recovery keeps under a 401 survives a restore while serving (a saved
    /// record is the 401's alone) and keeps its own kind: a Cloudflare challenge that
    /// answered 429 stays one, and a credential-wide quota that reached a model's 401
    /// keeps the quota's status. Error text that does not name the 401 stays.
    #[test]
    fn a_quota_under_a_401_keeps_its_kind_through_restore_and_recovery() {
        let (c, d) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let (start, wall) = (Instant::now(), SystemTime::now());
        let unauthorized = |text: &str| Outcome::Failure(ExecError::local(401, FailureScope::Credential, text));
        let mut challenge = ExecError::local(429, FailureScope::Model, "<title>Just a moment...</title> cloudflare");
        challenge.retry_after = Some(secs(2 * H));
        let mut s = Scheduler::default();
        s.record(&c, "restored", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
        s.record(&c, "cloudflare", &Outcome::Failure(challenge), &p, start);
        s.record(&c, "plain", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
        s.record(&d, "sibling", &unauthorized("unauthorized"), &p, start);
        // Inside the challenge's 10s cooldown.
        let answered = start + secs(2);
        for model in ["restored", "cloudflare"] {
            s.record(&c, model, &unauthorized("unauthorized"), &p, answered);
        }
        s.record(&c, "plain", &unauthorized("status 401"), &p, answered);
        s.record(
            &d,
            "other",
            &hinted(FailureScope::Credential, secs(2 * H)),
            &p,
            answered,
        );
        assert!(
            entry(&s, &d, "sibling").quota,
            "the credential-wide quota reached the 401"
        );
        let restored = s
            .records(&c, answered, wall)
            .into_iter()
            .find(|r| r.model == "restored")
            .unwrap();
        assert!(!restored.quota.exceeded, "the saved record is the 401's");
        assert!(s.restore(&c, &restored, true, Duration::ZERO, answered, wall));
        let cases = [
            (&c, "restored", "quota"),
            (&c, "cloudflare", "cloudflare challenge"),
            (&c, "plain", "status 401"),
            (&d, "sibling", "credential_quota"),
        ];
        let blocked: Vec<_> = cases.iter().map(|(x, m, _)| s.wait(x, m, answered)).collect();
        assert!(s.clear_unauthorized("a", answered));
        assert!(s.clear_unauthorized("b", answered));
        for (x, model, error) in cases {
            let e = entry(&s, x, model);
            assert_eq!((e.quota, e.status, e.error.as_str()), (true, 429, error), "{model}");
        }
        let after: Vec<_> = cases.iter().map(|(x, m, _)| s.wait(x, m, answered)).collect();
        assert_eq!(after, blocked, "each stays blocked until the same time");
        assert!(after.iter().all(Option::is_some));
    }

    /// Authorization recovery clears only relevant model or credential blocks.
    /// Other error causes and other credentials retain their cooldowns.
    #[test]
    fn authorization_recovery_clears_only_matching_credential_and_error_categories() {
        let now = Instant::now();
        let cooldown = |status: u16, error: &str| Cooldown {
            deadline: now + Duration::from_secs(600),
            level: 0,
            status,
            quota: false,
            error: error.into(),
            since: SystemTime::now(),
            credential: false,
            trust: Trust::default(),
            quota_kind: None,
            quota_under: None,
            recorded: 0,
            ended: None,
            signals: Default::default(),
            signals_account: String::new(),
            force_until: None,
        };
        let mut s = Scheduler::default();
        for (id, model, c) in [
            ("a", "401", cooldown(401, "upstream said no")),
            ("a", "403-text", cooldown(403, "unauthorized operation")),
            ("a", "403", cooldown(403, "forbidden")),
            ("a", "", cooldown(403, "unauthorized operation")),
            ("b", "401", cooldown(401, "upstream said no")),
        ] {
            s.cooldowns.insert((id.into(), model.into()), c);
        }
        assert!(s.clear_unauthorized("a", now));
        let mut left: Vec<_> = s.cooldowns.keys().map(|(id, m)| (id.as_str(), m.as_str())).collect();
        left.sort();
        assert_eq!(left, [("a", ""), ("a", "403"), ("b", "401")]);
        for (status, error) in [(401, "x"), (403, "Status 401: revoked"), (403, "HTTP 401 Unauthorized")] {
            s.cooldowns.insert(("a".into(), String::new()), cooldown(status, error));
            assert!(s.clear_unauthorized("a", now), "{status} {error}");
            assert!(
                !s.cooldowns.contains_key(&("a".into(), String::new())),
                "{status} {error}"
            );
        }
        assert!(!s.clear_unauthorized("a", now), "nothing left to clear");
    }

    /// Go keeps `ModelState.Quota` when a 401 lands on a model under a live quota, and
    /// the SIWC recovery keeps that block (with its quota reason) while it lasts: the
    /// model is not freed early. A quota that ended before the recovery goes with the 401.
    #[test]
    fn a_401_over_a_live_quota_keeps_the_quota_through_recovery() {
        let c = cred("a", serde_json::json!({}));
        let start = Instant::now();
        let unauthorized = Outcome::Failure(ExecError::local(401, FailureScope::Credential, "unauthorized"));
        // Go's own cooldowns (the 401 replaces the entry) and a bounded window (the
        // window stands and takes the 401's error).
        for (cap, replaced) in [(Duration::ZERO, 401), (Policy::default().max_trusted_cooldown, 429)] {
            let p = Policy {
                max_trusted_cooldown: cap,
                ..Policy::default()
            };
            let mut s = Scheduler::default();
            s.record(&c, "long", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
            s.record(&c, "short", &hinted(FailureScope::Model, secs(MIN)), &p, start);
            let answered = start + secs(MIN / 2);
            s.record(&c, "long", &unauthorized, &p, answered);
            s.record(&c, "short", &unauthorized, &p, answered);
            assert_eq!(entry(&s, &c, "long").status, replaced, "{cap:?}");
            let blocked = s.wait(&c, "long", answered);
            let bind = start + secs(5 * MIN);
            assert!(s.clear_unauthorized("a", bind), "{cap:?}");
            let long = entry(&s, &c, "long");
            assert_eq!(
                (long.quota, long.status, long.error.as_str()),
                (true, 429, "quota"),
                "{cap:?}"
            );
            assert_eq!(
                s.wait(&c, "long", bind),
                blocked.map(|b| b - (bind - answered)),
                "{cap:?}: still blocked until the same time"
            );
            assert!(s.wait(&c, "long", bind).is_some_and(|w| w > secs(30 * MIN)), "{cap:?}");
            assert_eq!(s.wait(&c, "short", bind), None, "{cap:?}: its quota had ended");
        }
    }

    /// #261: a forced cooldown (a `*-and-cooldown` rule) belongs to the operator's rule,
    /// not to the refused token, so authorization recovery after new tokens keeps its
    /// live forced portion (Go v8.1.19 `clearUnauthorizedModelStates`). That covers a
    /// rule that matched the 401 itself and an ordinary 401 that landed on a live forced
    /// cooldown. An ordinary 401 still clears, and a second recovery changes nothing.
    #[test]
    fn authorization_recovery_keeps_a_live_forced_portion() {
        let rule = serde_json::json!([
            {"status": 401, "match": ["policy hold"], "action": "continue-and-cooldown"},
            {"status": 503, "match": ["maintenance"], "action": "stop-and-cooldown"},
        ]);
        let c = cred("a", serde_json::json!({"request_scoped_errors": rule}));
        let p = Policy::default();
        let (start, wall) = (Instant::now(), SystemTime::now());
        let fail = |status: u16, text: &str| Outcome::Failure(ExecError::local(status, FailureScope::Model, text));
        let mut s = Scheduler::default();
        // The rule matched the 401: forced for the 401's 30 minutes.
        s.record(&c, "held", &fail(401, "policy hold"), &p, start);
        // A forced 503 (one minute), then an ordinary 401 on the same model.
        s.record(&c, "maintained", &fail(503, "maintenance"), &p, start);
        s.record(&c, "maintained", &fail(401, "unauthorized"), &p, start);
        // An ordinary 401 alone.
        s.record(&c, "plain", &fail(401, "unauthorized"), &p, start);
        assert_eq!(s.wait(&c, "held", start), Some(secs(30 * MIN)));
        assert_eq!(s.wait(&c, "maintained", start), Some(secs(30 * MIN)));
        assert_eq!(entry(&s, &c, "maintained").status, 401);

        let refreshed = start + secs(10);
        assert!(s.clear_unauthorized("a", refreshed));
        assert_eq!(
            s.wait(&c, "held", refreshed),
            Some(secs(30 * MIN - 10)),
            "the rule's forced deadline stands"
        );
        assert_eq!(
            s.wait(&c, "maintained", refreshed),
            Some(secs(50)),
            "only the forced 503 portion remains"
        );
        assert_eq!(s.wait(&c, "plain", refreshed), None, "an ordinary 401 clears");
        // A kept hold no longer reads as a refused token (Go clears `LastError`).
        let kept: Vec<_> = ["held", "maintained"]
            .iter()
            .map(|m| (entry(&s, &c, m).status, entry(&s, &c, m).error.as_str()))
            .collect();
        assert_eq!(kept, [(0, "policy hold"), (0, "force_cooldown")]);
        let saved: Vec<_> = s
            .records(&c, refreshed, wall)
            .into_iter()
            .map(|r| (r.model, r.force_cooldown_until))
            .collect();
        assert_eq!(
            saved,
            [
                ("held".to_owned(), Some(wall + secs(30 * MIN - 10))),
                ("maintained".to_owned(), Some(wall + secs(50))),
            ],
            "the forced portions are saved as forced"
        );
        assert!(!s.clear_unauthorized("a", refreshed), "nothing more to clear");
        // Once the forced portion ends, the entry no longer blocks.
        let ended = start + secs(61);
        assert_eq!(s.wait(&c, "maintained", ended), None);
    }

    /// #261: restoring an answered saved hold (forced only) onto a live cooldown of the
    /// same key adds only its forced deadline; the live failure keeps its own status and
    /// error, so a later recovery still recognizes a live 401.
    #[test]
    fn a_forced_only_restore_keeps_the_live_failure() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(401, FailureScope::Model, "unauthorized")),
            &p,
            now,
        );
        let saved = crate::persistence::cooldown::Record {
            auth_id: "a".into(),
            model: "m".into(),
            next_retry_after: Some(wall + secs(H)),
            force_cooldown_until: Some(wall + secs(H)),
            force_cooldown_evaluated: true,
            last_error: Some(crate::persistence::cooldown::LastError {
                message: "unauthorized".into(),
                http_status: 401,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(s.restore_with(&c, &answered_record(&saved), false, secs(H), now, wall, true));
        let live = entry(&s, &c, "m");
        assert_eq!((live.status, live.error.as_str()), (401, "unauthorized"));
        assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
        // New tokens answer the live 401; the saved hold's forced deadline stays.
        assert!(s.clear_unauthorized("a", now));
        assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
        assert_eq!(entry(&s, &c, "m").status, 0);
        // A live quota whose deadline the longer saved hold takes over loses the quota
        // evidence that belonged to its own deadline; a shorter hold leaves it.
        s.record(&c, "q", &hinted(FailureScope::Model, secs(MIN)), &p, now);
        let quota = s.cooldowns.get_mut(&("a".to_owned(), "q".to_owned())).unwrap();
        quota
            .signals
            .insert("anthropic-ratelimit-unified-status".into(), "rejected".into());
        quota.signals_account = "account".into();
        let hold = |until: u64| crate::persistence::cooldown::Record {
            model: "q".into(),
            next_retry_after: Some(wall + secs(until)),
            force_cooldown_until: Some(wall + secs(until)),
            ..saved.clone()
        };
        assert!(s.restore_with(&c, &answered_record(&hold(MIN / 2)), false, secs(H), now, wall, true));
        assert!(!entry(&s, &c, "q").signals.is_empty(), "the quota's deadline stands");
        assert!(s.restore_with(&c, &answered_record(&hold(H)), false, secs(H), now, wall, true));
        let q = entry(&s, &c, "q");
        assert!(q.signals.is_empty() && q.signals_account.is_empty());
        assert_eq!(s.wait(&c, "q", now), Some(secs(H)));
    }

    fn tag<'a>(creds: &[&'a Credential]) -> Vec<(&'a Credential, &'static str)> {
        creds.iter().map(|c| (*c, "claude")).collect()
    }

    fn cred(id: &str, extra: Value) -> Credential {
        let mut metadata = extra.as_object().unwrap().clone();
        metadata.insert("type".into(), "claude".into());
        Credential::from_file(Path::new("/mock"), &Path::new("/mock").join(id), metadata).unwrap()
    }

    fn selection(model: &str) -> Selection {
        Selection {
            provider: "claude".into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn routing_configuration_normalizes_supported_names_defaults_and_negative_limits() {
        for (raw, expected) in [
            (" WRR ", Strategy::WeightedRoundRobin),
            ("weightedroundrobin", Strategy::WeightedRoundRobin),
            ("weighted-round-robin", Strategy::WeightedRoundRobin),
            (" FF", Strategy::FillFirst),
            ("fillfirst", Strategy::FillFirst),
            ("fill-first", Strategy::FillFirst),
            ("soonest-reset", Strategy::SoonestReset),
            (" Reset-First ", Strategy::SoonestReset),
            ("resetfirst", Strategy::SoonestReset),
            ("", Strategy::SoonestReset),
            (" ", Strategy::SoonestReset),
            ("round-robin", Strategy::RoundRobin),
            ("anything", Strategy::RoundRobin),
        ] {
            assert_eq!(
                normalize(RawRouting {
                    strategy: raw,
                    ..Default::default()
                })
                .strategy,
                expected
            );
        }
        for (ttl, seconds) in [
            ("", 3600),
            ("bad", 3600),
            ("-1h", 3600),
            ("0", 3600),
            ("0.5s", 1),
            ("0.0000000001s", 3600),
            ("1h30m", 5400),
            (" 2m ", 120),
        ] {
            assert_eq!(
                normalize(RawRouting {
                    session_affinity_ttl: ttl,
                    ..Default::default()
                })
                .session_affinity_ttl,
                Duration::from_secs(seconds),
                "{ttl}"
            );
        }
        let policy = normalize(RawRouting {
            request_retry: -1,
            max_retry_credentials: -5,
            max_retry_interval: -3,
            session_affinity_subagents: Some(false),
            ..Default::default()
        });
        assert_eq!(policy.request_retry, 0);
        assert_eq!(policy.max_retry_credentials, 0);
        assert_eq!(policy.max_retry_interval, Duration::ZERO);
        assert!(policy.session_affinity_subagents, "ignored when affinity disabled");
        assert!(
            !normalize(RawRouting {
                session_affinity: true,
                session_affinity_subagents: Some(false),
                ..Default::default()
            })
            .session_affinity_subagents
        );
        assert!(
            normalize(RawRouting {
                session_affinity: true,
                ..Default::default()
            })
            .session_affinity_subagents
        );
    }

    #[test]
    fn duration_configuration_accepts_saved_units_fractions_and_refuses_overflow() {
        for (raw, expected) in [
            ("1h2m3.4s", 3_723_400_000_000),
            (".5s", 500_000_000),
            ("+1.000000001s", 1_000_000_001),
            ("1.s", 1_000_000_000),
            ("1µs2μs3us", 6000),
            ("0.3333333333333333333h", 1_200_000_000_000),
            ("0.100000000000000000000h", 360_000_000_000),
            ("-9223372036854775808ns", i64::MIN),
            ("9223372036854775807ns", i64::MAX),
            ("0.9ns", 0),
        ] {
            assert_eq!(crate::config::parse_duration(raw), Some(expected), "{raw}");
        }
        for raw in [
            "1d",
            ".s",
            "1",
            "1h 2m",
            "1s-2s",
            "1e3s",
            "9223372036854775808ns",
            "-9223372036854775809ns",
        ] {
            assert_eq!(crate::config::parse_duration(raw), None, "{raw}");
        }
    }

    #[test]
    fn rotation_tracks_previous_identity_and_provider_model_keys() {
        let a = cred("a", serde_json::json!({}));
        let b = cred("b", serde_json::json!({}));
        let c = cred("c", serde_json::json!({}));
        let p = Policy::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        assert_eq!(s.pick(&tag(&[&c, &b, &a]), &selection("m"), &p, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&a, &c]), &selection("m"), &p, now).unwrap().id, "c");
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&a, &b]), &selection("other"), &p, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&a, &b]), &selection("m(high)"), &p, now).unwrap().id, "b");
    }

    #[test]
    fn smooth_weights_keep_signed_credits_across_temporary_exclusions() {
        let a = cred("a", serde_json::json!({"weight":5}));
        let b = cred("b", serde_json::json!({"weight":1}));
        let c = cred("c", serde_json::json!({"weight":1}));
        let p = Policy {
            strategy: Strategy::WeightedRoundRobin,
            ..Default::default()
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        let picks: Vec<_> = (0..7)
            .map(|_| {
                s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now)
                    .unwrap()
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(picks, ["a", "a", "b", "a", "c", "a", "a"]);
        let mut s = Scheduler::default();
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&b, &c]), &selection("m"), &p, now).unwrap().id, "b");
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "c");
        for v in [
            serde_json::json!(0),
            serde_json::json!(-3),
            serde_json::json!(1_000_001),
            serde_json::json!(1.5),
            serde_json::json!("bad"),
        ] {
            assert!(!s.admits(&cred("off", serde_json::json!({"weight":v})), &p));
        }
        assert_eq!(weight(&cred("max", serde_json::json!({"weight":1_000_000}))), 1_000_000);
        assert_eq!(weight(&cred("float", serde_json::json!({"weight":2.0}))), 2);
    }

    #[test]
    fn affinity_beats_recovered_priority_until_unusable_or_expired() {
        let low = cred("a", serde_json::json!({"priority":-1}));
        let high = cred("b", serde_json::json!({"priority":9}));
        let p = Policy {
            strategy: Strategy::FillFirst,
            session_affinity: true,
            session_affinity_ttl: Duration::from_secs(10),
            ..Default::default()
        };
        let sel = Selection {
            session: Some("session".into()),
            ..selection("m")
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        assert_eq!(s.pick(&tag(&[&low]), &sel, &p, now).unwrap().id, "a");
        assert_eq!(
            s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(5))
                .unwrap()
                .id,
            "a"
        );
        assert_eq!(
            s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(15))
                .unwrap()
                .id,
            "b"
        );
        assert_eq!(
            s.pick(&tag(&[&low]), &sel, &p, now + Duration::from_secs(16))
                .unwrap()
                .id,
            "a"
        );
        assert_eq!(s.pick(&tag(&[&low, &high]), &selection("m"), &p, now).unwrap().id, "b");
    }

    fn never_policy(ttl: u64) -> Policy {
        Policy {
            strategy: Strategy::FillFirst,
            session_affinity: true,
            session_affinity_rebind: Rebind::Never,
            session_affinity_ttl: Duration::from_secs(ttl),
            ..Default::default()
        }
    }

    /// #97: `session-affinity-rebind-on` reads `never` (any case) only with affinity on;
    /// empty, `any`, Go's unimplemented `quota` and anything else keep the default.
    #[test]
    fn rebind_on_reads_never_only_with_affinity() {
        let read = |affinity, raw| {
            normalize(RawRouting {
                session_affinity: affinity,
                session_affinity_rebind_on: raw,
                ..Default::default()
            })
            .session_affinity_rebind
                == Rebind::Never
        };
        assert!(read(true, "never"));
        assert!(read(true, " NEVER "));
        assert!(!read(false, "never"), "ignored without affinity");
        for other in ["", "any", "quota", "sometimes"] {
            assert!(!read(true, other), "{other}");
        }
        assert_eq!(Policy::default().session_affinity_rebind, Rebind::Any);
    }

    /// #97: under `never`, a session whose account is unavailable (cooling, exhausted,
    /// disabled or already tried: absent from the candidates) is refused and stays
    /// bound; a failure keeps the binding; once the account is back the session resumes
    /// on it. The default policy moves the same session.
    #[test]
    fn never_refuses_instead_of_moving_and_keeps_the_binding() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let sel = Selection {
            session: Some("s1".into()),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let p = never_policy(60);
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &p, now).unwrap().id, "a");
        let failure = Outcome::Failure(ExecError::local(429, FailureScope::Credential, "quota"));
        s.session_result(&a, &sel, &failure, &p, None, now);
        for candidates in [vec![&b], vec![]] {
            assert_eq!(
                s.pick_session(&tag(&candidates), &sel, &p, &ranks, now).unwrap_err(),
                NoPick::Bound("a".into())
            );
        }
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &p, now).unwrap().id, "a", "resumes");
        // Another session is unaffected and an empty pool without a binding is empty.
        let other = Selection {
            session: Some("s2".into()),
            ..selection("m")
        };
        assert_eq!(s.pick(&tag(&[&b]), &other, &p, now).unwrap().id, "b");
        assert_eq!(
            s.pick_session(&[], &selection("m"), &p, &ranks, now).unwrap_err(),
            NoPick::Empty
        );

        let any = Policy {
            session_affinity_rebind: Rebind::Any,
            ..p.clone()
        };
        let mut s = Scheduler::default();
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &any, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&b]), &sel, &any, now).unwrap().id, "b", "default moves");
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &any, now).unwrap().id, "b");
        assert_eq!(s.pick_session(&[], &sel, &any, &ranks, now).unwrap_err(), NoPick::Empty);
    }

    /// #97: a refused request does not refresh the binding, so it expires one TTL after
    /// the last pick its account served; after that the session picks afresh.
    #[test]
    fn never_binding_expires_one_ttl_after_its_last_served_pick() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let sel = Selection {
            session: Some("s1".into()),
            ..selection("m")
        };
        let p = never_policy(10);
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &p, now).unwrap().id, "a");
        for at in [5, 9] {
            assert!(s.pick(&tag(&[&b]), &sel, &p, now + secs(at)).is_none(), "{at}s");
        }
        assert_eq!(
            s.pick(&tag(&[&b]), &sel, &p, now + secs(10)).unwrap().id,
            "b",
            "expired"
        );
        assert_eq!(
            s.pick(&tag(&[&a, &b]), &sel, &p, now + secs(11)).unwrap().id,
            "b",
            "rebound"
        );
    }

    /// #97: removing the bound credential, or resetting its cooldowns, keeps the
    /// binding under `never` (the default drops it); a credential that returns under the
    /// same ID serves its sessions again.
    #[test]
    fn never_keeps_bindings_of_removed_and_reset_credentials() {
        use std::sync::Arc;
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let sel = Selection {
            session: Some("s1".into()),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let p = never_policy(60);
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &p, now).unwrap().id, "a");
        s.reconcile(&[Arc::new(b.clone())]);
        s.reset("a");
        assert_eq!(
            s.pick_session(&tag(&[&b]), &sel, &p, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into())
        );
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &p, now).unwrap().id, "a", "re-added");

        let any = Policy {
            session_affinity_rebind: Rebind::Any,
            ..p.clone()
        };
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &any);
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel, &any, now).unwrap().id, "a");
        s.reconcile(&[Arc::new(b.clone())]);
        assert_eq!(
            s.pick(&tag(&[&a, &b]), &sel, &any, now).unwrap().id,
            "a",
            "fill-first, unbound"
        );
        assert!(s.affinity.get(&session_keys(&sel).unwrap().primary, now).is_some());
        s.reset("a");
        assert!(s.affinity.get(&session_keys(&sel).unwrap().primary, now).is_none());
    }

    /// #97: bindings are per model, so another model in the same session picks by the
    /// strategy and leaves the first model's binding alone. Turning `never` on or off
    /// keeps existing bindings.
    #[test]
    fn never_binds_per_model_and_toggling_it_keeps_bindings() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let session = |model: &str| Selection {
            session: Some("s1".into()),
            ..selection(model)
        };
        let any = Policy {
            session_affinity_rebind: Rebind::Any,
            ..never_policy(60)
        };
        let p = never_policy(60);
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &any);
        assert_eq!(s.pick(&tag(&[&a, &b]), &session("m"), &any, now).unwrap().id, "a");
        s.configure(&any, &p);
        assert_eq!(s.pick(&tag(&[&b]), &session("other"), &p, now).unwrap().id, "b");
        assert!(
            s.pick(&tag(&[&b]), &session("m"), &p, now).is_none(),
            "m still bound to a"
        );
        assert_eq!(s.pick(&tag(&[&a, &b]), &session("other"), &p, now).unwrap().id, "b");
        s.configure(&p, &any);
        assert_eq!(s.pick(&tag(&[&a, &b]), &session("m"), &any, now).unwrap().id, "a");
    }

    /// #97: a session bound through its own conversation alias is refused like its
    /// primary binding; forks and subagents only inherit a parent's binding, so with the
    /// parent's account unavailable they start on another account.
    #[test]
    fn never_refuses_conversation_aliases_but_not_forks_or_subagents() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = never_policy(60);
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        let parent = Selection {
            session: Some("parent".into()),
            ..selection("m")
        };
        assert_eq!(s.pick(&tag(&[&a, &b]), &parent, &p, now).unwrap().id, "a");
        let alias = Selection {
            session: Some("sess:1".into()),
            session_parent: Some("pck:conv".into()),
            ..selection("m")
        };
        assert_eq!(s.pick(&tag(&[&a, &b]), &alias, &p, now).unwrap().id, "a");
        let continued = Selection {
            session: Some("sess:2".into()),
            ..alias.clone()
        };
        assert!(s.pick(&tag(&[&b]), &continued, &p, now).is_none(), "same conversation");
        let subagent = Selection {
            session: Some("child".into()),
            session_parent: Some("parent".into()),
            ..selection("m")
        };
        let fork = Selection {
            session_fork: true,
            session: Some("forked".into()),
            ..subagent.clone()
        };
        assert_eq!(s.pick(&tag(&[&b]), &subagent, &p, now).unwrap().id, "b");
        assert_eq!(s.pick(&tag(&[&b]), &fork, &p, now).unwrap().id, "b");
    }

    /// #97: a conversation matched by its messages (no session header) is refused while
    /// its account is unavailable, and the match is per client key: another client
    /// sending the same messages is not bound to it.
    #[test]
    fn never_refuses_message_matched_conversations_per_client() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = never_policy(60);
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let lcp = |caller: &str| Selection {
            lcp: Some(std::sync::Arc::new(
                crate::gateway::lcp::Request::new("openai", body, caller).unwrap(),
            )),
            ..selection("m")
        };
        let (mine, theirs) = (lcp("client-one"), lcp("client-two"));
        let (picked, bound) = s.pick_session(&tag(&[&a, &b]), &mine, &p, &ranks, now).unwrap();
        assert_eq!((picked.id.as_str(), bound.is_some()), ("a", true));
        let failure = Outcome::Failure(ExecError::local(500, FailureScope::Credential, "boom"));
        s.session_result(&a, &mine, &failure, &p, bound.as_ref(), now);
        assert_eq!(
            s.pick_session(&tag(&[&b]), &mine, &p, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into())
        );
        assert_eq!(s.pick_session(&tag(&[&b]), &theirs, &p, &ranks, now).unwrap().0.id, "b");
        assert_eq!(
            s.pick_session(&tag(&[&a, &b]), &mine, &p, &ranks, now).unwrap().0.id,
            "a"
        );
    }

    /// #97: refused message-matched requests do not extend the pin either: it expires one
    /// TTL after its last served request, however often the client retries meanwhile.
    #[test]
    fn never_message_matched_pin_expires_despite_refusals() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = never_policy(10);
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let sel = Selection {
            lcp: Some(std::sync::Arc::new(
                crate::gateway::lcp::Request::new("openai", body, "client-one").unwrap(),
            )),
            ..selection("m")
        };
        assert_eq!(
            s.pick_session(&tag(&[&a, &b]), &sel, &p, &ranks, now).unwrap().0.id,
            "a"
        );
        for at in [3, 6, 9] {
            assert_eq!(
                s.pick_session(&tag(&[&b]), &sel, &p, &ranks, now + secs(at))
                    .unwrap_err(),
                NoPick::Bound("a".into()),
                "{at}s"
            );
        }
        assert_eq!(
            s.pick_session(&tag(&[&b]), &sel, &p, &ranks, now + secs(11))
                .unwrap()
                .0
                .id,
            "b",
            "expired"
        );
    }

    /// The policy `routing` YAML-equivalent values normalize to, with affinity on.
    fn rebind(rebind_on: &str, models: &[&str]) -> Rebind {
        let models: Vec<String> = models.iter().map(|m| (*m).to_owned()).collect();
        normalize(RawRouting {
            session_affinity: true,
            session_affinity_rebind_on: rebind_on,
            session_affinity_rebind_on_models: &models,
            ..Default::default()
        })
        .session_affinity_rebind
    }

    /// #255: `session-affinity-rebind-on-models` makes the listed route models never
    /// move, matched without a thinking suffix and ASCII case-insensitively. Unlisted
    /// models keep the global policy; the global `never` covers every model; empty
    /// entries and an empty list change nothing; without affinity it is ignored.
    #[test]
    fn rebind_on_models_names_route_models_that_never_move() {
        let listed = rebind("", &[" Claude-Opus-4-6 ", "gpt-5(high)", ""]);
        for model in [
            "claude-opus-4-6",
            "CLAUDE-OPUS-4-6",
            "claude-opus-4-6(max)",
            "gpt-5",
            "GPT-5(low)",
        ] {
            assert!(listed.never(model), "{model}");
        }
        for model in [
            "claude-sonnet-4-6",
            "team/claude-opus-4-6",
            "claude-opus-4-6-thinking",
            "",
        ] {
            assert!(!listed.never(model), "{model}: unlisted keeps the global any");
        }
        assert_eq!(listed.rule(), NeverRule::Model);
        assert_eq!(rebind("any", &["claude-opus-4-6"]), listed_only("claude-opus-4-6"));
        let global = rebind("never", &["claude-opus-4-6"]);
        assert_eq!(global, Rebind::Never, "the global never covers every model");
        assert!(global.never("claude-sonnet-4-6"));
        assert_eq!(global.rule(), NeverRule::Global);
        assert_eq!(rebind("", &["", " "]), Rebind::Any);
        assert_eq!(rebind("", &[]), Rebind::Any);
        let off = normalize(RawRouting {
            session_affinity: false,
            session_affinity_rebind_on_models: &["claude-opus-4-6".to_owned()],
            ..Default::default()
        });
        assert_eq!(off.session_affinity_rebind, Rebind::Any, "ignored without affinity");
    }

    /// #255: bindings keep their model without the thinking suffix; removal and reset
    /// check that key as it is. A listed route model whose name ends in parentheses
    /// keeps its explicit-session and message-matched bindings.
    #[test]
    fn retention_reads_binding_models_without_stripping_them_again() {
        use std::sync::Arc;
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let model = "opus(beta)(high)";
        let p = Policy {
            session_affinity_rebind: rebind("any", &[model]),
            ..affinity_policy(60)
        };
        assert!(p.session_affinity_rebind.never(model));
        let body = br#"{"messages":[{"role":"user","content":"question one"}]}"#;
        let explicit = Selection {
            session: Some("s1".into()),
            ..selection(model)
        };
        let matched = Selection {
            lcp: Some(Arc::new(
                crate::gateway::lcp::Request::new("openai", body, "client-key").unwrap(),
            )),
            ..selection(model)
        };
        for removed in [false, true] {
            let mut s = Scheduler::default();
            s.configure(&Policy::default(), &p);
            for sel in [&explicit, &matched] {
                assert_eq!(s.pick_session(&tag(&[&a, &b]), sel, &p, &ranks, now).unwrap().0.id, "a");
            }
            if removed {
                s.reconcile(&[Arc::new(b.clone())]);
            } else {
                s.reset("a");
            }
            for sel in [&explicit, &matched] {
                assert_eq!(
                    s.pick_session(&tag(&[&b]), sel, &p, &ranks, now).unwrap_err(),
                    NoPick::Bound("a".into()),
                    "removed={removed}"
                );
            }
        }
    }

    fn listed_only(model: &str) -> Rebind {
        Rebind::Models(std::sync::Arc::new([model.to_owned()].into_iter().collect()))
    }

    /// #255: a session on a listed model is refused instead of moving and keeps its
    /// binding through a failure, a credential removal and a cooldown reset, like the
    /// global `never`; the same session on an unlisted model moves and loses those
    /// bindings. The list names the route model: an alias clients request is matched,
    /// the upstream model behind it is not. Changing the list keeps every binding.
    #[test]
    fn listed_models_never_move_and_unlisted_models_still_do() {
        use std::sync::Arc;
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let ranks = |_: &Credential| Windows::default();
        let now = Instant::now();
        let session = |model: &str| Selection {
            session: Some("s1".into()),
            ..selection(model)
        };
        let (pinned, free, alias) = (session("pinned"), session("free"), session("pinned-alias"));
        let idle = Selection {
            session: Some("s2".into()),
            ..selection("free")
        };
        let p = Policy {
            session_affinity_rebind: rebind("any", &["pinned", "pinned-alias"]),
            ..affinity_policy(60)
        };
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        for sel in [&pinned, &free, &alias, &idle] {
            assert_eq!(s.pick(&tag(&[&a, &b]), sel, &p, now).unwrap().id, "a");
        }
        let failure = Outcome::Failure(ExecError::local(500, FailureScope::Credential, "upstream failure"));
        for sel in [&pinned, &alias] {
            s.session_result(&a, sel, &failure, &p, None, now);
        }
        assert_eq!(
            s.pick_session(&tag(&[&b]), &pinned, &p, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into()),
            "a listed model keeps its binding through a failure"
        );
        assert_eq!(
            s.pick_session(&tag(&[&b]), &alias, &p, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into()),
            "a listed alias is a listed route model"
        );
        assert_eq!(s.pick(&tag(&[&b]), &free, &p, now).unwrap().id, "b", "unlisted moves");
        s.session_result(&b, &free, &failure, &p, None, now);
        assert!(
            s.affinity.get(&session_keys(&free).unwrap().primary, now).is_none(),
            "an unlisted failure releases"
        );

        // Removal and a reset keep the listed models' bindings only.
        s.reconcile(&[Arc::new(b.clone())]);
        s.reset("a");
        assert_eq!(
            s.pick_session(&tag(&[&b]), &pinned, &p, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into())
        );
        assert!(s.affinity.get(&session_keys(&idle).unwrap().primary, now).is_none());

        // Listing the upstream model behind an alias does not protect the alias.
        let upstream_only = Policy {
            session_affinity_rebind: rebind("any", &["claude-opus-4-6"]),
            ..affinity_policy(60)
        };
        let routed = session("opus-alias");
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &upstream_only);
        assert_eq!(s.pick(&tag(&[&a, &b]), &routed, &upstream_only, now).unwrap().id, "a");
        assert_eq!(s.pick(&tag(&[&b]), &routed, &upstream_only, now).unwrap().id, "b");

        // Changing the list, or switching to the global never, keeps the bindings.
        let mut s = Scheduler::default();
        s.configure(&Policy::default(), &p);
        assert_eq!(s.pick(&tag(&[&a, &b]), &free, &p, now).unwrap().id, "a");
        let global = Policy {
            session_affinity_rebind: Rebind::Never,
            ..p.clone()
        };
        s.configure(&p, &global);
        assert_eq!(
            s.pick_session(&tag(&[&b]), &free, &global, &ranks, now).unwrap_err(),
            NoPick::Bound("a".into()),
            "existing global never sessions keep their binding"
        );
        s.configure(&global, &p);
        assert_eq!(s.pick(&tag(&[&a, &b]), &free, &p, now).unwrap().id, "a", "still bound");
    }

    fn affinity_policy(ttl: u64) -> Policy {
        Policy {
            strategy: Strategy::FillFirst,
            session_affinity: true,
            session_affinity_ttl: Duration::from_secs(ttl),
            ..Default::default()
        }
    }

    /// A Codex session (`codex:<id>`) on `model` for `caller`.
    fn codex_session(id: &str, model: &str, caller: &str) -> Selection {
        Selection {
            session: Some(format!("codex:{id}")),
            caller: caller.into(),
            ..selection(model)
        }
    }

    /// A Codex Guardian reviewer (or, with `guardian` false, an ordinary subagent) of
    /// `codex:<parent>` on `model` for `caller`.
    fn reviewer(parent: &str, model: &str, caller: &str, guardian: bool) -> Selection {
        Selection {
            session: Some("codex:reviewer".into()),
            session_parent: Some(format!("codex:{parent}")),
            session_guardian: guardian,
            ..codex_session("reviewer", model, caller)
        }
    }

    /// #113: a Guardian reviewer on another model inherits its parent's newest binding of
    /// the same caller whose credential can serve it; an ordinary subagent, another
    /// caller, an ineligible or expired parent binding, a reviewer with a binding of its
    /// own and `session-affinity-subagents: false` do not.
    #[test]
    fn guardian_reviewers_inherit_the_parents_newest_eligible_binding() {
        let (a, b, c) = (
            cred("a", serde_json::json!({})),
            cred("b", serde_json::json!({})),
            cred("c", serde_json::json!({})),
        );
        let p = affinity_policy(60);
        let now = Instant::now();
        let fresh = |parent_on: &[(&str, &Credential)]| {
            let mut s = Scheduler::default();
            for (i, (model, credential)) in parent_on.iter().enumerate() {
                let at = now + Duration::from_millis(i as u64);
                s.pick(&tag(&[*credential]), &codex_session("root", model, "me"), &p, at)
                    .unwrap();
            }
            s
        };
        let mut s = fresh(&[("big", &b)]);
        let pick = |s: &mut Scheduler, sel: &Selection, from: &[&Credential]| {
            s.pick(&tag(from), sel, &p, now).unwrap().id.clone()
        };
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b]),
            "b",
            "inherited"
        );
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b]),
            "b",
            "now its own"
        );
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", false), &[&a, &b]),
            "a",
            "ordinary subagent"
        );
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "intruder", true), &[&a, &b]),
            "a",
            "another caller"
        );
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &c]),
            "a",
            "parent's not eligible"
        );
        // The newest parent binding wins; an ineligible newest falls back to the older one.
        let mut s = fresh(&[("big", &b), ("medium", &c)]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b, &c]),
            "c",
            "newest"
        );
        let mut s = fresh(&[("big", &b), ("medium", &c)]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b]),
            "b",
            "newest eligible"
        );
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(
            s.pick(
                &tag(&[&a, &b]),
                &reviewer("root", "small", "me", true),
                &p,
                now + secs(61)
            )
            .unwrap()
            .id,
            "a",
            "expired"
        );
        let mut s = fresh(&[("big", &b)]);
        s.reconcile(&[std::sync::Arc::new(a.clone())]);
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b]),
            "a",
            "removed"
        );
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(pick(&mut s, &reviewer("root", "big", "me", true), &[&a]), "a");
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b]),
            "b",
            "other model"
        );
        let mut s = fresh(&[("big", &b)]);
        s.pick(&tag(&[&c]), &reviewer("root", "small", "me", true), &p, now)
            .unwrap();
        assert_eq!(
            pick(&mut s, &reviewer("root", "small", "me", true), &[&a, &b, &c]),
            "c",
            "own binding first"
        );
        let off = Policy {
            session_affinity_subagents: false,
            ..p.clone()
        };
        let mut s = fresh(&[("big", &b)]);
        assert_eq!(
            s.pick(&tag(&[&a, &b]), &reviewer("root", "small", "me", true), &off, now)
                .unwrap()
                .id,
            "a"
        );
    }

    /// #113: a named Codex agent's session key is `codex:<root>:agent:<name>`, but its
    /// Guardian reviewer names it by its thread; the reviewer still finds its binding.
    /// In a mixed pool the parent's account is inherited only when it is a candidate for
    /// the reviewer's model.
    #[test]
    fn guardian_reviewers_find_named_agents_by_thread_and_need_eligible_providers() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = affinity_policy(60);
        let now = Instant::now();
        let mut s = Scheduler::default();
        let worker = Selection {
            session: Some("codex:root:agent:worker".into()),
            session_parent: Some("codex:root".into()),
            session_thread: Some("codex:worker-thread".into()),
            caller: "me".into(),
            ..selection("big")
        };
        s.pick(&tag(&[&b]), &worker, &p, now).unwrap();
        let review = reviewer("worker-thread", "small", "me", true);
        assert_eq!(s.pick(&tag(&[&a, &b]), &review, &p, now).unwrap().id, "b");

        let mut metadata = serde_json::Map::new();
        metadata.insert("type".into(), "codex".into());
        let x = Credential::from_file(Path::new("/mock"), &Path::new("/mock").join("x"), metadata).unwrap();
        let mut s = Scheduler::default();
        let parent = Selection {
            providers: vec!["codex".into()],
            ..codex_session("root", "gpt", "me")
        };
        s.pick(&[(&x, "codex")], &parent, &p, now).unwrap();
        let claude_only = Selection {
            providers: vec!["claude".into()],
            ..reviewer("root", "small", "me", true)
        };
        assert_eq!(s.pick(&tag(&[&a]), &claude_only, &p, now).unwrap().id, "a");
        let mixed = Selection {
            session: Some("codex:reviewer-2".into()),
            providers: vec!["claude".into(), "codex".into()],
            ..reviewer("root", "small", "me", true)
        };
        assert_eq!(
            s.pick(&[(&a, "claude"), (&x, "codex")], &mixed, &p, now).unwrap().id,
            "x"
        );
    }

    /// #113: children inherit a parent binding on the same model only from their own
    /// caller; naming another caller's parent session gets an ordinary pick. A session's
    /// own conversation alias is not a parent and keeps working across callers.
    #[test]
    fn children_inherit_only_their_own_callers_parent_binding() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let p = affinity_policy(60);
        let now = Instant::now();
        for (child, kind) in [
            (reviewer("root", "big", "me", false), "subagent"),
            (
                Selection {
                    session_fork: true,
                    ..reviewer("root", "big", "me", false)
                },
                "fork",
            ),
        ] {
            let mut s = Scheduler::default();
            s.pick(&tag(&[&b]), &codex_session("root", "big", "me"), &p, now)
                .unwrap();
            let intruder = Selection {
                session: Some("codex:intruder".into()),
                caller: "intruder".into(),
                ..child.clone()
            };
            assert_eq!(
                s.pick(&tag(&[&a, &b]), &intruder, &p, now).unwrap().id,
                "a",
                "{kind}: intruder"
            );
            assert_eq!(
                s.pick(&tag(&[&a, &b]), &child, &p, now).unwrap().id,
                "b",
                "{kind}: own caller"
            );
        }
        let alias = |caller: &str| Selection {
            session: Some("sess:1".into()),
            session_parent: Some("pck:conv".into()),
            caller: caller.into(),
            ..selection("big")
        };
        let mut s = Scheduler::default();
        s.pick(&tag(&[&b]), &alias("me"), &p, now).unwrap();
        let continued = Selection {
            session: Some("sess:2".into()),
            ..alias("other")
        };
        assert_eq!(s.pick(&tag(&[&a, &b]), &continued, &p, now).unwrap().id, "b", "alias");
    }

    #[test]
    fn max_trusted_cooldown_reads_durations_seconds_and_off() {
        let read = |raw| {
            normalize(RawRouting {
                max_trusted_cooldown: raw,
                ..Default::default()
            })
            .max_trusted_cooldown
        };
        assert_eq!(read(""), Duration::from_secs(3600));
        assert_eq!(read("90m"), Duration::from_secs(5400));
        assert_eq!(read("120"), Duration::from_secs(120));
        assert_eq!(read("0"), Duration::ZERO);
        assert_eq!(read("0s"), Duration::ZERO);
        assert_eq!(read("-5"), Duration::ZERO);
        for unreadable in ["soon", "1d", "false", "1.5"] {
            assert_eq!(read(unreadable), Duration::from_secs(3600), "{unreadable}");
        }
        assert_eq!(read("3"), Duration::from_secs(10), "clamped to Go's floor");
        assert_eq!(read("2s"), Duration::from_secs(10), "clamped to Go's floor");
    }

    const H: u64 = 3600;
    const MIN: u64 = 60;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A 429 whose stated reset is `stated` from `at`.
    fn hinted(scope: FailureScope, stated: Duration) -> Outcome {
        let mut e = ExecError::local(429, scope, "usage_limit_reached");
        e.retry_after = Some(stated);
        Outcome::Failure(e)
    }

    fn unhinted(scope: FailureScope) -> Outcome {
        Outcome::Failure(ExecError::local(429, scope, "rate limited"))
    }

    fn entry<'a>(s: &'a Scheduler, c: &Credential, model: &str) -> &'a Cooldown {
        &s.cooldowns[&(c.id.clone(), model.to_owned())]
    }

    /// A stated reset six days away is trusted for one hour, then for doubling windows
    /// while the account keeps answering 429, and never past the stated reset. Success
    /// clears the escalation; `0` trusts the stated reset as Go does.
    #[test]
    fn quota_resets_are_trusted_up_to_a_doubling_bound() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let reset = start + secs(6 * 24 * H);
        for (scope, key) in [(FailureScope::Model, "m"), (FailureScope::Credential, "")] {
            let mut s = Scheduler::default();
            let mut now = start;
            for window in [1, 2, 4, 8, 16, 32, 64] {
                s.record(&c, "m", &hinted(scope, reset - now), &p, now);
                assert_eq!(s.wait(&c, "m", now), Some(secs(window * H)), "{scope:?}");
                assert_eq!(entry(&s, &c, key).trust.stated, Some(reset), "{scope:?}: stated kept");
                assert_eq!(entry(&s, &c, key).level, 0, "{scope:?}: Go's level untouched");
                now += secs(window * H);
                assert!(s.retry_eligible(&c, "m", now));
            }
            // 127 hours have passed; the next window would be 128 hours, past the reset.
            s.record(&c, "m", &hinted(scope, reset - now), &p, now);
            assert_eq!(
                s.wait(&c, "m", now),
                Some(reset - now),
                "{scope:?}: capped by the stated reset"
            );
            // The account came back early: success clears the escalation.
            let mut s = Scheduler::default();
            s.record(&c, "m", &hinted(scope, reset - start), &p, start);
            let then = start + secs(H);
            s.record(&c, "m", &hinted(scope, reset - then), &p, then);
            assert_eq!(s.wait(&c, "m", then), Some(secs(2 * H)));
            let later = start + secs(3 * H);
            s.record(&c, "m", &Outcome::Success, &p, later);
            s.record(&c, "m", &hinted(scope, reset - later), &p, later);
            assert_eq!(
                s.wait(&c, "m", later),
                Some(secs(H)),
                "{scope:?}: back to the first bound"
            );
        }
        // A reset shorter than the bound is kept as stated.
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, secs(30 * MIN)), &p, start);
        assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
        assert!(!entry(&s, &c, "m").trust.bounded);
        // `0` is Go: the whole stated reset.
        let go = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, reset - start), &go, start);
        assert_eq!(s.wait(&c, "m", start), Some(reset - start));
    }

    /// The trust count is its own: Go's no-hint backoff level neither raises the first
    /// bound nor is changed by a cut window.
    #[test]
    fn trust_count_and_go_backoff_level_are_separate() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        // No-hint 429s first: Go's level climbs (1 s, 2 s, 4 s, ...).
        let mut s = Scheduler::default();
        let mut now = Instant::now();
        for _ in 0..9 {
            s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
            now += secs(600);
        }
        assert_eq!(entry(&s, &c, "m").level, 9);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(H)), "the first bound, not 2^9 hours");
        assert_eq!(entry(&s, &c, "m").level, 9, "Go's level keeps its meaning");
        // Hinted first, then no-hint 429s after the window: Go's backoff runs from its
        // own level, and the next cut window still doubles.
        let mut s = Scheduler::default();
        let mut now = Instant::now();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        now += secs(H);
        s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(1)), "Go's first backoff step");
        now += secs(1);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(2 * H)), "the trust count survived");
    }

    /// A stated reset that lands during a cooldown the bound did not set (a 5xx, a
    /// 401, a no-hint 429 backoff) opens a bounded window instead of probing at once.
    #[test]
    fn a_reset_inside_another_cooldown_gets_the_bound() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        let first = |status: u16, scope| {
            let mut s = Scheduler::default();
            s.record(
                &c,
                "m",
                &Outcome::Failure(ExecError::local(status, scope, "earlier")),
                &p,
                start,
            );
            s
        };
        for (status, scope, earlier) in [
            (503, FailureScope::Credential, secs(60)),
            (429, FailureScope::Model, secs(1)),
        ] {
            let mut s = first(status, scope);
            assert_eq!(s.wait(&c, "m", start), Some(earlier));
            let at = start + Duration::from_millis(500);
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, at);
            assert_eq!(s.wait(&c, "m", at), Some(secs(H)), "after {status}");
            assert!(entry(&s, &c, "m").trust.bounded, "after {status}");
            // A concurrent 6-day answer inside that window neither extends nor escalates.
            let later = at + secs(60);
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, later);
            assert_eq!(s.wait(&c, "m", at), Some(secs(H)), "after {status}");
            assert_eq!(entry(&s, &c, "m").trust.window, Some(0), "after {status}");
        }
        // A longer cooldown from another cause stands, and is not marked bounded.
        let mut s = first(401, FailureScope::Credential);
        let cap = Policy {
            max_trusted_cooldown: secs(600),
            ..Policy::default()
        };
        s.record(&c, "m", &hinted(FailureScope::Model, days), &cap, start);
        assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
        assert!(!entry(&s, &c, "m").trust.bounded);
    }

    /// Inside a live bounded window, a concurrent stated reset keeps the probe deadline
    /// unless it is earlier; with the setting off Go's merge applies.
    #[test]
    fn concurrent_resets_keep_or_shorten_the_window() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let window = |s: &mut Scheduler, policy: &Policy| {
            s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), policy, start);
        };
        // A 45-minute reset at minute 30 does not push the probe to minute 75.
        let mut s = Scheduler::default();
        window(&mut s, &p);
        let at = start + secs(30 * MIN);
        s.record(&c, "m", &hinted(FailureScope::Model, secs(45 * MIN)), &p, at);
        assert_eq!(s.wait(&c, "m", start), Some(secs(H)));
        // A 30-minute reset at minute 1 moves it up to minute 31.
        let mut s = Scheduler::default();
        window(&mut s, &p);
        let at = start + secs(MIN);
        s.record(&c, "m", &hinted(FailureScope::Model, secs(30 * MIN)), &p, at);
        assert_eq!(s.wait(&c, "m", start), Some(secs(31 * MIN)));
        assert_eq!(entry(&s, &c, "m").trust.window, Some(0), "not a new window");
        // Setting off: Go keeps the later deadline.
        let go = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, secs(H)), &go, start);
        let at = start + secs(30 * MIN);
        s.record(&c, "m", &hinted(FailureScope::Model, secs(45 * MIN)), &go, at);
        assert_eq!(s.wait(&c, "m", start), Some(secs(75 * MIN)));
    }

    /// The first pick after a bounded window reserves the probe: the window keeps
    /// cooling until the probe's answer, and is never waited for by retries.
    #[test]
    fn one_probe_per_ended_window() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        for (scope, key) in [(FailureScope::Model, "m"), (FailureScope::Credential, "")] {
            let mut s = Scheduler::default();
            s.record(&c, "m", &hinted(scope, secs(6 * 24 * H)), &p, start);
            let near = start + secs(H) - secs(5);
            assert!(
                !s.retry_eligible(&c, "m", near),
                "{scope:?}: a bounded window is not waited for"
            );
            let end = start + secs(H);
            assert_eq!(s.wait(&c, "m", end), None, "{scope:?}: the probe is due");
            s.reserve_probe(&c, "m", end);
            assert_eq!(s.wait(&c, "m", end), Some(PROBE_HOLD), "{scope:?}: reserved");
            assert!(s.quota_cooling(&c, "m", end), "{scope:?}");
            assert!(!s.retry_eligible(&c, "m", end), "{scope:?}");
            // An unrelated model of the same credential waits too when the window is the
            // credential's.
            assert_eq!(s.wait(&c, "other", end).is_some(), key.is_empty(), "{scope:?}");
            // The probe's 429 opens the next window; its success would clear all.
            s.record(&c, "m", &hinted(scope, secs(5 * 24 * H)), &p, end + secs(2));
            assert_eq!(s.wait(&c, "m", end + secs(2)), Some(secs(2 * H)), "{scope:?}");
            assert_eq!(entry(&s, &c, key).trust.probe, None);
            // A cancelled probe frees the window at once; a lost one after PROBE_HOLD.
            let next = end + secs(2) + secs(2 * H);
            s.reserve_probe(&c, "m", next);
            s.record(&c, "m", &Outcome::Cancelled, &p, next + secs(1));
            assert_eq!(s.wait(&c, "m", next + secs(1)), None, "{scope:?}");
            s.reserve_probe(&c, "m", next + secs(1));
            assert_eq!(s.wait(&c, "m", next + secs(1) + PROBE_HOLD), None, "{scope:?}");
        }
        // Only bounded windows reserve: an ended Go backoff does not.
        let mut s = Scheduler::default();
        s.record(&c, "m", &unhinted(FailureScope::Model), &p, start);
        s.reserve_probe(&c, "m", start + secs(2));
        assert_eq!(s.wait(&c, "m", start + secs(2)), None);
    }

    /// A credential-wide window escalates the model keys too; when the credential
    /// recovers through a success on another model, they forget the count.
    #[test]
    fn a_success_on_another_model_clears_the_escalation() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let days = secs(6 * 24 * H);
        let mut s = Scheduler::default();
        s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
        assert_eq!(entry(&s, &c, "a").trust.window, Some(0));
        let end = start + secs(H);
        s.record(&c, "b", &Outcome::Success, &p, end);
        s.record(&c, "a", &hinted(FailureScope::Model, days), &p, end);
        assert_eq!(s.wait(&c, "a", end), Some(secs(H)), "the first bound again");
    }

    /// A probe the upstream accepted (a stream started) ends the window's question at
    /// once: the next pick goes through while the stream runs, and a later hinted 429
    /// still doubles. A credential-wide window's copies on model keys are disarmed too;
    /// a newer live window is left alone.
    #[test]
    fn an_accepted_probe_frees_the_account_and_keeps_the_count() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        let end = start + secs(H);
        // Model scope.
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
        s.reserve_probe(&c, "m", end);
        assert!(s.wait(&c, "m", end).is_some(), "reserved");
        s.accept_probe(&c, "m", end);
        assert_eq!(s.wait(&c, "m", end), None, "the next pick goes through");
        s.reserve_probe(&c, "m", end + secs(1));
        assert_eq!(s.wait(&c, "m", end + secs(1)), None, "no second reservation");
        let later = end + secs(60);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, later);
        assert_eq!(s.wait(&c, "m", later), Some(secs(2 * H)), "the count survived");
        // A live window (another model's newer one) is untouched.
        s.accept_probe(&c, "m", later + secs(1));
        assert!(entry(&s, &c, "m").trust.bounded);
        // Credential scope: B's accepted probe disarms A's copy as well.
        let mut s = Scheduler::default();
        s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
        s.reserve_probe(&c, "b", end);
        s.accept_probe(&c, "b", end);
        assert_eq!(s.wait(&c, "b", end), None);
        s.reserve_probe(&c, "a", end);
        assert_eq!(s.wait(&c, "a", end), None, "A's copy does not reserve again");
        assert_eq!(entry(&s, &c, "a").trust.window, Some(0), "count kept");
    }

    /// The credential's probe answers its window and the window's copies on model keys,
    /// not a model's own window that ended unprobed before it: that model still gets a
    /// probe of its own, after a streamed probe and after a plain success alike, and the
    /// credential probe's later success leaves that model's newer probe state alone.
    #[test]
    fn a_credential_probe_leaves_a_models_own_ended_window() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        for streamed in [true, false] {
            let mut s = Scheduler::default();
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
            let opened = start + secs(H) + secs(MIN);
            s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, opened);
            let end = opened + secs(H);
            s.reserve_probe(&c, "b", end);
            if streamed {
                s.accept_probe(&c, "b", end);
            } else {
                s.record(&c, "b", &Outcome::Success, &p, end);
            }
            s.reserve_probe(&c, "a", end);
            assert_eq!(s.wait(&c, "a", end), None, "streamed {streamed}: A's copy is answered");
            s.reserve_probe(&c, "m", end);
            assert_eq!(
                s.wait(&c, "m", end),
                Some(PROBE_HOLD),
                "streamed {streamed}: m reserves its own probe"
            );
        }
        // The credential's stream started, then m's probe was taken over by a later one
        // that was accepted too. The credential stream's success comes from an older
        // lease: it leaves m's accepted window alone, so the superseded m probe's late
        // 429 is still ignored and the later probe's success frees m.
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
        let opened = start + secs(H) + secs(MIN);
        s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, opened);
        let end = opened + secs(H);
        let credential_probe = s.reserve_probe(&c, "b", end);
        s.accept_probe_picked(&c, "b", credential_probe, end);
        let first = s.reserve_probe(&c, "m", end);
        let lapsed = end + PROBE_HOLD + secs(1);
        let second = s.reserve_probe(&c, "m", lapsed);
        assert!(credential_probe != first && first != second, "real generations");
        s.accept_probe_picked(&c, "m", second, lapsed);
        let done = lapsed + secs(1);
        s.record_picked(&c, "b", &Outcome::Success, &p, credential_probe, done);
        s.record_picked(&c, "m", &hinted(FailureScope::Model, days), &p, first, done);
        assert_eq!(s.wait(&c, "m", done), None, "no window from the superseded probe");
        s.record_picked(&c, "m", &Outcome::Success, &p, second, done + secs(1));
        assert!(
            !s.cooldowns.contains_key(&(c.id.clone(), "m".to_owned())),
            "m recovered"
        );
    }

    /// A probe whose hold lapsed was taken over by a later probe: its late 429 neither
    /// opens the next window nor touches the later probe's reservation, also once the
    /// later probe was accepted, so the later probe's success frees the account.
    #[test]
    fn a_superseded_probes_429_leaves_the_window_to_the_current_probe() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        for scope in [FailureScope::Model, FailureScope::Credential] {
            // The second probe is still unanswered, or already accepted (its stream's
            // first event arrived) when the first one's 429 comes back.
            for accepted in [false, true] {
                let mut s = Scheduler::default();
                s.record(&c, "m", &hinted(scope, days), &p, start);
                let end = start + secs(H);
                let first = s.reserve_probe(&c, "m", end);
                let lapsed = end + PROBE_HOLD + secs(1);
                let second = s.reserve_probe(&c, "m", lapsed);
                if accepted {
                    s.accept_probe_picked(&c, "m", second, lapsed);
                }
                let late = lapsed + secs(1);
                s.record_picked(&c, "m", &hinted(scope, days - secs(H)), &p, first, late);
                assert_eq!(
                    s.wait(&c, "m", late),
                    (!accepted).then(|| PROBE_HOLD - secs(1)),
                    "{scope:?}, accepted {accepted}: still the second probe's"
                );
                s.record_picked(&c, "m", &Outcome::Success, &p, second, late + secs(1));
                assert_eq!(
                    s.wait(&c, "m", late + secs(1)),
                    None,
                    "{scope:?}, accepted {accepted}: recovered"
                );
            }
        }
    }

    /// A credential-wide window that its probe's 429 renews carries its copies on model
    /// keys along, ended ones included: when the next probe recovers the account, no copy
    /// is left to ask for a probe of its own or to keep the count.
    #[test]
    fn a_renewed_credential_window_carries_its_ended_copies() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        for streamed in [true, false] {
            let mut s = Scheduler::default();
            s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
            let first_end = start + secs(H);
            s.reserve_probe(&c, "b", first_end);
            let renewed = first_end + secs(1);
            s.record(&c, "b", &hinted(FailureScope::Credential, days - secs(H)), &p, renewed);
            let second_end = renewed + secs(2 * H);
            s.reserve_probe(&c, "c", second_end);
            if streamed {
                s.accept_probe(&c, "c", second_end);
            } else {
                s.record(&c, "c", &Outcome::Success, &p, second_end);
            }
            s.reserve_probe(&c, "a", second_end);
            assert_eq!(s.wait(&c, "a", second_end), None, "streamed {streamed}: no probe for A");
            if !streamed {
                s.record(&c, "a", &hinted(FailureScope::Model, days), &p, second_end);
                assert_eq!(s.wait(&c, "a", second_end), Some(secs(H)), "the count is cleared");
            }
        }
    }

    /// Generations compare in serial-number order: a window opened just after the counter
    /// wraps is newer than a lease picked just before, and older than one picked after.
    #[test]
    fn generations_compare_across_the_wrap() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let mut s = Scheduler {
            generation: u32::MAX,
            ..Scheduler::default()
        };
        let before = s.reserve_probe(&c, "m", start);
        assert_eq!(before, u32::MAX);
        s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, start);
        assert_eq!(entry(&s, &c, "m").trust.generation, 0, "wrapped");
        let at = start + secs(MIN);
        s.record_picked(&c, "m", &Outcome::Success, &p, before, at);
        assert_eq!(s.wait(&c, "m", at), Some(secs(H - MIN)), "an older success leaves it");
        s.record_picked(&c, "m", &Outcome::Success, &p, 0, at);
        assert_eq!(s.wait(&c, "m", at), None, "a newer success ends it");
    }

    /// An earlier credential-wide reset moves up the model keys that inherited the
    /// window; an independent longer cooldown stands.
    #[test]
    fn an_earlier_credential_reset_shortens_inherited_model_windows() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let mut s = Scheduler::default();
        let support = ExecError::local(400, FailureScope::Model, "model is not supported");
        s.record(&c, "support", &Outcome::Failure(support), &p, start);
        s.record(&c, "sibling", &unhinted(FailureScope::Model), &p, start);
        s.record(&c, "a", &hinted(FailureScope::Credential, secs(6 * 24 * H)), &p, start);
        let at = start + secs(MIN);
        s.record(&c, "a", &hinted(FailureScope::Credential, secs(30 * MIN)), &p, at);
        for model in ["a", "sibling", "unrelated"] {
            assert_eq!(s.wait(&c, model, start), Some(secs(31 * MIN)), "{model}");
        }
        assert_eq!(s.wait(&c, "support", start), Some(secs(12 * H)));
    }

    /// A model's own bounded window that a credential-wide window covers keeps its own
    /// probe time: an earlier credential reset moves the credential's probe up, never
    /// the model's before its own bound, whether the credential's 429 came from another
    /// model or from that one.
    #[test]
    fn an_earlier_credential_reset_never_moves_a_models_own_probe_earlier() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        let own_end = start + secs(H);
        for failing in ["a", "m"] {
            let mut s = Scheduler::default();
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
            let opened = start + secs(30 * MIN);
            s.record(&c, failing, &hinted(FailureScope::Credential, days), &p, opened);
            let at = opened + secs(MIN);
            s.record(&c, failing, &hinted(FailureScope::Credential, secs(10 * MIN)), &p, at);
            let moved = at + secs(10 * MIN);
            assert_eq!(
                s.wait(&c, "other", moved),
                None,
                "{failing}: the credential's probe is due"
            );
            assert_eq!(
                s.wait(&c, "m", moved),
                Some(own_end - moved),
                "{failing}: m waits for its own bound"
            );
        }
    }

    /// A model's own cooldown of another cause (a 401's 30 minutes) under a bounded
    /// credential window keeps its own deadline, as Go keeps the later one: an earlier
    /// credential reset brings the credential's probe forward, never the model back
    /// before its own deadline, whether the credential's 429 came from another model or
    /// from that one.
    #[test]
    fn an_earlier_credential_reset_never_shortens_a_models_own_cooldown() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let unauthorized = Outcome::Failure(ExecError::local(401, FailureScope::Credential, "unauthorized"));
        for failing in ["a", "m"] {
            let mut s = Scheduler::default();
            s.record(&c, "m", &unauthorized, &p, start);
            assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
            let opened = start + secs(MIN);
            s.record(
                &c,
                failing,
                &hinted(FailureScope::Credential, secs(6 * 24 * H)),
                &p,
                opened,
            );
            let at = start + secs(2 * MIN);
            s.record(&c, failing, &hinted(FailureScope::Credential, secs(MIN)), &p, at);
            let moved = start + secs(3 * MIN);
            assert_eq!(
                s.wait(&c, "other", moved),
                None,
                "{failing}: the credential's probe is due"
            );
            assert_eq!(
                s.wait(&c, "m", moved),
                Some(secs(27 * MIN)),
                "{failing}: m keeps its own 30 minutes"
            );
        }
    }

    /// Provenance follows the winning deadline: the failing model's own longer bounded
    /// window keeps its flag and stated reset through a credential-wide merge.
    #[test]
    fn the_own_key_keeps_its_window_through_a_credential_merge() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        let start = Instant::now();
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
        s.record(
            &c,
            "m",
            &hinted(FailureScope::Model, days - secs(H)),
            &p,
            start + secs(H),
        );
        let own_end = start + secs(3 * H);
        let at = start + secs(H) + secs(MIN);
        s.record(&c, "m", &hinted(FailureScope::Credential, days), &p, at);
        let own = entry(&s, &c, "m");
        assert_eq!(own.deadline, own_end);
        assert!(own.trust.bounded && own.trust.stated == Some(start + days));
        s.reserve_probe(&c, "m", own_end);
        assert!(
            entry(&s, &c, "m").trust.probe.is_some(),
            "it reserves a probe at its end"
        );
    }

    /// A restore into a scheduler that already holds a later deadline keeps that
    /// entry's provenance and classification, merging the counts.
    #[test]
    fn a_restore_keeps_the_winner_trust() {
        use crate::persistence::cooldown::{Quota, Record};
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let days = secs(6 * 24 * H);
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        let live = entry(&s, &c, "m").trust;
        let shorter = Record {
            auth_id: "a".into(),
            model: "m".into(),
            next_retry_after: Some(wall + secs(10 * MIN)),
            quota: Quota {
                exceeded: true,
                reason: "quota".into(),
                next_recover_at: Some(wall + secs(10 * MIN)),
                trust_windows: Some(3),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(s.restore(&c, &shorter, true, secs(H), now, wall));
        let merged = entry(&s, &c, "m");
        assert_eq!(merged.deadline, now + secs(H));
        assert!(merged.trust.bounded && merged.trust.stated == live.stated);
        assert_eq!(merged.trust.window, Some(2), "counts merge");
        assert_eq!(merged.trust.generation, live.generation, "the live window's generation");
    }

    /// Go 35af74f9 (conductor_issue6643_test.go): a success dispatched before a live
    /// cooldown was recorded leaves it, model-keyed or credential-level, and across a
    /// restore while serving; one dispatched after it, or one without a stamp, clears it.
    #[test]
    fn a_success_dispatched_before_a_cooldown_keeps_it() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let (now, wall) = (Instant::now(), SystemTime::now());
        let g = 0;
        let quota = || hinted(FailureScope::Model, secs(H));
        // Here a credential-level 429 is the credential's quota, which no success clears;
        // the credential-level case uses a 503 with a retry hint.
        let unavailable = || {
            let mut e = ExecError::local(503, FailureScope::Model, "unavailable");
            e.retry_after = Some(secs(H));
            Outcome::Failure(e)
        };
        for (model, failure) in [("m", quota()), ("", unavailable())] {
            let mut s = Scheduler::default();
            let stale = s.dispatch();
            let failed = s.dispatch();
            s.record_dispatched(&c, model, &failure, &p, g, failed, now);
            s.record_dispatched(&c, model, &Outcome::Success, &p, g, stale, now);
            s.record_dispatched(&c, model, &Outcome::Success, &p, g, failed, now);
            assert!(s.cooling(&c, model, now), "{model:?}: the stale successes keep it");
            let after = s.dispatch();
            s.record_dispatched(&c, model, &Outcome::Success, &p, g, after, now);
            assert!(!s.cooling(&c, model, now), "{model:?}: a later dispatch clears it");

            let again = s.dispatch();
            s.record_dispatched(&c, model, &failure, &p, g, again, now);
            s.record_dispatched(&c, model, &Outcome::Success, &p, g, 0, now);
            assert!(!s.cooling(&c, model, now), "{model:?}: an unstamped success clears it");
        }
        // A skipped credential-level failure (a connection drop) still moves the
        // credential's watermark past a success dispatched before it.
        let mut s = Scheduler::default();
        let first = s.dispatch();
        s.record_dispatched(&c, "", &unavailable(), &p, g, first, now);
        let success = s.dispatch();
        let dropped = Outcome::Failure(ExecError::local(0, FailureScope::Model, "http2: client conn is closed"));
        let third = s.dispatch();
        s.record_dispatched(&c, "", &dropped, &p, g, third, now);
        s.record_dispatched(&c, "", &Outcome::Success, &p, g, success, now);
        assert!(s.cooling(&c, "", now), "the skipped failure stamped the credential");
        // Go `mergeModelState` keeps the live watermark through a restore; a cooldown
        // restored after a restart has none, and any success clears it.
        let mut s = Scheduler::default();
        let stale = s.dispatch();
        let failed = s.dispatch();
        s.record_dispatched(&c, "m", &quota(), &p, g, failed, now);
        let saved = s.records(&c, now, wall);
        assert!(s.restore(&c, &saved[0], true, Duration::ZERO, now, wall));
        s.record_dispatched(&c, "m", &Outcome::Success, &p, g, stale, now);
        assert!(s.cooling(&c, "m", now), "the restore kept the watermark");
        let mut restarted = Scheduler::default();
        assert!(restarted.restore(&c, &saved[0], true, Duration::ZERO, now, wall));
        let first = restarted.dispatch();
        restarted.record_dispatched(&c, "m", &Outcome::Success, &p, g, first, now);
        assert!(!restarted.cooling(&c, "m", now), "no watermark after a restart");
        // A credential-wide 429 stamps every sibling it extends.
        let mut s = Scheduler::default();
        let other = s.dispatch();
        s.record_dispatched(&c, "other", &quota(), &p, g, other, now);
        let stale = s.dispatch();
        let wide = s.dispatch();
        s.record_dispatched(&c, "m", &hinted(FailureScope::Credential, secs(H)), &p, g, wide, now);
        s.cooldowns.remove(&(c.id.clone(), String::new()));
        s.record_dispatched(&c, "other", &Outcome::Success, &p, g, stale, now);
        assert!(
            s.cooling(&c, "other", now),
            "the sibling carries the credential's watermark"
        );
    }

    /// #313 (Go 811425bc): a failure dispatched before its credential's last reset, a
    /// newer success or the end of a cooldown cools nothing; one dispatched after it does.
    #[test]
    fn a_failure_dispatched_before_a_recovery_cools_nothing() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let t = Instant::now();
        let later = t + secs(2 * H);
        let fail = |status, scope, text: &str| {
            let mut e = ExecError::local(status, scope, text);
            e.retry_after = (status == 429).then(|| secs(H));
            Outcome::Failure(e)
        };
        let failures = [
            fail(429, FailureScope::Model, "limit"),
            fail(429, FailureScope::Credential, "limit"),
            fail(500, FailureScope::Model, "boom"),
            fail(403, FailureScope::Credential, "forbidden"),
        ];
        type Recover = fn(&mut Scheduler, &Credential, &Policy, Instant);
        let recoveries: [(&str, Recover); 4] = [
            ("reset", |s, c, _, _| drop(s.reset(&c.id))),
            ("management reset", |s, c, _, _| drop(s.reset_cooldowns(&c.id))),
            ("newer success", |s, c, p, now| {
                let seq = s.dispatch();
                s.record_dispatched(c, "m", &Outcome::Success, p, 0, seq, now);
            }),
            // Nothing happens but time: the cooldown ends before `later`.
            ("expired", |_, _, _, _| ()),
        ];
        for (name, recover) in recoveries {
            for first in &failures {
                for late in &failures {
                    let mut s = Scheduler::default();
                    let (old, newer) = (s.dispatch(), s.dispatch());
                    s.record_dispatched(&c, "m", first, &p, 0, newer, t);
                    assert!(s.cooling(&c, "m", t));
                    // A success never ends a live credential quota, only an ended one.
                    let now = if name.contains("reset") { t } else { later };
                    recover(&mut s, &c, &p, now);
                    for _ in 0..2 {
                        s.record_dispatched(&c, "m", late, &p, 0, old, now);
                        assert!(!s.cooling(&c, "m", now), "{name}: {first:?} then {late:?}");
                    }
                    let fresh = s.dispatch();
                    s.record_dispatched(&c, "m", late, &p, 0, fresh, now);
                    assert!(s.cooling(&c, "m", now), "{name}: a later dispatch still cools");
                }
            }
        }
        // A newer success without any cooldown before it counts too, for its model only.
        for late in &failures {
            let mut s = Scheduler::default();
            let (old, other, newer) = (s.dispatch(), s.dispatch(), s.dispatch());
            s.record_dispatched(&c, "m", &Outcome::Success, &p, 0, newer, t);
            s.record_dispatched(&c, "m", late, &p, 0, old, t);
            assert!(!s.cooling(&c, "m", t), "{late:?}");
            s.record_dispatched(&c, "n", late, &p, 0, other, t);
            assert!(s.cooling(&c, "n", t), "{late:?}: says nothing about another model");
        }
    }

    /// #313: a cooldown's end fences what was dispatched while it ran, and nothing
    /// dispatched after it, whichever of those fails first.
    #[test]
    fn an_ended_cooldown_fences_only_the_dispatches_before_its_end() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (t, later) = (Instant::now(), Instant::now() + secs(2 * H));
        for scope in [FailureScope::Model, FailureScope::Credential] {
            let quota = hinted(scope, secs(H));
            let start = || {
                let mut s = Scheduler::default();
                let first = s.dispatch_to(&c, "m", 0, t);
                s.record_dispatched(&c, "m", &quota, &p, 0, first, t);
                let during = s.dispatch_to(&c, "m", 0, t);
                (s, during)
            };
            // Its end is first seen by the late result itself.
            let (mut s, during) = start();
            s.record_dispatched(&c, "m", &quota, &p, 0, during, later);
            assert!(!s.cooling(&c, "m", later), "{scope:?}");
            // Its end is first seen by the first of two later dispatches, or by one
            // without a model.
            for first in ["m", ""] {
                let (mut s, during) = start();
                s.dispatch_to(&c, first, 0, later);
                let after = s.dispatch_to(&c, "m", 0, later);
                s.dispatch_to(&c, "m", 0, later);
                s.record_dispatched(&c, "m", &quota, &p, 0, during, later);
                assert!(!s.cooling(&c, "m", later), "{scope:?} {first:?}");
                s.record_dispatched(&c, "m", &quota, &p, 0, after, later);
                assert!(
                    s.cooling(&c, "m", later),
                    "{scope:?} {first:?}: dispatched after the end"
                );
            }
        }
    }

    /// #313 controls: without a recovery between them concurrent failures act as before,
    /// and a refused token always acts.
    #[test]
    fn late_failures_without_a_recovery_and_refused_tokens_still_act() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let now = Instant::now();
        // The older failure states the longer limit, and extends the cooldown.
        let mut s = Scheduler::default();
        let (old, newer) = (s.dispatch(), s.dispatch());
        s.record_dispatched(&c, "m", &hinted(FailureScope::Model, secs(H)), &p, 0, newer, now);
        s.record_dispatched(&c, "m", &hinted(FailureScope::Model, secs(2 * H)), &p, 0, old, now);
        assert_eq!(entry(&s, &c, "m").deadline, now + secs(2 * H));
        // An older success that left the cooldown alone recovered nothing.
        let mut s = Scheduler::default();
        let (old, stale, newer) = (s.dispatch(), s.dispatch(), s.dispatch());
        s.record_dispatched(&c, "m", &hinted(FailureScope::Model, secs(H)), &p, 0, newer, now);
        s.record_dispatched(&c, "m", &Outcome::Success, &p, 0, stale, now);
        s.record_dispatched(&c, "m", &hinted(FailureScope::Model, secs(2 * H)), &p, 0, old, now);
        assert_eq!(entry(&s, &c, "m").deadline, now + secs(2 * H));
        for (status, text) in [
            (401, "unauthorized"),
            (400, r#"{"error":"invalid_grant"}"#),
            (401, "invalid_grant"),
        ] {
            let mut s = Scheduler::default();
            let (old, newer) = (s.dispatch(), s.dispatch());
            s.record_dispatched(&c, "m", &Outcome::Success, &p, 0, newer, now);
            s.reset("a");
            let refused = Outcome::Failure(ExecError::local(status, FailureScope::Credential, text));
            s.record_dispatched(&c, "m", &refused, &p, 0, old, now);
            assert!(s.cooling(&c, "m", now), "{status} {text}");
        }
    }

    /// #313: a recovery follows its model's key through a migration (#95), and the end of
    /// a restored cooldown fences only the dispatches before it.
    #[test]
    fn a_recovery_follows_a_moved_key_and_a_restored_cooldown() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut s = Scheduler::default();
        let old = s.dispatch();
        let picked = s.generation;
        let success = s.dispatch();
        s.record_dispatched(&c, "Model", &Outcome::Success, &p, picked, success, now);
        let newer = s.dispatch();
        s.record_dispatched(
            &c,
            "Model",
            &hinted(FailureScope::Model, secs(H)),
            &p,
            picked,
            newer,
            now,
        );
        assert!(s.migrate_model_keys(&c, |_| "model".into(), now));
        s.record_dispatched(
            &c,
            "Model",
            &hinted(FailureScope::Model, secs(3 * H)),
            &p,
            picked,
            old,
            now,
        );
        assert_eq!(
            entry(&s, &c, "model").deadline,
            now + secs(H),
            "the late failure adds nothing"
        );

        // Restored after a restart or while a request is in flight.
        let saved = s.records(&c, now, wall);
        for in_flight in [false, true] {
            let mut restored = Scheduler::default();
            let old = in_flight.then(|| restored.dispatch_to(&c, "model", 0, now));
            assert!(restored.restore(&c, &saved[0], true, Duration::ZERO, now, wall));
            let later = now + secs(2 * H);
            let first = restored.dispatch_to(&c, "model", 0, later);
            let quota = hinted(FailureScope::Model, secs(H));
            if let Some(old) = old {
                restored.record_dispatched(&c, "model", &quota, &p, 0, old, later);
                assert!(!restored.cooling(&c, "model", later));
            }
            restored.record_dispatched(&c, "model", &quota, &p, 0, first, later);
            assert!(restored.cooling(&c, "model", later));
        }
        // A restore that replaces an ended cooldown notes its end first.
        let later = now + secs(2 * H);
        let mut saved = saved[0].clone();
        saved.next_retry_after = Some(wall + secs(H));
        saved.quota.next_recover_at = saved.next_retry_after;
        let during = s.dispatch_to(&c, "model", 0, now);
        assert!(s.restore(&c, &saved, true, Duration::ZERO, later, wall));
        let quota = hinted(FailureScope::Model, secs(3 * H));
        s.record_dispatched(&c, "model", &quota, &p, 0, during, later);
        assert_eq!(entry(&s, &c, "model").deadline, later + secs(H));
    }

    /// A restore while serving (`save-cooldown-status` turned on) that reinstalls a
    /// bounded window gives it a fresh generation: a stream picked before the window
    /// opened still cannot end it.
    #[test]
    fn a_restore_while_serving_keeps_the_window_newer_than_older_leases() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut s = Scheduler::default();
        let stream = s.reserve_probe(&c, "m", now);
        s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, now);
        let saved = s.records(&c, now, wall);
        assert!(s.restore(&c, &saved[0], true, secs(H), now, wall));
        assert!(entry(&s, &c, "m").trust.bounded);
        let at = now + secs(MIN);
        s.record_picked(&c, "m", &Outcome::Success, &p, stream, at);
        assert_eq!(s.wait(&c, "m", at), Some(secs(H - MIN)), "the window stands");
    }

    /// A 503 from a request already in flight inside a live bounded window: the window
    /// stands, and its saved record keeps the stated reset and count.
    #[test]
    fn a_503_inside_a_bounded_window_keeps_it() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let days = secs(6 * 24 * H);
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        let at = now + secs(30 * MIN);
        let unavailable = ExecError::local(503, FailureScope::Model, "overloaded");
        s.record(&c, "m", &Outcome::Failure(unavailable), &p, at);
        let saved = &s.records(&c, at, wall + secs(30 * MIN))[0];
        assert!(saved.quota.exceeded);
        assert_eq!(saved.quota.next_recover_at, Some(wall + days));
        assert_eq!(saved.quota.trust_windows, Some(1));
        assert_eq!(saved.reason, "quota");
    }

    /// A Cloudflare challenge from a request already in flight inside a live bounded
    /// window leaves the window as it is but still raises Go's level, as Go does.
    #[test]
    fn a_cloudflare_challenge_inside_a_bounded_window_raises_the_level() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let start = Instant::now();
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, start);
        let challenge = Outcome::Failure(ExecError::local(403, FailureScope::Model, "cloudflare challenge"));
        for (n, level) in [(1, 1), (2, 2)] {
            s.record(&c, "m", &challenge, &p, start + secs(n * MIN));
            assert_eq!(entry(&s, &c, "m").level, level);
            assert_eq!(s.wait(&c, "m", start), Some(secs(H)), "the window stands");
            assert!(entry(&s, &c, "m").trust.bounded);
        }
    }

    /// `.cds` records: the probe time is the retry, the stated reset Go's recovery time,
    /// and the count is its own field. Restores never escalate, and Go's records get
    /// the first bound whatever their backoff level.
    /// #94 (Go v8.0.67 cb70eacf): a Claude quota 429 that rejected a unified window
    /// keeps that evidence with its cooldown, saved and restored with it (sanitized
    /// again on restore); a Cloudflare challenge, another provider or an allowed-only 429
    /// keeps none. A credential-wide rejection answers every model it cools.
    #[test]
    fn rejected_claude_quota_evidence_follows_its_cooldown() {
        use crate::persistence::cooldown::Record;
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let rejected = |scope: FailureScope, status: u16, body: &str, headers: &[(&str, &str)]| {
            let mut e = ExecError::local(status, scope, body.to_owned());
            e.retry_after = Some(secs(600));
            for (k, v) in headers {
                let name = axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
                e.headers.insert(name, v.parse().unwrap());
            }
            Outcome::Failure(e)
        };
        let evidence = [
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-reset", "1800000000"),
            ("request-id", "req_x"),
        ];
        let c = cred("a", serde_json::json!({"api_key": "fake-a"}));
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &rejected(FailureScope::Model, 429, "limit", &evidence),
            &p,
            now,
        );
        let names = |m: &std::collections::BTreeMap<String, String>| m.keys().cloned().collect::<Vec<_>>();
        let want = [
            "Anthropic-Ratelimit-Unified-5h-Reset",
            "Anthropic-Ratelimit-Unified-5h-Status",
            "Anthropic-Ratelimit-Unified-Status",
        ];
        assert_eq!(names(s.cooldown_signals(&c, "m", now)), want);
        assert!(s.cooldown_signals(&c, "other", now).is_empty(), "model-scoped");
        let saved = s.records(&c, now, wall);
        assert_eq!(names(&saved[0].cooldown_signals), want);
        let mut back = Scheduler::default();
        assert!(back.restore(&c, &saved[0], true, secs(H), now, wall));
        assert_eq!(names(back.cooldown_signals(&c, "m", now)), want);
        // A tampered or foreign saved file restores nothing a 429 could not have recorded.
        let mut tampered: Record = saved[0].clone();
        tampered.cooldown_signals = [("Set-Cookie", "x"), ("anthropic-ratelimit-unified-status", "allowed")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let mut back = Scheduler::default();
        assert!(back.restore(&c, &tampered, true, secs(H), now, wall));
        assert!(back.cooldown_signals(&c, "m", now).is_empty());
        // No evidence: a Cloudflare challenge, another provider, an allowed-only 429.
        let challenge = "<html>Just a moment... cloudflare challenge-platform</html>";
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &rejected(FailureScope::Model, 403, challenge, &evidence),
            &p,
            now,
        );
        assert!(s.cooling(&c, "m", now) && s.cooldown_signals(&c, "m", now).is_empty());
        let mut codex = cred("x", serde_json::json!({"api_key": "fake-x"}));
        codex.provider = "codex".into();
        s.record(
            &codex,
            "m",
            &rejected(FailureScope::Model, 429, "limit", &evidence),
            &p,
            now,
        );
        assert!(s.cooldown_signals(&codex, "m", now).is_empty());
        let allowed = [("anthropic-ratelimit-unified-status", "allowed")];
        let b = cred("b", serde_json::json!({"api_key": "fake-b"}));
        s.record(&b, "m", &rejected(FailureScope::Model, 429, "limit", &allowed), &p, now);
        assert!(s.cooling(&b, "m", now) && s.cooldown_signals(&b, "m", now).is_empty());
        // A credential-wide rejection answers its sibling models too.
        let d = cred("d", serde_json::json!({"api_key": "fake-d"}));
        s.record(
            &d,
            "m",
            &rejected(FailureScope::Credential, 429, "limit", &evidence),
            &p,
            now,
        );
        assert_eq!(names(s.cooldown_signals(&d, "m", now)), want);
        assert_eq!(names(s.cooldown_signals(&d, "sibling", now)), want);
        // No account identity, no evidence.
        let anonymous = cred("n", serde_json::json!({}));
        s.record(
            &anonymous,
            "m",
            &rejected(FailureScope::Model, 429, "limit", &evidence),
            &p,
            now,
        );
        assert!(s.cooling(&anonymous, "m", now) && s.cooldown_signals(&anonymous, "m", now).is_empty());
    }

    /// Sol review of #128: evidence goes with the deadline it set. A longer
    /// credential-wide cooldown without evidence that extends a model's short quota
    /// cooldown takes that evidence away; a shorter later failure leaves the longer
    /// cooldown's evidence alone; an expired cooldown has none.
    #[test]
    fn quota_evidence_follows_the_deadline_it_set() {
        let p = Policy::default();
        let now = Instant::now();
        let failure = |scope: FailureScope, retry: u64, body: &str, headers: &[(&str, &str)]| {
            let mut e = ExecError::local(429, scope, body.to_owned());
            e.retry_after = Some(secs(retry));
            for (k, v) in headers {
                let name = axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
                e.headers.insert(name, v.parse().unwrap());
            }
            Outcome::Failure(e)
        };
        let fable = [
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
        ];
        let per_minute = "This request would exceed the requests per minute rate limit. Please try again later.";
        let per_minute =
            format!(r#"{{"type":"error","error":{{"type":"rate_limit_error","message":"{per_minute}"}}}}"#);
        let c = cred("a", serde_json::json!({"api_key": "fake-a"}));
        let mut s = Scheduler::default();
        s.record(
            &c,
            "fable",
            &failure(FailureScope::Model, 30, "weekly", &fable),
            &p,
            now,
        );
        assert!(!s.cooldown_signals(&c, "fable", now).is_empty());
        // A credential-wide per-minute limit with a longer retry takes the deadline over.
        s.record(
            &c,
            "opus",
            &failure(FailureScope::Credential, 600, &per_minute, &[]),
            &p,
            now,
        );
        assert!(
            s.wait(&c, "fable", now) > Some(secs(500)),
            "the model now waits for the credential"
        );
        assert!(
            s.cooldown_signals(&c, "fable", now).is_empty(),
            "the short quota's evidence does not stand beside the longer retry"
        );
        // A longer quota keeps its evidence when a shorter failure follows.
        let d = cred("d", serde_json::json!({"api_key": "fake-d"}));
        let mut s = Scheduler::default();
        s.record(&d, "m", &failure(FailureScope::Model, 3000, "weekly", &fable), &p, now);
        s.record(&d, "m", &failure(FailureScope::Model, 20, "slow down", &[]), &p, now);
        assert!(
            !s.cooldown_signals(&d, "m", now).is_empty(),
            "the longer deadline keeps its evidence"
        );
        // A newer longer quota replaces it with its own.
        let five = [("anthropic-ratelimit-unified-5h-status", "rejected")];
        s.record(&d, "m", &failure(FailureScope::Model, 3500, "limit", &five), &p, now);
        assert_eq!(
            s.cooldown_signals(&d, "m", now).keys().collect::<Vec<_>>(),
            ["Anthropic-Ratelimit-Unified-5h-Status"]
        );
        assert!(s.cooldown_signals(&d, "m", now + secs(4 * H)).is_empty(), "expired");
    }

    /// A credential quota and an independent model failure can both be live after
    /// concurrent requests finish. Evidence must follow the same effective deadline
    /// as wait, including a probe reservation, rather than the longest quota alone.
    #[test]
    fn quota_evidence_follows_the_governing_effective_wait() {
        let p = Policy::default();
        let now = Instant::now();
        let c = cred("a", serde_json::json!({"api_key": "fake-a"}));
        for (quota_retry, transient_retry, quota_wins) in [(30, 600, false), (600, 10, true)] {
            let mut s = Scheduler::default();
            let mut quota = ExecError::local(429, FailureScope::Credential, "quota");
            quota.retry_after = Some(secs(quota_retry));
            quota
                .headers
                .insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
            s.record(&c, "m", &Outcome::Failure(quota), &p, now);
            let mut transient = ExecError::local(503, FailureScope::Model, "temporary failure");
            transient.retry_after = Some(secs(transient_retry));
            s.record(&c, "m", &Outcome::Failure(transient), &p, now);
            assert_eq!(s.wait(&c, "m", now), Some(secs(quota_retry.max(transient_retry))));
            assert_eq!(!s.cooldown_signals(&c, "m", now).is_empty(), quota_wins);

            // An unanswered probe on the non-quota model can extend the effective
            // wait beyond both raw deadlines.
            let model = s.cooldowns.get_mut(&(c.id.clone(), "m".into())).unwrap();
            model.trust.probe = Some(now + secs(900));
            assert_eq!(s.wait(&c, "m", now), Some(secs(900)));
            assert!(s.cooldown_signals(&c, "m", now).is_empty());

            // At equal effective deadlines, the live quota can supply its evidence.
            s.cooldowns.get_mut(&(c.id.clone(), String::new())).unwrap().trust.probe = Some(now + secs(900));
            assert!(!s.cooldown_signals(&c, "m", now).is_empty());
            assert!(s.cooldown_signals(&c, "m", now + secs(901)).is_empty());
        }
    }

    /// Sol review of #128: evidence belongs to the account that received it. A token
    /// refresh of the same OAuth account keeps it; another account under the same
    /// credential ID, live or restored, gets none. The fingerprint keeps no identifier.
    #[test]
    fn quota_evidence_is_fenced_by_account() {
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut e = ExecError::local(429, FailureScope::Model, "limit".to_owned());
        e.retry_after = Some(secs(600));
        e.headers
            .insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
        e.headers
            .insert("anthropic-ratelimit-unified-5h-utilization", "0.92345".parse().unwrap());
        let login =
            |token: &str, account: &str| cred("a", serde_json::json!({"access_token": token, "account_uuid": account}));
        let a = login("tok-1", "account-a");
        let mut s = Scheduler::default();
        s.record(&a, "m", &Outcome::Failure(e), &p, now);
        assert!(!s.cooldown_signals(&a, "m", now).is_empty());
        let refreshed = login("tok-2", "account-a");
        assert!(
            !s.cooldown_signals(&refreshed, "m", now).is_empty(),
            "same account after a refresh"
        );
        let replaced = login("tok-3", "account-b");
        assert!(
            s.cooling(&replaced, "m", now),
            "the cooldown itself is the scheduler's to keep"
        );
        assert!(
            s.cooldown_signals(&replaced, "m", now).is_empty(),
            "another account's evidence"
        );
        let saved = s.records(&a, now, wall);
        assert!(!saved[0].cooldown_signals.is_empty());
        let account = &saved[0].cooldown_signals_account;
        assert_eq!(account.len(), 64);
        assert!(!serde_json::to_string(&saved[0]).unwrap().contains("account-a"));
        assert!(
            s.records(&replaced, now, wall)[0].cooldown_signals.is_empty(),
            "not saved for another account"
        );
        for (holder, kept) in [(&refreshed, true), (&replaced, false)] {
            let mut back = Scheduler::default();
            assert!(back.restore(holder, &saved[0], true, secs(H), now, wall));
            assert_eq!(!back.cooldown_signals(holder, "m", now).is_empty(), kept);
        }
        // A record saved without its account (older or tampered) restores no evidence.
        let mut unfenced = saved[0].clone();
        unfenced.cooldown_signals_account.clear();
        let mut back = Scheduler::default();
        assert!(back.restore(&a, &unfenced, true, secs(H), now, wall));
        assert!(back.cooldown_signals(&a, "m", now).is_empty());
        // An expired record restores nothing at all.
        let mut expired = saved[0].clone();
        expired.next_retry_after = Some(wall - secs(1));
        expired.quota.next_recover_at = Some(wall - secs(1));
        assert!(!Scheduler::default().restore(&a, &expired, true, secs(H), now, wall));
    }

    #[test]
    fn restored_quota_resets_are_bounded_too() {
        use crate::persistence::cooldown::{Quota, Record};
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let cap = secs(H);
        let days = secs(6 * 24 * H);
        let mut s = Scheduler::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
        let saved = s.records(&c, now, wall);
        assert_eq!(saved[0].next_retry_after, Some(wall + secs(H)));
        assert_eq!(saved[0].quota.next_recover_at, Some(wall + days));
        assert_eq!(
            (saved[0].quota.trust_windows, saved[0].quota.backoff_level),
            (Some(1), 0)
        );
        // Our own record restores as it was: one hour, the same window.
        let mut back = Scheduler::default();
        assert!(back.restore(&c, &saved[0], true, cap, now, wall));
        assert_eq!(back.wait(&c, "m", now), Some(secs(H)));
        assert_eq!(back.records(&c, now, wall), saved);
        let record_at = |retry: Duration, trust_windows, backoff_level| Record {
            auth_id: "a".into(),
            model: "m".into(),
            next_retry_after: Some(wall + retry),
            quota: Quota {
                exceeded: true,
                reason: "quota".into(),
                next_recover_at: Some(wall + days),
                backoff_level,
                trust_windows,
                ..Default::default()
            },
            ..Default::default()
        };
        // Go's record with backoff level 2: the first bound; the level stays Go's.
        let mut s = Scheduler::default();
        assert!(s.restore(&c, &record_at(days, None, 2), true, cap, now, wall));
        assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
        assert_eq!(entry(&s, &c, "m").level, 2);
        // Our record in its third window (4 h, count 2): restored as it is, and the
        // count survives, so the next cut window is 8 h.
        let mut s = Scheduler::default();
        assert!(s.restore(&c, &record_at(secs(4 * H), Some(3), 0), true, cap, now, wall));
        assert_eq!(s.wait(&c, "m", now), Some(secs(4 * H)));
        let trust = entry(&s, &c, "m").trust;
        assert!(trust.bounded && trust.window == Some(2));
        assert_eq!(trust.stated, Some(now + days));
        let later = now + secs(4 * H);
        s.record(&c, "m", &hinted(FailureScope::Model, days - secs(4 * H)), &p, later);
        assert_eq!(s.wait(&c, "m", later), Some(secs(8 * H)));
        // A reset trusted as stated restores as it was, unbounded, keeping the count.
        let ninety = secs(90 * MIN);
        let trusted = Record {
            quota: Quota {
                next_recover_at: Some(wall + ninety),
                ..record_at(ninety, Some(1), 0).quota
            },
            ..record_at(ninety, Some(1), 0)
        };
        let mut s = Scheduler::default();
        assert!(s.restore(&c, &trusted, true, cap, now, wall));
        assert_eq!(s.wait(&c, "m", now), Some(ninety));
        let back = &s.records(&c, now, wall)[0];
        assert_eq!(
            (
                back.next_retry_after,
                back.quota.next_recover_at,
                back.quota.trust_windows
            ),
            (trusted.next_retry_after, trusted.quota.next_recover_at, Some(1))
        );
        assert!(!entry(&s, &c, "m").trust.bounded);
        // An absurd saved count is clamped, not overflowed.
        let mut s = Scheduler::default();
        assert!(s.restore(&c, &record_at(secs(H), Some(u32::MAX), 0), true, cap, now, wall));
        assert_eq!(entry(&s, &c, "m").trust.window, Some(MAX_TRUST_WINDOW));
        // Setting off: Go's six days.
        let mut s = Scheduler::default();
        assert!(s.restore(&c, &record_at(days, Some(3), 0), true, Duration::ZERO, now, wall));
        assert_eq!(s.wait(&c, "m", now), Some(days));
    }

    /// A longer cooldown of another cause that a credential-wide quota marked as quota
    /// (model B's 12 h model-support cooldown during a six-day 429 on model A) keeps its
    /// own deadline through a save and a restore: it is cliproxy-rs's record, not Go's.
    #[test]
    fn a_marked_sibling_restores_its_own_deadline() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut s = Scheduler::default();
        let support = ExecError::local(400, FailureScope::Model, "model is not supported");
        s.record(&c, "b", &Outcome::Failure(support), &p, now);
        assert_eq!(s.wait(&c, "b", now), Some(secs(12 * H)), "Go's model-support cooldown");
        s.record(&c, "a", &hinted(FailureScope::Credential, secs(6 * 24 * H)), &p, now);
        let records = s.records(&c, now, wall);
        let b = records.iter().find(|r| r.model == "b").unwrap();
        assert!(b.quota.exceeded && b.quota.trust_windows.is_some(), "{b:?}");
        let mut back = Scheduler::default();
        for r in &records {
            back.restore(&c, r, true, secs(H), now, wall);
        }
        assert_eq!(back.wait(&c, "b", now), Some(secs(12 * H)));
        assert!(!entry(&back, &c, "b").trust.bounded, "not cut, so not a bounded window");
    }

    /// A credential-wide window does not lower a model's own count: a model already in
    /// its fourth window (8 h) keeps it when a credential-wide 1 h window outlasts its
    /// own, so its next cut window is 16 h, not 2 h. Both the sibling and the failing
    /// model's own key.
    #[test]
    fn credential_wide_windows_keep_the_larger_model_count() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let days = secs(6 * 24 * H);
        for failing in ["other", "m"] {
            let mut now = Instant::now();
            let mut s = Scheduler::default();
            for window in [1, 2, 4, 8] {
                s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
                assert_eq!(s.wait(&c, "m", now), Some(secs(window * H)));
                if window < 8 {
                    now += secs(window * H);
                }
            }
            // Ten minutes before m's 8 h window ends, a credential-wide hint whose 1 h
            // window outlasts it.
            let late = now + secs(8 * H) - secs(10 * MIN);
            s.record(&c, failing, &hinted(FailureScope::Credential, days), &p, late);
            assert_eq!(entry(&s, &c, "m").trust.window, Some(3), "{failing}: count kept");
            let end = late + secs(H);
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, end);
            assert_eq!(s.wait(&c, "m", end), Some(secs(16 * H)), "{failing}");
        }
    }

    /// Go's level climbs under Cloudflare challenges too, even inside a live window; a
    /// stated reset there still gets the first bound.
    #[test]
    fn a_reset_inside_a_cloudflare_window_gets_the_first_bound() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let mut now = Instant::now();
        let mut s = Scheduler::default();
        for _ in 0..5 {
            let challenge = ExecError::local(403, FailureScope::Model, "cloudflare challenge");
            s.record(&c, "m", &Outcome::Failure(challenge), &p, now);
            now += secs(1);
        }
        assert!(entry(&s, &c, "m").level >= 5);
        assert!(s.wait(&c, "m", now).is_some(), "inside the challenge window");
        s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
    }

    #[test]
    fn cooldown_deadlines_floor_backoff_and_sibling_success() {
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        let fail = |status, scope, hint| {
            let mut e = ExecError::local(status, scope, "failure");
            e.retry_after = hint;
            Outcome::Failure(e)
        };
        s.record(&c, "sibling", &fail(404, FailureScope::Model, None), &p, now);
        s.record(
            &c,
            "m",
            &fail(429, FailureScope::Credential, Some(Duration::from_secs(2))),
            &p,
            now,
        );
        assert_eq!(s.wait(&c, "m", now), Some(Duration::from_secs(10)));
        assert_eq!(s.wait(&c, "new", now), Some(Duration::from_secs(10)));
        assert_eq!(
            s.wait(&c, "sibling", now),
            Some(Duration::from_secs(43200)),
            "quota must not shorten sibling"
        );
        s.record(&c, "sibling", &Outcome::Success, &p, now + Duration::from_secs(1));
        assert_eq!(
            s.wait(&c, "sibling", now),
            Some(Duration::from_secs(43200)),
            "inflight success cannot clear live quota"
        );
        assert_eq!(
            s.wait(&c, "new", now + Duration::from_secs(10)),
            None,
            "deadline boundary"
        );
        s.record(&c, "new", &Outcome::Success, &p, now + Duration::from_secs(10));
        assert!(s.wait(&c, "sibling", now + Duration::from_secs(10)).is_some());
        let mut s = Scheduler::default();
        s.record(&c, "m", &fail(429, FailureScope::Model, None), &p, now);
        assert_eq!(s.wait(&c, "m(high)", now), Some(Duration::from_secs(1)));
        s.record(&c, "m", &fail(429, FailureScope::Model, None), &p, now);
        assert_eq!(
            s.wait(&c, "m", now),
            Some(Duration::from_secs(1)),
            "active quota reused"
        );
        s.record(
            &c,
            "m",
            &fail(429, FailureScope::Model, None),
            &p,
            now + Duration::from_secs(1),
        );
        assert_eq!(
            s.wait(&c, "m", now + Duration::from_secs(1)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(s.wait(&c, "other", now), None, "model failure stays local");
        for (status, seconds) in [
            (401, 1800),
            (402, 1800),
            (403, 1800),
            (404, 43200),
            (408, 60),
            (500, 60),
            (526, 60),
        ] {
            let mut s = Scheduler::default();
            s.record(&c, "m", &fail(status, FailureScope::Model, None), &p, now);
            assert_eq!(
                s.wait(&c, "m", now),
                Some(Duration::from_secs(seconds)),
                "status {status}"
            );
        }
    }

    #[test]
    fn cooldown_policy_owns_status_hint_quota_and_expiry_transitions() {
        let now = Instant::now();
        let c = cred("local-policy", serde_json::json!({}));
        let policy = Policy {
            max_trusted_cooldown: Duration::ZERO,
            ..Policy::default()
        };
        // These are the proxy's local retry policy, not provider reset claims.
        for (status, message, hint, scope, seconds, quota) in [
            (400, "bad request", None, FailureScope::Request, 0, false),
            (401, "unauthorized", None, FailureScope::Credential, 1800, false),
            (402, "payment required", None, FailureScope::Credential, 1800, false),
            (403, "forbidden", None, FailureScope::Credential, 1800, false),
            (404, "not found", None, FailureScope::Request, 43200, false),
            (404, "not found", Some(60), FailureScope::Request, 60, false),
            (408, "timeout", None, FailureScope::Credential, 60, false),
            (418, "unexpected status", None, FailureScope::Request, 60, false),
            (429, "rate limited", None, FailureScope::Model, 1, true),
            (429, "rate limited", Some(0), FailureScope::Model, 10, true),
            (429, "rate limited", Some(3), FailureScope::Model, 10, true),
            (429, "rate limited", Some(30), FailureScope::Model, 30, true),
            (500, "upstream failure", None, FailureScope::Credential, 60, false),
            (500, "upstream failure", Some(5), FailureScope::Credential, 5, false),
            (503, "overloaded", None, FailureScope::Credential, 60, false),
            (
                400,
                "The requested model is not supported",
                None,
                FailureScope::Request,
                43200,
                false,
            ),
            (404, "model_not_supported", Some(90), FailureScope::Request, 90, false),
            (
                400,
                r#"{"error":"invalid_grant"}"#,
                None,
                FailureScope::Request,
                1800,
                false,
            ),
            (
                403,
                "<html>Just a moment... cloudflare</html>",
                None,
                FailureScope::Credential,
                10,
                true,
            ),
        ] {
            let mut s = Scheduler::default();
            let mut error = ExecError::local(status, scope, message);
            error.retry_after = hint.map(Duration::from_secs);
            error
                .headers
                .insert("content-type", "application/json".parse().unwrap());
            let outcome = Outcome::Failure(error);
            s.record(&c, "model-a", &outcome, &policy, now);
            let expected = (seconds > 0).then(|| Duration::from_secs(seconds));
            assert_eq!(s.wait(&c, "model-a", now), expected, "{status} {message} {hint:?}");
            assert_eq!(s.quota_cooling(&c, "model-a", now), quota);
            assert_eq!(
                s.wait(&c, "unrelated", now),
                None,
                "model-local failure does not cool siblings"
            );
            // Simultaneous duplicate failures never shorten or multiply a live wait.
            s.record(&c, "model-a", &outcome, &policy, now);
            assert_eq!(s.wait(&c, "model-a", now), expected, "duplicate {status} {message}");
            let expired = now + Duration::from_secs(seconds);
            assert_eq!(s.wait(&c, "model-a", expired), None);
            assert!(!s.quota_cooling(&c, "model-a", expired));
        }
        for (initial, hint) in [(500, None), (401, Some(5)), (429, Some(120))] {
            let mut s = Scheduler::default();
            let first_hint = (initial == 429).then(|| Duration::from_secs(120));
            let mut first = ExecError::local(initial, FailureScope::Model, "initial failure");
            first.retry_after = first_hint;
            s.record(&c, "model-a", &Outcome::Failure(first), &policy, now);
            let previous = s.wait(&c, "model-a", now).unwrap();
            let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
            quota.retry_after = hint.map(Duration::from_secs);
            s.record(&c, "model-a", &Outcome::Failure(quota), &policy, now);
            assert_eq!(
                s.wait(&c, "model-a", now),
                Some(previous.max(hint.map(Duration::from_secs).unwrap_or(Duration::from_secs(1))))
            );
            assert!(s.quota_cooling(&c, "model-a", now));
        }
        for (sibling_status, hint, sibling_expected) in [(500, 600, 600), (401, 20, 1800)] {
            let mut s = Scheduler::default();
            s.record(
                &c,
                "sibling",
                &Outcome::Failure(ExecError::local(
                    sibling_status,
                    FailureScope::Credential,
                    "previous failure",
                )),
                &policy,
                now,
            );
            let mut quota = ExecError::local(429, FailureScope::Credential, "account quota");
            quota.retry_after = Some(Duration::from_secs(hint));
            s.record(&c, "model-a", &Outcome::Failure(quota), &policy, now);
            assert_eq!(s.wait(&c, "model-a", now), Some(Duration::from_secs(hint)));
            assert_eq!(s.wait(&c, "sibling", now), Some(Duration::from_secs(sibling_expected)));
            assert!(s.quota_cooling(&c, "model-a", now));
            assert!(s.quota_cooling(&c, "sibling", now));
        }
    }
    #[test]
    fn session_affinity_transitions_preserve_bindings_until_a_relevant_failure() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let now = Instant::now();
        let policy = affinity_policy(60);
        let sel = Selection {
            session: Some("header:conversation".into()),
            caller: "caller".into(),
            ..selection("m")
        };
        let mut scheduler = Scheduler::default();
        assert_eq!(scheduler.pick(&tag(&[&b]), &sel, &policy, now).unwrap().id, "b");
        assert_eq!(scheduler.pick(&tag(&[&a, &b]), &sel, &policy, now).unwrap().id, "b");
        scheduler.session_result(&a, &sel, &Outcome::Success, &policy, None, now);
        assert_eq!(
            scheduler.pick(&tag(&[&a, &b]), &sel, &policy, now).unwrap().id,
            "b",
            "a delayed success on another credential does not rebind"
        );
        let request_error = Outcome::Failure(ExecError::local(400, FailureScope::Request, "bad request"));
        scheduler.session_result(&b, &sel, &request_error, &policy, None, now);
        assert_eq!(scheduler.pick(&tag(&[&a, &b]), &sel, &policy, now).unwrap().id, "b");
        scheduler.session_result(
            &b,
            &sel,
            &Outcome::Failure(ExecError::local(500, FailureScope::Credential, "upstream failure")),
            &policy,
            None,
            now,
        );
        assert_eq!(scheduler.pick(&tag(&[&a, &b]), &sel, &policy, now).unwrap().id, "a");
        // The explicit parent relationship is inherited only when the subagent policy allows it.
        for (subagents, child_id, fork, expected) in [
            (true, "claude:root:agent:worker", false, "b"),
            (false, "claude:root:agent:worker", false, "a"),
            (true, "claude:fork", true, "b"),
        ] {
            let mut s = Scheduler::default();
            let policy = Policy {
                session_affinity_subagents: subagents,
                ..affinity_policy(60)
            };
            let parent = Selection {
                session: Some("claude:root".into()),
                caller: "caller".into(),
                ..selection("m")
            };
            s.pick(&tag(&[&b]), &parent, &policy, now).unwrap();
            let child = Selection {
                session: Some(child_id.into()),
                session_parent: parent.session.clone(),
                session_fork: fork,
                caller: "caller".into(),
                ..selection("m")
            };
            assert_eq!(s.pick(&tag(&[&a, &b]), &child, &policy, now).unwrap().id, expected);
            s.session_result(
                &b,
                &child,
                &Outcome::Failure(ExecError::local(500, FailureScope::Credential, "child failed")),
                &policy,
                None,
                now,
            );
            assert_eq!(
                s.pick(&tag(&[&a, &b]), &parent, &policy, now).unwrap().id,
                "b",
                "child failure preserves the parent's binding"
            );
        }
    }

    #[test]
    fn conversation_aliases_share_affinity_and_invalidate_together() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let now = Instant::now();
        let policy = affinity_policy(60);
        let mut s = Scheduler::default();
        let sel = |key: &str| Selection {
            session: Some(format!("pck:{key}")),
            session_parent: Some("conv:shared".into()),
            ..selection("m")
        };
        s.pick(&tag(&[&b]), &sel("first"), &policy, now).unwrap();
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel("next"), &policy, now).unwrap().id, "b");
        s.session_result(
            &b,
            &sel("next"),
            &Outcome::Failure(ExecError::local(500, FailureScope::Credential, "failed")),
            &policy,
            None,
            now,
        );
        assert_eq!(s.pick(&tag(&[&a, &b]), &sel("next"), &policy, now).unwrap().id, "a");
        assert_eq!(
            s.pick(&tag(&[&a, &b]), &sel("first"), &policy, now).unwrap().id,
            "a",
            "credential failure invalidates all matching aliases"
        );
    }

    #[test]
    fn conversation_prefix_affinity_tracks_growth_forks_failures_and_caller_isolation() {
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let now = Instant::now();
        let policy = affinity_policy(60);
        let ranks = |_: &Credential| Windows::default();
        let head = serde_json::json!({"messages":[{"role":"user","content":"question one"}]});
        let grown = serde_json::json!({"messages":[{"role":"user","content":"question one"},{"role":"assistant","content":"answer"},{"role":"user","content":"question two"}]});
        let fork = serde_json::json!({"messages":[{"role":"user","content":"question one"},{"role":"assistant","content":"answer"},{"role":"user","content":"different question"}]});
        let request = |body: &Value, caller: &str| Selection {
            lcp: Some(std::sync::Arc::new(
                crate::gateway::lcp::Request::new("openai", &serde_json::to_vec(body).unwrap(), caller).unwrap(),
            )),
            ..selection("m")
        };
        let mut s = Scheduler::default();
        let first = request(&head, "caller-a");
        let (chosen, bound) = s.pick_session(&tag(&[&b]), &first, &policy, &ranks, now).unwrap();
        assert_eq!(chosen.id, "b");
        let first_match = bound.unwrap();
        assert!(!first_match.session.is_empty());
        assert!(first_match.parent.is_empty());
        let next = request(&grown, "caller-a");
        let (chosen, bound) = s.pick_session(&tag(&[&a, &b]), &next, &policy, &ranks, now).unwrap();
        assert_eq!(chosen.id, "b");
        let next_match = bound.unwrap();
        assert_eq!(next_match.session, first_match.session);
        assert!(next_match.access > first_match.access);
        s.session_result(&b, &next, &Outcome::Success, &policy, Some(&next_match), now);
        let branch = request(&fork, "caller-a");
        let (chosen, bound) = s.pick_session(&tag(&[&a, &b]), &branch, &policy, &ranks, now).unwrap();
        assert_eq!(chosen.id, "b");
        let branch_match = bound.unwrap();
        assert_ne!(branch_match.session, next_match.session);
        assert!(!branch_match.parent.is_empty());
        assert!(branch_match.node().1);
        let outsider = request(&grown, "caller-b");
        assert_eq!(
            s.pick_session(&tag(&[&a, &b]), &outsider, &policy, &ranks, now)
                .unwrap()
                .0
                .id,
            "a"
        );
        // A served fork establishes its own sequence, separate from its shared prefix.
        s.session_result(&b, &branch, &Outcome::Success, &policy, Some(&branch_match), now);
        let (_, exact) = s.pick_session(&tag(&[&a, &b]), &branch, &policy, &ranks, now).unwrap();
        let exact = exact.unwrap();
        assert!(!exact.fork);
        let request_failure = Outcome::Failure(ExecError::local(400, FailureScope::Request, "bad request"));
        s.session_result(&b, &branch, &request_failure, &policy, Some(&exact), now);
        let (chosen, bound) = s.pick_session(&tag(&[&a, &b]), &branch, &policy, &ranks, now).unwrap();
        assert_eq!(chosen.id, "b");
        let retained = bound.unwrap();
        assert!(!retained.fork, "request errors preserve the exact branch binding");
        s.session_result(
            &b,
            &branch,
            &Outcome::Failure(ExecError::local(500, FailureScope::Credential, "failed")),
            &policy,
            Some(&retained),
            now,
        );
        let (chosen, rebound) = s.pick_session(&tag(&[&a, &b]), &branch, &policy, &ranks, now).unwrap();
        assert_eq!(chosen.id, "b");
        assert!(
            rebound.unwrap().fork,
            "the failed exact branch is released and can inherit the surviving shared prefix"
        );
        assert_eq!(
            s.pick_session(&tag(&[&a, &b]), &next, &policy, &ranks, now)
                .unwrap()
                .0
                .id,
            "b",
            "a branch failure removes no sibling trajectory"
        );
        // Removing a bound credential from candidates moves just that conversation.
        assert_eq!(
            s.pick_session(&tag(&[&a]), &next, &policy, &ranks, now).unwrap().0.id,
            "a"
        );
    }
    /// The failure of a request picked before a policy change removes nothing bound
    /// after it, though the change replaced the matcher.
    #[test]
    fn delayed_failure_keeps_binding_made_after_policy_change() {
        let a = cred("a", serde_json::json!({}));
        let p = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let next = Policy {
            session_affinity_ttl: Duration::from_secs(600),
            ..p.clone()
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let request = crate::gateway::lcp::Request::new("openai", body, "client-key").unwrap();
        let sel = Selection {
            lcp: Some(std::sync::Arc::new(request.clone())),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let mut old = None;
        for _ in 0..5 {
            old = s.pick_session(&tag(&[&a]), &sel, &p, &ranks, now).unwrap().1;
        }
        let old = old.unwrap();
        s.configure(&p, &next);
        let fresh = s
            .pick_session(&tag(&[&a]), &sel, &next, &ranks, now)
            .unwrap()
            .1
            .unwrap();
        assert!(fresh.access > old.access, "{} after {}", fresh.access, old.access);
        let failure = Outcome::Failure(ExecError::local(500, FailureScope::Credential, "boom"));
        s.session_result(&a, &sel, &failure, &p, Some(&old), now);
        let namespace = request.namespace("m");
        let kept = s.lcp.find(&namespace, request.prepared(), now);
        assert_eq!(kept.map(|m| m.auth), Some("a".to_owned()));
    }

    /// After session affinity is turned off, a request picked while it was on binds
    /// nothing: neither its result nor a retry under its policy.
    #[test]
    fn leases_from_before_disabling_affinity_bind_nothing() {
        let a = cred("a", serde_json::json!({}));
        let on = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let off = Policy::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&off, &on);
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let request = crate::gateway::lcp::Request::new("openai", body, "client-key").unwrap();
        let namespace = request.namespace("m");
        let lcp = Selection {
            lcp: Some(std::sync::Arc::new(request.clone())),
            ..selection("m")
        };
        let explicit = Selection {
            session: Some("s1".into()),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let bound = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
        assert!(bound.is_some());
        s.configure(&on, &off);
        assert!(s.lcp.find(&namespace, request.prepared(), now).is_none());
        s.session_result(&a, &lcp, &Outcome::Success, &on, bound.as_ref(), now);
        s.session_result(&a, &explicit, &Outcome::Success, &on, None, now);
        let retry = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
        assert!(retry.is_none());
        s.pick_session(&tag(&[&a]), &explicit, &on, &ranks, now).unwrap();
        assert!(s.lcp.find(&namespace, request.prepared(), now).is_none());
        assert!(s.affinity.get(&session_keys(&explicit).unwrap().primary, now).is_none());
        // Turning it back on binds again.
        s.configure(&off, &on);
        assert!(s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1.is_some());
    }

    #[test]
    fn policy_change_resets_rotation_and_affinity_but_keeps_cooldowns() {
        let a = cred("a", serde_json::json!({}));
        let b = cred("b", serde_json::json!({}));
        let p = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        let mut selection = selection("m");
        selection.session = Some("session".into());
        assert_eq!(s.pick(&tag(&[&a, &b]), &selection, &p, now).unwrap().id, "a");
        s.record(
            &a,
            "other",
            &Outcome::Failure(ExecError::local(429, FailureScope::Model, "quota")),
            &p,
            now,
        );
        let mut next = p.clone();
        next.request_retry = 2;
        s.configure(&p, &next);
        assert!(!s.rotations.is_empty(), "retry-only change preserves selector state");
        assert!(!s.affinity.is_empty());
        next.session_affinity_ttl = Duration::from_secs(5);
        s.configure(&p, &next);
        assert!(s.rotations.is_empty());
        assert!(s.affinity.is_empty());
        assert_eq!(s.wait(&a, "other", now), Some(Duration::from_secs(1)));
    }

    /// #95 (Go v8.0.67 9d7d012b): a forced cooldown keeps its exact deadline apart from
    /// an ordinary extension, and with `disable-cooling` (clear on reload, an ordinary
    /// failure that sets no cooldown, save and restore) survives as exactly its forced
    /// portion. An ordinary cooldown does not, a disabled credential keeps nothing, and a
    /// record without force provenance is never forced.
    #[test]
    fn forced_cooldown_survives_disable_cooling_as_its_forced_portion() {
        use std::sync::Arc;
        let (now, wall) = (Instant::now(), SystemTime::now());
        let rule = serde_json::json!([{"status": 503, "match": ["forced"], "action": "stop-and-cooldown"}]);
        let forced_cred = |off: bool| {
            cred(
                "a",
                serde_json::json!({"disable_cooling": off, "request_scoped_errors": rule}),
            )
        };
        let plain_cred = |off: bool| cred("b", serde_json::json!({"disable_cooling": off}));
        let p = Policy::default();
        let fail = |status: u16, text: &str, retry: Option<u64>| {
            let mut e = ExecError::local(status, FailureScope::Model, text.to_owned());
            e.retry_after = retry.map(secs);
            Outcome::Failure(e)
        };
        let (a, b) = (forced_cred(false), plain_cred(false));
        let mut s = Scheduler::default();
        s.record(&a, "m", &fail(503, "forced", None), &p, now);
        assert_eq!(s.wait(&a, "m", now), Some(secs(60)));
        // An ordinary failure extends the cooldown, never its forced deadline.
        s.record(&a, "m", &fail(429, "slow down", Some(1800)), &p, now);
        assert_eq!(s.wait(&a, "m", now), Some(secs(1800)));
        s.record(&b, "m", &fail(429, "slow down", Some(1800)), &p, now);
        let saved = s.records(&a, now, wall).remove(0);
        assert_eq!(saved.force_cooldown_until, Some(wall + secs(60)));
        assert!(saved.force_cooldown_evaluated);
        let ordinary = s.records(&b, now, wall).remove(0);
        assert_eq!(ordinary.force_cooldown_until, None);
        assert!(ordinary.force_cooldown_evaluated, "explicitly ordinary");
        // Cooling turns off: the forced portion stays, the ordinary cooldown goes.
        let off = [Arc::new(forced_cred(true)), Arc::new(plain_cred(true))];
        assert!(s.clear_disabled(&off, &p, now));
        assert_eq!(s.wait(&off[0], "m", now), Some(secs(60)));
        assert_eq!(s.wait(&off[1], "m", now), None);
        assert!(!s.clear_disabled(&off, &p, now), "nothing more to clear");
        // An ordinary failure that sets no cooldown leaves the forced one in place.
        s.record(&off[0], "m", &fail(503, "plain", None), &p, now);
        assert_eq!(s.wait(&off[0], "m", now), Some(secs(60)));
        assert_eq!(
            s.records(&off[0], now, wall)[0].force_cooldown_until,
            Some(wall + secs(60))
        );
        // Restored with cooling off: the forced portion only; nothing ordinary.
        let mut back = Scheduler::default();
        assert!(back.restore_with(&off[0], &saved, false, secs(H), now, wall, true));
        assert_eq!(back.wait(&off[0], "m", now), Some(secs(60)));
        assert!(!back.restore_with(&off[1], &ordinary, false, secs(H), now, wall, true));
        let mut legacy = saved.clone();
        legacy.force_cooldown_evaluated = false;
        let mut back = Scheduler::default();
        assert!(
            !back.restore_with(&off[0], &legacy, false, secs(H), now, wall, true),
            "an older record is ordinary"
        );
        // Restored with cooling on, the force provenance comes back with the cooldown.
        let mut back = Scheduler::default();
        assert!(back.restore_with(&a, &saved, false, secs(H), now, wall, false));
        assert_eq!(back.wait(&a, "m", now), Some(secs(1800)));
        assert!(back.clear_disabled(&off, &p, now));
        assert_eq!(back.wait(&off[0], "m", now), Some(secs(60)));
        // A disabled credential keeps nothing, forced or not.
        let mut disabled = forced_cred(true);
        disabled.disabled = true;
        assert!(back.clear_disabled(&[Arc::new(disabled)], &p, now));
        assert_eq!(back.wait(&off[0], "m", now), None);
    }

    /// #95: cooldowns kept under a spelling that now resolves to another key move to it
    /// only when the two are the same name under Go's `strings.ToLower` (Unicode
    /// included) and the new key maps to itself. Entries for one key merge: the later
    /// deadline keeps its provenance, a forced deadline survives. Another name (an
    /// alias recorded before its mapping existed) never moves.
    #[test]
    fn model_keys_migrate_only_case_variants_of_the_resolved_key() {
        use crate::text::GoStr;
        use std::sync::Arc;
        let now = Instant::now();
        let p = Policy::default();
        let rule = serde_json::json!([{"status": 503, "match": ["forced"], "action": "stop-and-cooldown"}]);
        let c = cred("a", serde_json::json!({"request_scoped_errors": rule}));
        let fail = |status: u16, text: &str, retry: u64| {
            let mut e = ExecError::local(status, FailureScope::Model, text.to_owned());
            e.retry_after = Some(secs(retry));
            Outcome::Failure(e)
        };
        let mut s = Scheduler::default();
        s.record(&c, "claude-opus-4-6", &fail(429, "limit", 600), &p, now);
        s.record(&c, "CLAUDE-OPUS-4-6(high)", &fail(429, "limit", 900), &p, now);
        s.record(&c, "Claude-Opus-4-6", &fail(503, "forced", 0), &p, now);
        s.record(&c, "opus", &fail(429, "limit", 1200), &p, now);
        s.record(&c, "claude-\u{f6}pus", &fail(429, "limit", 300), &p, now);
        s.record(&c, "claude-\u{212a}", &fail(429, "limit", 300), &p, now);
        let key_of = |m: &str| -> String {
            match m.go_lower().as_str() {
                "claude-opus-4-6" | "opus" => "Claude-Opus-4-6".into(),
                "claude-\u{f6}pus" => "Claude-\u{d6}pus".into(),
                "claude-k" => "claude-k".into(),
                _ => m.to_owned(),
            }
        };
        assert!(s.migrate_model_keys(&c, key_of, now));
        let mut keys: Vec<&str> = s.cooldowns.keys().map(|(_, m)| m.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["Claude-Opus-4-6", "Claude-\u{d6}pus", "claude-k", "opus"]);
        assert_eq!(
            s.wait(&c, "Claude-Opus-4-6", now),
            Some(secs(900)),
            "the later deadline"
        );
        assert_eq!(s.wait(&c, "opus", now), Some(secs(1200)), "another name stays");
        assert!(!s.migrate_model_keys(&c, key_of, now), "idempotent");
        // The forced deadline merged in survives cooling being turned off.
        let mut off = cred("a", serde_json::json!({"request_scoped_errors": rule}));
        off.metadata.insert("disable_cooling".into(), true.into());
        assert!(s.clear_disabled(&[Arc::new(off.clone())], &p, now));
        assert_eq!(s.wait(&off, "Claude-Opus-4-6", now), Some(secs(60)));
        // A target that does not map to itself is never moved to.
        let mut s = Scheduler::default();
        s.record(&c, "Claude-X", &fail(429, "limit", 600), &p, now);
        assert!(!s.migrate_model_keys(
            &c,
            |m| if m == "Claude-X" {
                "claude-x".into()
            } else {
                "elsewhere".into()
            },
            now
        ));
        assert_eq!(s.wait(&c, "Claude-X", now), Some(secs(600)));
    }

    /// Sol review of #136 (finding 1): an ordinary 429 answering inside a live bounded
    /// window moves the probe up to its earlier reset, but never below a live forced
    /// deadline, on the key or on a model key that inherited the credential window;
    /// turning cooling off then keeps exactly the forced portion, without the ordinary
    /// quota window. Without a forced deadline the earlier reset still applies.
    #[test]
    fn an_ordinary_answer_never_undercuts_a_live_forced_deadline() {
        use std::sync::Arc;
        let (now, wall) = (Instant::now(), SystemTime::now());
        let p = Policy {
            max_trusted_cooldown: secs(60),
            ..Policy::default()
        };
        let rule = serde_json::json!([{"status": 429, "match": ["forced"], "action": "stop-and-cooldown"}]);
        let c = cred("a", serde_json::json!({"request_scoped_errors": rule}));
        let limit = |scope: FailureScope, text: &str, retry: u64| {
            let mut e = ExecError::local(429, scope, text.to_owned());
            e.retry_after = Some(secs(retry));
            Outcome::Failure(e)
        };
        let mut s = Scheduler::default();
        s.record(&c, "m", &limit(FailureScope::Model, "forced", 3600), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(60)), "a forced bounded window");
        s.record(&c, "m", &limit(FailureScope::Model, "slow down", 10), &p, now);
        assert_eq!(
            s.wait(&c, "m", now),
            Some(secs(60)),
            "the earlier ordinary reset stops at the forced deadline"
        );
        let mut off = c.clone();
        off.metadata.insert("disable_cooling".into(), true.into());
        let off = Arc::new(off);
        assert!(s.clear_disabled(std::slice::from_ref(&off), &p, now));
        assert_eq!(s.wait(&off, "m", now), Some(secs(60)));
        let saved = s.records(&off, now, wall).remove(0);
        assert_eq!(saved.force_cooldown_until, Some(wall + secs(60)));
        assert!(!saved.quota.exceeded, "no ordinary quota window");
        // A model key that inherited a credential window keeps its own forced deadline
        // when that window moves up.
        let mut s = Scheduler::default();
        s.record(&c, "m", &limit(FailureScope::Credential, "slow down", 3600), &p, now);
        s.record(&c, "m", &limit(FailureScope::Model, "forced", 3600), &p, now);
        s.record(&c, "m", &limit(FailureScope::Credential, "slow down", 10), &p, now);
        assert_eq!(s.wait(&c, "", now), Some(secs(10)), "the credential window moved up");
        assert_eq!(
            s.wait(&c, "m", now),
            Some(secs(60)),
            "the model's forced deadline stands"
        );
        // Control: without a forced deadline the earlier reset applies.
        let plain = cred("b", serde_json::json!({}));
        let mut s = Scheduler::default();
        s.record(&plain, "m", &limit(FailureScope::Model, "slow down", 3600), &p, now);
        s.record(&plain, "m", &limit(FailureScope::Model, "slow down", 10), &p, now);
        assert_eq!(s.wait(&plain, "m", now), Some(secs(10)));
    }

    /// Sol review of #136 (finding 2): a credential-wide 429 rewrites the failing
    /// model's own state, which keeps its own live forced deadline; the credential key
    /// and a sibling model get no force they did not earn, so turning cooling off keeps
    /// the model's forced portion and nothing else.
    #[test]
    fn a_credential_quota_keeps_the_models_own_forced_deadline() {
        use std::sync::Arc;
        let (now, wall) = (Instant::now(), SystemTime::now());
        let p = Policy::default();
        let rule = serde_json::json!([{"status": 503, "match": ["forced"], "action": "stop-and-cooldown"}]);
        let c = cred("a", serde_json::json!({"request_scoped_errors": rule}));
        let fail = |status: u16, scope: FailureScope, text: &str, retry: u64| {
            let mut e = ExecError::local(status, scope, text.to_owned());
            e.retry_after = (retry > 0).then(|| secs(retry));
            Outcome::Failure(e)
        };
        let mut s = Scheduler::default();
        s.record(&c, "x", &fail(429, FailureScope::Model, "slow down", 600), &p, now);
        s.record(&c, "m", &fail(503, FailureScope::Model, "forced", 0), &p, now);
        assert_eq!(s.wait(&c, "m", now), Some(secs(60)));
        s.record(
            &c,
            "m",
            &fail(429, FailureScope::Credential, "slow down", 1800),
            &p,
            now,
        );
        assert_eq!(s.wait(&c, "m", now), Some(secs(1800)));
        let forced: Vec<(String, Option<SystemTime>)> = s
            .records(&c, now, wall)
            .into_iter()
            .map(|r| (r.model, r.force_cooldown_until))
            .collect();
        assert_eq!(
            forced,
            [
                (String::new(), None),
                ("m".to_owned(), Some(wall + secs(60))),
                ("x".to_owned(), None),
            ],
            "only the model keeps a forced deadline"
        );
        let mut off = c.clone();
        off.metadata.insert("disable_cooling".into(), true.into());
        let off = Arc::new(off);
        assert!(s.clear_disabled(std::slice::from_ref(&off), &p, now));
        assert_eq!(s.wait(&off, "m", now), Some(secs(60)), "the model's forced portion");
        assert_eq!(s.wait(&off, "x", now), None, "no force introduced");
        assert_eq!(
            s.records(&off, now, wall)
                .into_iter()
                .map(|r| r.model)
                .collect::<Vec<_>>(),
            ["m"]
        );
    }

    /// Sol review of #136 (finding 3): when a migration merges two keys, a live probe
    /// reservation on either one survives, whichever owns the later deadline, in both
    /// collision orders and with equal deadlines. Its own lease frees it, an older lease
    /// cannot, and it still ends when the hold expires.
    #[test]
    fn a_key_merge_keeps_a_live_probe_reservation() {
        let t0 = Instant::now();
        let p = Policy {
            max_trusted_cooldown: secs(60),
            ..Policy::default()
        };
        let c = cred("a", serde_json::json!({}));
        let bounded = {
            let mut e = ExecError::local(429, FailureScope::Model, "slow down".to_owned());
            e.retry_after = Some(secs(3600));
            Outcome::Failure(e)
        };
        let transient = |hint: u64| {
            let mut e = ExecError::local(503, FailureScope::Model, "overloaded".to_owned());
            e.retry_after = Some(secs(hint));
            Outcome::Failure(e)
        };
        let key_of = |m: &str| -> String {
            if m.eq_ignore_ascii_case("m") {
                "M".into()
            } else {
                m.to_owned()
            }
        };
        let t1 = t0 + secs(61);
        // (reserved key, other key, other deadline from t0)
        for (reserved, other, other_secs) in [("m", "M", 65), ("M", "m", 65), ("m", "M", 60), ("M", "m", 60)] {
            let case = format!("reserved {reserved}, other {other} at {other_secs}s");
            let setup = || {
                let mut s = Scheduler::default();
                s.record(&c, reserved, &bounded, &p, t0);
                s.record(&c, other, &transient(other_secs), &p, t0);
                let g = s.reserve_probe(&c, reserved, t1);
                assert!(s.wait(&c, reserved, t1).is_some(), "{case}: the probe is held");
                assert!(s.migrate_model_keys(&c, key_of, t1), "{case}");
                assert_eq!(s.cooldowns.len(), 1, "{case}: one key");
                (s, g)
            };
            let (s, _) = setup();
            let held = t0 + secs(70);
            assert!(s.wait(&c, "M", held).is_some(), "{case}: still held after the deadline");
            assert!(!s.retry_eligible(&c, "M", held), "{case}");
            assert_eq!(s.wait(&c, "M", t1 + secs(31)), None, "{case}: the hold expires");
            // An older lease's answer neither frees the hold nor ends the entry.
            let (mut s, g) = setup();
            s.record_picked(&c, "M", &Outcome::Success, &p, g.wrapping_sub(1), held);
            assert!(s.wait(&c, "M", held).is_some(), "{case}: an older lease cannot free it");
            // The reserving lease's answer does.
            s.record_picked(&c, "M", &Outcome::Success, &p, g, held);
            assert_eq!(s.wait(&c, "M", held), None, "{case}: its own lease frees it");
        }
    }

    /// Sol review of #136 at `3efe4c52` (finding 1): a reservation a merge carried onto a
    /// later, unbounded deadline owner is released by its own lease's accepted stream,
    /// in both collision orders. The owner keeps its own live deadline, provenance and
    /// evidence, and an older lease's acceptance releases nothing.
    #[test]
    fn an_accepted_stream_releases_a_reservation_carried_onto_an_unbounded_owner() {
        let t0 = Instant::now();
        let p = Policy {
            max_trusted_cooldown: secs(60),
            ..Policy::default()
        };
        let c = cred("a", serde_json::json!({}));
        let bounded = {
            let mut e = ExecError::local(429, FailureScope::Model, "slow down".to_owned());
            e.retry_after = Some(secs(3600));
            Outcome::Failure(e)
        };
        let transient = |hint: u64| {
            let mut e = ExecError::local(503, FailureScope::Model, "overloaded".to_owned());
            e.retry_after = Some(secs(hint));
            Outcome::Failure(e)
        };
        let key_of = |m: &str| -> String {
            if m.eq_ignore_ascii_case("m") {
                "M".into()
            } else {
                m.to_owned()
            }
        };
        let t1 = t0 + secs(61);
        // (reserved key, other key, the unbounded owner's deadline from t0): 60 s has
        // ended at the pick, 70 s is still live at the acceptance.
        for (reserved, other, owner) in [("m", "M", 60), ("M", "m", 60), ("m", "M", 70), ("M", "m", 70)] {
            let case = format!("reserved {reserved}, unbounded {other} until {owner}s");
            let setup = || {
                let mut s = Scheduler::default();
                s.record(&c, reserved, &bounded, &p, t0);
                s.record(&c, other, &transient(owner), &p, t0 + secs(1));
                let g = s.reserve_probe(&c, reserved, t1);
                assert!(s.migrate_model_keys(&c, key_of, t1), "{case}");
                let merged = &s.cooldowns[&(c.id.clone(), "M".to_owned())];
                assert!(!merged.trust.bounded && merged.trust.probe.is_some(), "{case}: carried");
                (s, g)
            };
            let accepted = t1 + secs(1);
            let (mut s, g) = setup();
            let provenance = |s: &Scheduler| {
                let e = &s.cooldowns[&(c.id.clone(), "M".to_owned())];
                (e.deadline, e.status, e.quota, e.trust.bounded, e.trust.window)
            };
            let before = provenance(&s);
            s.accept_probe_picked(&c, "M", g.wrapping_sub(1), accepted);
            assert!(s.wait(&c, "M", accepted).is_some(), "{case}: an older lease's stream");
            assert!(s.wait(&c, "M", t0 + secs(80)).is_some(), "{case}: still held");
            s.accept_probe_picked(&c, "M", g, accepted);
            assert_eq!(
                s.cooldowns[&(c.id.clone(), "M".to_owned())].trust.probe,
                None,
                "{case}: its own lease's stream releases it"
            );
            assert_eq!(
                provenance(&s),
                before,
                "{case}: the owner's deadline and provenance stay"
            );
            let live = (before.0 > accepted).then(|| before.0 - accepted);
            assert_eq!(
                s.wait(&c, "M", accepted),
                live,
                "{case}: only a live deadline still waits"
            );
            assert_eq!(s.wait(&c, "M", t0 + secs(80)), None, "{case}");
        }
    }

    /// The migration rule results follow (`migrated_key`): only to the same name under
    /// Go's `strings.ToLower`, only when the target maps to itself, never from the
    /// credential-wide key.
    #[test]
    fn migrated_keys_follow_only_case_variants_that_map_to_themselves() {
        let alias = |m: &str| -> String {
            match m {
                "m" => "M(high)".into(),
                other => other.to_owned(),
            }
        };
        assert_eq!(migrated_key("m", alias), Some("M".to_owned()));
        assert_eq!(
            migrated_key("m(low)", alias),
            Some("M".to_owned()),
            "suffixes are not keys"
        );
        assert_eq!(migrated_key("M", alias), None, "the target stays");
        assert_eq!(migrated_key("", alias), None);
        assert_eq!(migrated_key("x", |_| "y".to_owned()), None, "never onto another model");
        assert_eq!(
            migrated_key("m", |m| if m == "m" { "M".into() } else { "m".into() }),
            None,
            "not a fixpoint"
        );
    }

    /// Sol review of #136 at `abcbac05` (findings 1 and 2): a lease's results follow the
    /// migrations since its pick, in order, whatever aliases were published later, and
    /// only under the revision they moved under. Leases picked after a migration answer
    /// their own key. Both event orders around a migration answer the reservation.
    #[test]
    fn results_follow_the_migration_history_of_their_pick() {
        let t0 = Instant::now();
        let p = Policy {
            max_trusted_cooldown: secs(60),
            ..Policy::default()
        };
        let c = cred("a", serde_json::json!({}));
        let quota = || {
            let mut e = ExecError::local(429, FailureScope::Model, "slow down".to_owned());
            e.retry_after = Some(secs(3600));
            Outcome::Failure(e)
        };
        let transient = || {
            let mut e = ExecError::local(503, FailureScope::Model, "overloaded".to_owned());
            e.retry_after = Some(secs(40));
            Outcome::Failure(e)
        };
        let to_upper = |m: &str| -> String { if m == "m" { "M".into() } else { m.to_owned() } };
        let to_lower = |m: &str| -> String { if m == "M" { "m".into() } else { m.to_owned() } };
        let unchanged = |m: &str| -> String { m.to_owned() };
        let t1 = t0 + secs(61);
        let later = t1 + secs(1);
        // A probe reserved under `m`, then moved to `M`.
        let reserved = |start: u32| {
            let mut s = Scheduler {
                generation: start,
                ..Scheduler::default()
            };
            s.record(&c, "m", &quota(), &p, t0);
            let g = s.reserve_probe(&c, "m", t1);
            (s, g)
        };
        let held = |s: &Scheduler, key: &str| s.wait(&c, key, later).is_some();
        // Wraps the generation counter on the way, and again for the history below.
        for start in [0, u32::MAX - 1] {
            let case = format!("generation {start}");
            // Alias removed, or the spelling mapped to another model, after the move:
            // acceptance, success, cancellation and failure all answer `M`.
            for answer in 0..4 {
                let (mut s, g) = reserved(start);
                assert!(s.migrate_model_keys(&c, to_upper, t1), "{case}");
                assert!(
                    !s.migrate_model_keys(&c, unchanged, t1),
                    "{case}: a removal moves nothing"
                );
                assert!(held(&s, "M"), "{case}");
                match answer {
                    0 => s.accept_probe_picked(&c, "m", g, later),
                    1 => s.record_picked(&c, "m", &Outcome::Success, &p, g, later),
                    2 => s.record_picked(&c, "m", &Outcome::Cancelled, &p, g, later),
                    _ => s.record_picked(&c, "m", &transient(), &p, g, later),
                }
                let keys: Vec<&str> = s.cooldowns.keys().map(|(_, m)| m.as_str()).collect();
                assert!(
                    !keys.contains(&"m"),
                    "{case}, answer {answer}: nothing under the old key: {keys:?}"
                );
                if answer == 3 {
                    assert_eq!(s.wait(&c, "M", later), Some(secs(40)), "{case}: the failure cools M");
                } else {
                    assert!(!held(&s, "M"), "{case}, answer {answer}: released");
                }
            }
            // Reversed: the state moved back, and so does the answer.
            let (mut s, g) = reserved(start);
            s.migrate_model_keys(&c, to_upper, t1);
            assert!(s.migrate_model_keys(&c, to_lower, t1), "{case}: moved back");
            s.record_picked(&c, "m", &Outcome::Success, &p, g, later);
            assert!(!held(&s, "m") && s.cooldowns.is_empty(), "{case}: reversed");
            // A lease picked after the move answers the key it was picked under.
            let (mut s, g) = reserved(start);
            s.migrate_model_keys(&c, to_upper, t1);
            let fresh = s.generation;
            assert!((fresh.wrapping_sub(g) as i32) > 0, "{case}: the move took a generation");
            s.record_picked(&c, "m", &transient(), &p, fresh, later);
            assert_eq!(s.wait(&c, "m", later), Some(secs(40)), "{case}: its own key");
            assert!(held(&s, "M"), "{case}: the moved reservation is not its own");
            // History of a replaced revision never applies.
            let (mut s, g) = reserved(start);
            s.migrate_model_keys(&c, to_upper, t1);
            let mut replaced = c.clone();
            replaced.revision += 1;
            s.migrate_model_keys(&replaced, unchanged, t1);
            assert!(s.moved.is_empty(), "{case}: pruned with its revision");
            s.record_picked(&replaced, "m", &Outcome::Success, &p, g, later);
            assert!(held(&s, "M"), "{case}: no history for the new revision");
        }
        // Both orders of one answer and one migration: the answer reaches the state.
        for accept in [false, true] {
            for answer_first in [false, true] {
                let case = format!("accept {accept}, answer first {answer_first}");
                let (mut s, g) = reserved(0);
                let answer = |s: &mut Scheduler| {
                    if accept {
                        s.accept_probe_picked(&c, "m", g, later);
                    } else {
                        s.record_picked(&c, "m", &Outcome::Success, &p, g, later);
                    }
                };
                if answer_first {
                    answer(&mut s);
                    s.migrate_model_keys(&c, to_upper, later);
                } else {
                    s.migrate_model_keys(&c, to_upper, later);
                    answer(&mut s);
                }
                assert!(!held(&s, "M") && !held(&s, "m"), "{case}");
            }
        }
    }

    /// Sol review of #136 at `abcbac05` (finding 3): accepting a carried reservation keeps
    /// its generation as a fence, so an older lease's late failure cannot re-cool the
    /// recovered key, as with an accepted bounded window. A newer lease's failure still
    /// cools it.
    #[test]
    fn an_accepted_carried_hold_keeps_its_fence_against_older_leases() {
        let t0 = Instant::now();
        let p = Policy {
            max_trusted_cooldown: secs(60),
            ..Policy::default()
        };
        let c = cred("a", serde_json::json!({}));
        let fail = |status: u16, retry: u64| {
            let mut e = ExecError::local(status, FailureScope::Model, "slow down".to_owned());
            e.retry_after = Some(secs(retry));
            Outcome::Failure(e)
        };
        let key_of = |m: &str| -> String { if m == "m" { "M".into() } else { m.to_owned() } };
        let t1 = t0 + secs(61);
        let late = t0 + secs(80);
        for carried in [true, false] {
            let mut s = Scheduler::default();
            let old = s.generation;
            s.record(&c, "m", &fail(429, 3600), &p, t0);
            if carried {
                s.record(&c, "M", &fail(503, 60), &p, t0 + secs(1));
            }
            let g = s.reserve_probe(&c, "m", t1);
            if carried {
                assert!(s.migrate_model_keys(&c, key_of, t1));
                assert!(
                    !s.cooldowns[&(c.id.clone(), "M".to_owned())].trust.bounded,
                    "an unbounded owner"
                );
            }
            let key = if carried { "M" } else { "m" };
            s.accept_probe_picked(&c, "m", g, t1 + secs(1));
            assert_eq!(s.wait(&c, key, late), None, "carried {carried}: accepted");
            s.record_picked(&c, "m", &fail(503, 65), &p, old, late);
            assert_eq!(
                s.wait(&c, key, late),
                None,
                "carried {carried}: an older lease's failure"
            );
            // A lease picked now is picked under the current key.
            let newer = s.generation;
            s.record_picked(&c, key, &fail(503, 65), &p, newer, late);
            assert_eq!(
                s.wait(&c, key, late),
                Some(secs(65)),
                "carried {carried}: a newer lease's"
            );
        }
    }

    #[test]
    fn forced_cooling_uses_fallback_and_quota_does_not_reuse_transient_state() {
        let now = Instant::now();
        // Go: a forced cooldown re-enables the normal policy despite disable_cooling
        // (conductor_cooldown.go MarkResult), so the status decides the duration.
        for (status, seconds) in [(401, 1800), (404, 43200), (429, 1), (503, 60)] {
            let c = cred(
                "a",
                serde_json::json!({"disable_cooling":true,
                "request_scoped_errors":[{"status":status,"match":["forced"],"action":"stop-and-cooldown"}]}),
            );
            let mut s = Scheduler::default();
            s.record(
                &c,
                "m",
                &Outcome::Failure(ExecError::local(status, FailureScope::Credential, "forced")),
                &Policy::default(),
                now,
            );
            assert_eq!(
                s.wait(&c, "m", now),
                Some(Duration::from_secs(seconds)),
                "status {status}"
            );
        }
        // With transient cooldowns disabled, the forced cooldown falls back to one minute.
        let c = cred(
            "a",
            serde_json::json!({"request_scoped_errors":[{"status":503,"match":["forced"],"action":"continue-and-cooldown"}]}),
        );
        let no_transient = Policy {
            transient_error_cooldown_seconds: -1,
            ..Policy::default()
        };
        let mut s = Scheduler::default();
        let forced = Outcome::Failure(ExecError::local(503, FailureScope::Credential, "forced"));
        s.record(&c, "m", &forced, &no_transient, now);
        assert_eq!(s.wait(&c, "m", now), Some(Duration::from_secs(60)));
        let plain = Outcome::Failure(ExecError::local(503, FailureScope::Credential, "plain"));
        let mut s = Scheduler::default();
        s.record(&c, "m", &plain, &no_transient, now);
        assert_eq!(
            s.wait(&c, "m", now),
            None,
            "negative transient seconds disable 503 cooldowns"
        );
        let c = cred("a", serde_json::json!({}));
        let p = Policy::default();
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(503, FailureScope::Model, "transient")),
            &p,
            now,
        );
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(429, FailureScope::Model, "quota")),
            &p,
            now,
        );
        assert!(
            s.quota_cooling(&c, "m", now),
            "quota must replace transient classification"
        );
        assert_eq!(
            s.wait(&c, "m", now),
            Some(Duration::from_secs(60)),
            "live deadline never shortened"
        );
        let mut hint = ExecError::local(418, FailureScope::Model, "other status");
        hint.retry_after = Some(Duration::from_secs(900));
        s.record(&c, "other", &Outcome::Failure(hint), &p, now);
        assert_eq!(
            s.wait(&c, "other", now),
            Some(Duration::from_secs(60)),
            "unlisted statuses ignore hint"
        );
    }

    /// Configured channel names and credential providers share the saved-config
    /// case-normalization policy, including U+0130.
    #[test]
    fn oauth_rule_channels_normalize_configured_provider_names() {
        let cfg = crate::config::Config::parse(
            "oauth:\n  request-scoped-errors:\n    HİGH:\n      - {status: 503, match: [boom], action: stop}\n",
        )
        .unwrap();
        let c = crate::config::credentials::from_file(
            &cfg,
            std::path::Path::new("/auth"),
            std::path::Path::new("/auth/a.json"),
            r#"{"type":"HİGH","access_token":"t"}"#.as_bytes(),
        )
        .unwrap()
        .unwrap();
        let action = crate::gateway::management::policy(&cfg)
            .error_action(&c, &ExecError::local(503, FailureScope::Request, "boom"));
        assert!(action.matched && action.stop);
    }

    /// Go matches rules against a local missing-thread error's structured body, which
    /// names `not_found_error`; its message does not.
    #[test]
    fn rules_match_the_structured_body_of_a_missing_thread() {
        let c = cred(
            "a",
            serde_json::json!({"request_scoped_errors":[{"status":404,"match":["not_found_error"],"action":"continue"}]}),
        );
        let e = ExecError::local(404, FailureScope::Request, crate::providers::claude::THREAD_NOT_FOUND);
        let action = Policy::default().error_action(&c, &e);
        assert!(action.matched && !action.stop);
        // Any other 404 is matched by its text, including an upstream answer with the
        // same words.
        let other = ExecError::local(404, FailureScope::Request, "not found");
        assert!(!Policy::default().error_action(&c, &other).matched);
        let mut upstream = e.clone();
        upstream
            .headers
            .insert(axum::http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(!Policy::default().error_action(&c, &upstream).matched);
    }

    #[test]
    fn rules_are_ordered_status_and_body_matches_with_canonical_precedence() {
        let c = cred(
            "a",
            serde_json::json!({"disable_cooling":true, "request_scoped_errors":[
            {"status":429,"match":[],"action":"stop"},
            {"status":500,"match":["quota"],"action":"stop"},
            {"status":429,"match-regexr":["[", "quota [0-9]+"],"action":" CONTINUE-AND-COOLDOWN "},
            {"status":429,"match":["quota"],"action":"stop"}]}),
        );
        let p = Policy::default();
        let e = ExecError::local(429, FailureScope::Request, "quota 12");
        let action = p.error_action(&c, &e);
        assert!(!action.stop);
        assert!(action.cooldown && action.force_cooldown);
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.record(&c, "m", &Outcome::Failure(e), &p, now);
        assert!(
            s.wait(&c, "m", now).is_some(),
            "force cooling bypasses disabled cooling"
        );
        let c = cred(
            "a",
            serde_json::json!({"request_retry":0, "request-retry":5,
            "disable_cooling":false,"disable-cooling":true}),
        );
        assert_eq!(p.retry_limit(&c), 0);
        assert!(!p.cooling_disabled(&c));
        let legacy = cred(
            "legacy",
            serde_json::json!({"request_retry":null,"request-retry":2,
            "disable_cooling":"TrUe","disable-cooling":1}),
        );
        assert_eq!(
            p.retry_limit(&legacy),
            2,
            "invalid canonical override permits legacy fallback"
        );
        assert!(
            p.cooling_disabled(&legacy),
            "Go ParseBool rejects mixed case; numeric legacy accepted"
        );
        assert!(!p.cooling_disabled(&cred("numeric", serde_json::json!({"disable_cooling":0}))));
        assert_eq!(
            Policy {
                request_retry: 3,
                ..Default::default()
            }
            .retry_limit(&cred("b", serde_json::json!({"request_retry":"-1"}))),
            3
        );
        for scope in [FailureScope::Request, FailureScope::Transport] {
            let mut s = Scheduler::default();
            s.record(
                &c,
                "m",
                &Outcome::Failure(ExecError::local(502, scope, "fault")),
                &p,
                now,
            );
            assert_eq!(s.wait(&c, "m", now), None);
        }
    }

    // ---- soonest-reset (cliproxy-rs addition) ----

    const DAY: u64 = 24 * 3600;

    fn epoch(t: SystemTime) -> String {
        t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().to_string()
    }

    /// Claude's measured headers observed at `now`: the 7-day reset `weekly` seconds
    /// later and the 5-hour window's status and reset.
    fn claude(now: SystemTime, weekly: u64, five_hour: &str, five_hour_reset: SystemTime) -> Windows {
        claude_at(now, now, weekly, five_hour, five_hour_reset)
    }

    /// [`claude`] observed at `observed` and read at `now`.
    fn claude_at(
        observed: SystemTime,
        now: SystemTime,
        weekly: u64,
        five_hour: &str,
        five_hour_reset: SystemTime,
    ) -> Windows {
        let signals: std::collections::BTreeMap<String, String> = [
            ("Anthropic-Ratelimit-Unified-7d-Status", "allowed".to_owned()),
            ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.40".to_owned()),
            (
                "Anthropic-Ratelimit-Unified-7d-Reset",
                epoch(observed + Duration::from_secs(weekly)),
            ),
            ("Anthropic-Ratelimit-Unified-5h-Status", five_hour.to_owned()),
            ("Anthropic-Ratelimit-Unified-5h-Reset", epoch(five_hour_reset)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        Windows::observed("claude", &signals, observed, now)
    }

    fn soonest() -> Policy {
        Policy {
            strategy: Strategy::SoonestReset,
            ..Default::default()
        }
    }

    /// The asymmetric case: `a` resets in four days and `b` in one, so fill-first (id
    /// order) would take `a` and round-robin would alternate.
    #[test]
    fn soonest_reset_spends_the_earliest_weekly_window_first() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let in_an_hour = wall + Duration::from_secs(3600);
        // Both observed at `wall`, read at `now`; `b`'s 5-hour window in `b_five_hour`.
        let ranks_at = |b_five_hour: &'static str, now: SystemTime| {
            let (wa, wb) = (
                claude_at(wall, now, 4 * DAY, "allowed", in_an_hour),
                claude_at(wall, now, DAY, b_five_hour, in_an_hour),
            );
            move |cred: &Credential| if cred.id == "a" { wa } else { wb }
        };
        let policy = soonest();
        let mut s = Scheduler::default();
        let now = Instant::now();
        let ranks = ranks_at("allowed", wall);
        for _ in 0..3 {
            let picked = s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &ranks, now);
            assert_eq!(picked.unwrap().id, "b", "the sooner weekly reset is used up first");
        }
        // `b` cools on a 429: the next soonest takes over.
        s.record(
            &b,
            "m",
            &Outcome::Failure(ExecError::local(429, FailureScope::Credential, "quota")),
            &policy,
            now,
        );
        let ready: Vec<&Credential> = [&a, &b].into_iter().filter(|x| s.wait(x, "m", now).is_none()).collect();
        assert_eq!(ready.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(
            s.pick_ranked(&tag(&ready), &selection("m"), &policy, &ranks, now)
                .unwrap()
                .id,
            "a"
        );
        // Without the cooldown, `b`'s used-up 5-hour window also hands over to `a`...
        let mut s = Scheduler::default();
        let exhausted = ranks_at("rejected", wall);
        for _ in 0..2 {
            assert_eq!(
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &exhausted, now)
                    .unwrap()
                    .id,
                "a"
            );
        }
        // ...until that window resets, an hour later.
        let reset = ranks_at("rejected", in_an_hour + Duration::from_secs(1));
        assert_eq!(
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &reset, now)
                .unwrap()
                .id,
            "b"
        );
    }

    /// Accounts with no known reset get one probe request each, then rank by what they
    /// reported; one that reported nothing comes after the known resets.
    #[test]
    fn soonest_reset_probes_unknown_accounts_once_then_ranks_them() {
        let wall = SystemTime::now();
        let creds: Vec<Credential> = ["a", "b", "c", "d"]
            .iter()
            .map(|id| cred(id, serde_json::json!({})))
            .collect();
        let [a, b, c, d] = [&creds[0], &creds[1], &creds[2], &creds[3]];
        let in_an_hour = wall + Duration::from_secs(3600);
        // `d` resets in 3 days, `c` is used up, `a` and `b` were never observed.
        let known = |x: &Credential| match x.id.as_str() {
            "c" => claude(wall, DAY, "rejected", in_an_hour),
            "d" => claude(wall, 3 * DAY, "allowed", in_an_hour),
            _ => Windows::default(),
        };
        let policy = soonest();
        let mut s = Scheduler::default();
        let now = Instant::now();
        let pick = |s: &mut Scheduler, set: &[&Credential], ranks: &Ranks<'_>| {
            s.pick_ranked(&tag(set), &selection("m"), &policy, ranks, now)
                .unwrap()
                .id
                .clone()
        };
        // One probe each for the unknown accounts, then the known reset.
        let order: Vec<String> = (0..4).map(|_| pick(&mut s, &[a, b, c, d], &known)).collect();
        assert_eq!(order, ["a", "b", "d", "d"]);
        // `a`'s probe answered with a reset in 12 hours: it now ranks by it, ahead of
        // `d`; `b`'s answer reported nothing, so it stays behind the known resets.
        let learned = |x: &Credential| match x.id.as_str() {
            "a" => claude(wall + Duration::from_secs(1), 12 * 3600, "allowed", in_an_hour),
            _ => known(x),
        };
        assert_eq!(pick(&mut s, &[a, b, c, d], &learned), "a");
        assert_eq!(pick(&mut s, &[b, c, d], &learned), "d");
        assert_eq!(
            pick(&mut s, &[b, c], &learned),
            "b",
            "probed and unknown, still before used-up"
        );
        assert_eq!(
            pick(&mut s, &[c], &learned),
            "c",
            "a used-up account is the last resort"
        );
        // When `d`'s weekly reset passes, it is unknown again and gets a new probe.
        let passed = |x: &Credential| match x.id.as_str() {
            "d" => claude_at(
                wall,
                wall + Duration::from_secs(3 * DAY + 1),
                3 * DAY,
                "allowed",
                in_an_hour,
            ),
            _ => learned(x),
        };
        assert_eq!(pick(&mut s, &[a, b, d], &passed), "d");
        assert_eq!(pick(&mut s, &[a, b, d], &passed), "a");
    }

    #[test]
    fn soonest_reset_rotates_equal_ranks() {
        let wall = SystemTime::now();
        let creds: Vec<Credential> = ["a", "b"].iter().map(|id| cred(id, serde_json::json!({}))).collect();
        let in_an_hour = wall + Duration::from_secs(3600);
        // The same reset for both.
        let ranks = |_: &Credential| claude(wall, 2 * DAY, "allowed", in_an_hour);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let turns: Vec<String> = (0..4)
            .map(|_| {
                s.pick_ranked(&tag(&[&creds[0], &creds[1]]), &selection("m"), &soonest(), &ranks, now)
                    .unwrap()
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(turns, ["a", "b", "a", "b"]);
    }

    #[test]
    fn soonest_reset_never_moves_a_session_pin() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let in_an_hour = wall + Duration::from_secs(3600);
        let ranks = |x: &Credential| claude(wall, if x.id == "a" { 4 * DAY } else { DAY }, "allowed", in_an_hour);
        let policy = Policy {
            session_affinity: true,
            ..soonest()
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut pinned = selection("m");
        pinned.session = Some("claude:thread-1".into());
        // The thread starts while only `a` is available, and keeps `a` afterwards.
        assert_eq!(
            s.pick_ranked(&tag(&[&a]), &pinned, &policy, &ranks, now).unwrap().id,
            "a"
        );
        for _ in 0..2 {
            assert_eq!(
                s.pick_ranked(&tag(&[&a, &b]), &pinned, &policy, &ranks, now)
                    .unwrap()
                    .id,
                "a"
            );
        }
        // A new thread starts on the soonest reset.
        let mut other = selection("m");
        other.session = Some("claude:thread-2".into());
        assert_eq!(
            s.pick_ranked(&tag(&[&a, &b]), &other, &policy, &ranks, now).unwrap().id,
            "b"
        );
    }

    #[test]
    fn default_strategy_stays_round_robin_and_ignores_resets() {
        assert_eq!(Policy::default().strategy, Strategy::RoundRobin);
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let ranks = |x: &Credential| claude(wall, if x.id == "a" { 4 * DAY } else { DAY }, "allowed", wall);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let turns: Vec<String> = (0..4)
            .map(|_| {
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &Policy::default(), &ranks, now)
                    .unwrap()
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(turns, ["a", "b", "a", "b"]);
    }

    #[test]
    fn soonest_reset_in_mixed_providers_stays_in_the_first_group() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let x = cred("x", serde_json::json!({}));
        let in_an_hour = wall + Duration::from_secs(3600);
        // The second provider's `x` resets soonest, but fill-first order picks the group.
        let ranks = |c: &Credential| {
            let days = match c.id.as_str() {
                "a" => 4,
                "b" => 2,
                _ => 1,
            };
            claude(wall, days * DAY, "allowed", in_an_hour)
        };
        let sel = Selection {
            providers: vec!["claude".into(), "codex".into()],
            model: "m".into(),
            ..Default::default()
        };
        let candidates = [(&a, "claude"), (&b, "claude"), (&x, "codex")];
        let mut s = Scheduler::default();
        let picked = s.pick_ranked(&candidates, &sel, &soonest(), &ranks, Instant::now());
        assert_eq!(picked.unwrap().id, "b");
    }

    #[test]
    fn windows_read_claude_and_codex_signals() {
        let now = SystemTime::now();
        let map = |pairs: &[(&str, String)]| -> std::collections::BTreeMap<String, String> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()
        };
        // A weekly reset already behind is unknown, not "soonest".
        let stale = map(&[(
            "Anthropic-Ratelimit-Unified-7d-Reset",
            epoch(now - Duration::from_secs(60)),
        )]);
        let w = Windows::observed("claude", &stale, now, now);
        assert_eq!(
            (
                w.weekly_reset,
                w.rolled_over.map(|r| (r.window, epoch(r.at))),
                w.exhausted
            ),
            (
                None,
                Some((WindowId::Claude7d, epoch(now - Duration::from_secs(60)))),
                false
            )
        );
        // Utilization 1.0 exhausts the 5-hour window until its reset.
        let full = map(&[
            ("Anthropic-Ratelimit-Unified-5h-Utilization", "1.0".into()),
            (
                "Anthropic-Ratelimit-Unified-5h-Reset",
                epoch(now + Duration::from_secs(600)),
            ),
        ]);
        assert!(Windows::observed("claude", &full, now, now).exhausted);
        assert!(!Windows::observed("claude", &full, now, now + Duration::from_secs(601)).exhausted);
        // Codex: the longer window is weekly whichever header carries it; reset-after
        // counts from the observation.
        let observed = now - Duration::from_secs(100);
        let codex = map(&[
            ("X-Codex-Primary-Used-Percent", "100".into()),
            ("X-Codex-Primary-Window-Minutes", "300".into()),
            ("X-Codex-Primary-Reset-After-Seconds", "3600".into()),
            ("X-Codex-Secondary-Used-Percent", "40".into()),
            ("X-Codex-Secondary-Window-Minutes", "10080".into()),
            ("X-Codex-Secondary-Reset-At", epoch(now + Duration::from_secs(2 * DAY))),
        ]);
        let w = Windows::observed("codex", &codex, observed, now);
        assert!(w.exhausted, "the 5-hour primary is used up");
        assert_eq!(
            w.weekly_reset.map(epoch),
            Some(epoch(now + Duration::from_secs(2 * DAY)))
        );
        assert!(!Windows::observed("codex", &codex, observed, observed + Duration::from_secs(3601)).exhausted);
        let weekly_primary = map(&[
            ("X-Codex-Primary-Used-Percent", "51".into()),
            ("X-Codex-Primary-Window-Minutes", "10080".into()),
            ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(3 * DAY))),
        ]);
        let w = Windows::observed("codex", &weekly_primary, now, now);
        assert_eq!(
            (w.weekly_reset.map(epoch), w.exhausted),
            (Some(epoch(now + Duration::from_secs(3 * DAY))), false)
        );
        let reached = map(&[("X-Codex-Limit-Reached", "True".into())]);
        assert!(Windows::observed("codex", &reached, now, now).exhausted);
        // Another provider's headers mean nothing here.
        let w = Windows::observed("gemini", &codex, now, now);
        assert_eq!((w.weekly_reset, w.exhausted), (None, false));
    }

    // ---- soonest-reset review fixes ----

    fn signals(pairs: &[(&str, String)]) -> std::collections::BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()
    }

    /// P1: an account answering with quota signals but no weekly reset is probed once;
    /// each new answer (a newer observation) must not re-arm the probe, or it would take
    /// every request ahead of an account with a known reset.
    #[test]
    fn soonest_reset_answers_without_a_reset_do_not_re_arm_the_probe() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let policy = soonest();
        let mut s = Scheduler::default();
        let now = Instant::now();
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let mut picks = Vec::new();
        for i in 0..5u64 {
            // `a` has answered `i` times, each time with a fresh 5-hour status only.
            let a_seen = (i > 0).then(|| {
                let seen = wall + Duration::from_secs(i);
                Windows::observed(
                    "claude",
                    &signals(&[("Anthropic-Ratelimit-Unified-5h-Status", "allowed".into())]),
                    seen,
                    seen,
                )
            });
            let ranks = |x: &Credential| {
                if x.id == "a" {
                    a_seen.unwrap_or_default()
                } else {
                    b_known
                }
            };
            picks.push(
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &ranks, now)
                    .unwrap()
                    .id
                    .clone(),
            );
        }
        assert_eq!(picks, ["a", "b", "b", "b", "b"]);
    }

    /// The probe is reserved when picked: one that fails before any header arrives (no
    /// new observation) is spent, so the next picks go to the known reset.
    #[test]
    fn soonest_reset_a_probe_that_fails_before_headers_is_spent() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let ranks = |x: &Credential| if x.id == "a" { Windows::default() } else { b_known };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut pick = || {
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone()
        };
        assert_eq!(pick(), "a", "the probe");
        assert_eq!([pick(), pick()], ["b", "b"]);
    }

    /// A known reset that passes rolls the window over and re-arms exactly one probe.
    #[test]
    fn soonest_reset_re_arms_only_on_a_rollover() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let a_reset = wall + Duration::from_secs(60);
        // `a` reported a weekly reset in 60 s; read 61 s later it has rolled over.
        let a_rolled = |seen: SystemTime| {
            Windows::observed(
                "claude",
                &signals(&[("Anthropic-Ratelimit-Unified-7d-Reset", epoch(a_reset))]),
                seen,
                wall + Duration::from_secs(61),
            )
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut picks = Vec::new();
        for i in 0..3u64 {
            let a_now = a_rolled(wall + Duration::from_secs(i));
            let ranks = |x: &Credential| if x.id == "a" { a_now } else { b_known };
            picks.push(
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                    .unwrap()
                    .id
                    .clone(),
            );
        }
        assert_eq!(picks, ["a", "b", "b"], "one probe per rollover");
        // The next weekly rollover re-arms it once more.
        let next = a_reset + Duration::from_secs(7 * DAY);
        let later = Windows::observed(
            "claude",
            &signals(&[("Anthropic-Ratelimit-Unified-7d-Reset", epoch(next))]),
            wall,
            next + Duration::from_secs(1),
        );
        let ranks = |x: &Credential| if x.id == "a" { later } else { b_known };
        let mut pick = || {
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone()
        };
        assert_eq!([pick(), pick()], ["a", "b"]);
    }

    /// Codex answers with `Reset-After-Seconds: 0` and no `Reset-At`: the reset is the
    /// observation time itself, which must not count as a new rollover on every answer.
    #[test]
    fn soonest_reset_zero_relative_resets_do_not_re_arm_the_probe() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let zero = signals(&[
            ("X-Codex-Secondary-Used-Percent", "0".into()),
            ("X-Codex-Secondary-Window-Minutes", "10080".into()),
            ("X-Codex-Secondary-Reset-After-Seconds", "0".into()),
        ]);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut picks = Vec::new();
        for i in 0..4u64 {
            // `a` has answered `i` times, each identical answer observed a second later
            // and read a second after that.
            let a_now = (i > 0).then(|| {
                let seen = wall + Duration::from_secs(2 * i);
                Windows::observed("codex", &zero, seen, seen + Duration::from_secs(1))
            });
            let ranks = |x: &Credential| {
                if x.id == "a" {
                    a_now.unwrap_or_default()
                } else {
                    b_known
                }
            };
            picks.push(
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                    .unwrap()
                    .id
                    .clone(),
            );
        }
        assert_eq!(picks, ["a", "b", "b", "b"]);
        // The zero delay still ends a used-up window now.
        let used_up = signals(&[
            ("X-Codex-Primary-Used-Percent", "100".into()),
            ("X-Codex-Primary-Reset-After-Seconds", "0".into()),
        ]);
        assert!(!Windows::observed("codex", &used_up, wall, wall).exhausted);
    }

    /// Relative resets read around a boundary differ by rounding; rollovers less than
    /// half a window apart are the same one, so they never re-arm the probe twice.
    #[test]
    fn soonest_reset_rollovers_within_half_a_window_are_one_rollover() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        // `a` reports its weekly reset `after` seconds from an observation at `seen`.
        let codex = |seen: SystemTime, after: u64, read: SystemTime| {
            Windows::observed(
                "codex",
                &signals(&[
                    ("X-Codex-Secondary-Window-Minutes", "10080".into()),
                    ("X-Codex-Secondary-Reset-After-Seconds", after.to_string()),
                ]),
                seen,
                read,
            )
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut pick = |a_now: Windows| {
            let ranks = |x: &Credential| if x.id == "a" { a_now } else { b_known };
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone()
        };
        let boundary = wall + Duration::from_secs(600);
        // Reset reached: probed once.
        assert_eq!(pick(codex(wall, 600, boundary + Duration::from_secs(1))), "a");
        // Lagging answers keep reporting one second left, each from a later observation.
        for i in 1..4u64 {
            let seen = boundary + Duration::from_secs(i);
            assert_eq!(pick(codex(seen, 1, seen + Duration::from_secs(2))), "b", "answer {i}");
        }
        // A week later the window really rolls over again: one more probe.
        let next = boundary + Duration::from_secs(7 * DAY);
        assert_eq!(
            pick(codex(next - Duration::from_secs(5), 5, next + Duration::from_secs(1))),
            "a"
        );
        assert_eq!(
            pick(codex(next - Duration::from_secs(5), 5, next + Duration::from_secs(1))),
            "b"
        );
    }

    /// The oracle's sequence: a probe made for one window's rollover must not suppress a
    /// later rollover of another window.
    #[test]
    fn soonest_reset_probe_markers_are_kept_per_window() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 5 * DAY, "allowed", wall + Duration::from_secs(3600));
        let r = wall + Duration::from_secs(600);
        let after = |t: SystemTime, secs: u64| t + Duration::from_secs(secs);
        // 1. Only `Secondary-Reset-At: R` and no lengths: secondary is taken as weekly.
        let partial = signals(&[("X-Codex-Secondary-Reset-At", epoch(r))]);
        // 2. The probe's answer is complete: the weekly window is primary, resetting at
        //    R + 1 day; secondary is the 5-hour window.
        let complete = signals(&[
            ("X-Codex-Primary-Used-Percent", "10".into()),
            ("X-Codex-Primary-Window-Minutes", "10080".into()),
            ("X-Codex-Primary-Reset-At", epoch(after(r, DAY))),
            ("X-Codex-Secondary-Used-Percent", "10".into()),
            ("X-Codex-Secondary-Window-Minutes", "300".into()),
            ("X-Codex-Secondary-Reset-At", epoch(after(r, 5 * 3600))),
        ]);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut pick = |a_now: Windows| {
            let ranks = |x: &Credential| if x.id == "a" { a_now } else { b_known };
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone()
        };
        // Just after R, `a`'s secondary rolled over: its probe.
        let w = Windows::observed("codex", &partial, wall, after(r, 1));
        assert_eq!(w.rolled_over.map(|r| r.window), Some(WindowId::CodexSecondary));
        assert_eq!(pick(w), "a");
        // The answer reports primary resetting in a day, sooner than `b`: `a` keeps it.
        assert_eq!(
            pick(Windows::observed("codex", &complete, after(r, 1), after(r, 2))),
            "a"
        );
        // 3. Just after R + 1 day, primary rolls over: one probe, not suppressed by the
        //    secondary's marker R (R + 1 day is within half of primary's week of R).
        let w = Windows::observed("codex", &complete, after(r, 1), after(r, DAY + 1));
        assert_eq!(w.rolled_over.map(|r| r.window), Some(WindowId::CodexPrimary));
        assert_eq!(pick(w), "a");
        assert_eq!(pick(w), "b", "probed for that rollover");
    }

    /// P2: a management reset clears the probe record (the account is probed again) and
    /// leaves session affinity alone.
    #[test]
    fn soonest_reset_management_reset_re_arms_the_probe_and_keeps_affinity() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let ranks = |x: &Credential| if x.id == "a" { Windows::default() } else { b_known };
        let policy = Policy {
            session_affinity: true,
            ..soonest()
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut thread = selection("m");
        thread.session = Some("claude:thread-1".into());
        let mut pick = |sel: &Selection, set: &[&Credential]| {
            s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone()
        };
        // The thread starts on `a` while it is the only account: that was `a`'s probe.
        assert_eq!(pick(&thread, &[&a]), "a");
        let fresh = selection("m");
        assert_eq!(pick(&fresh, &[&a, &b]), "b");
        s.reset_cooldowns("a");
        let mut pick = |sel: &Selection, set: &[&Credential]| {
            s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone()
        };
        assert_eq!(pick(&fresh, &[&a, &b]), "a", "probed again");
        assert_eq!(pick(&fresh, &[&a, &b]), "b");
        assert_eq!(pick(&thread, &[&a, &b]), "a", "the pin is kept");
    }

    /// P2: an oversized finite window length neither panics nor holds a used-up window
    /// past the missing-length policy (five hours).
    #[test]
    fn windows_survive_unrepresentable_window_lengths() {
        let now = SystemTime::now();
        for (used, exhausted) in [("0", false), ("100", true)] {
            let huge = signals(&[
                ("X-Codex-Primary-Used-Percent", used.into()),
                ("X-Codex-Primary-Window-Minutes", "1e308".into()),
            ]);
            assert_eq!(
                Windows::observed("codex", &huge, now, now).exhausted,
                exhausted,
                "{used}%"
            );
            let later = now + Duration::from_secs(5 * 3600 + 1);
            assert!(
                !Windows::observed("codex", &huge, now, later).exhausted,
                "{used}% after five hours"
            );
        }
        // Long but representable lengths still count.
        let long = signals(&[
            ("X-Codex-Primary-Used-Percent", "100".into()),
            ("X-Codex-Primary-Window-Minutes", "1e9".into()),
        ]);
        assert!(Windows::observed("codex", &long, now, now + Duration::from_secs(DAY)).exhausted);
    }

    /// P2: `X-Codex-Limit-Reached` ends with the used-up window's own reset; the
    /// five-hour fallback applies only when no window reports a reset.
    #[test]
    fn codex_limit_reached_expires_with_the_window_reset() {
        let now = SystemTime::now();
        let flagged = signals(&[
            ("X-Codex-Limit-Reached", "true".into()),
            ("X-Codex-Primary-Used-Percent", "100".into()),
            ("X-Codex-Primary-Window-Minutes", "300".into()),
            ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(60))),
        ]);
        assert!(Windows::observed("codex", &flagged, now, now).exhausted);
        assert!(!Windows::observed("codex", &flagged, now, now + Duration::from_secs(61)).exhausted);
        // No window used up: the flag holds until the soonest reported reset.
        let below = signals(&[
            ("X-Codex-Limit-Reached", "true".into()),
            ("X-Codex-Primary-Used-Percent", "40".into()),
            ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(600))),
        ]);
        assert!(Windows::observed("codex", &below, now, now + Duration::from_secs(599)).exhausted);
        assert!(!Windows::observed("codex", &below, now, now + Duration::from_secs(601)).exhausted);
        // No reset anywhere: five hours.
        let bare = signals(&[("X-Codex-Limit-Reached", "true".into())]);
        assert!(Windows::observed("codex", &bare, now, now + Duration::from_secs(5 * 3600 - 1)).exhausted);
        assert!(!Windows::observed("codex", &bare, now, now + Duration::from_secs(5 * 3600 + 1)).exhausted);
    }

    /// P2: Codex usage, reset and length are parsed independently, so a window whose
    /// usage is missing still reports its reset.
    #[test]
    fn codex_windows_parse_usage_reset_and_length_independently() {
        let now = SystemTime::now();
        let weekly = now + Duration::from_secs(3 * DAY);
        let no_usage = signals(&[
            ("X-Codex-Secondary-Window-Minutes", "10080".into()),
            ("X-Codex-Secondary-Reset-At", epoch(weekly)),
        ]);
        let w = Windows::observed("codex", &no_usage, now, now);
        assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), false));
        // Reset only, no usage or length: secondary is weekly.
        let reset_only = signals(&[("X-Codex-Secondary-Reset-After-Seconds", "7200".into())]);
        let w = Windows::observed("codex", &reset_only, now, now);
        assert_eq!(w.weekly_reset.map(epoch), Some(epoch(now + Duration::from_secs(7200))));
    }

    /// Both Codex windows, the primary the longer one: the primary is weekly.
    #[test]
    fn codex_primary_longer_than_secondary_is_the_weekly_window() {
        let now = SystemTime::now();
        let weekly = now + Duration::from_secs(3 * DAY);
        let both = signals(&[
            ("X-Codex-Primary-Used-Percent", "51".into()),
            ("X-Codex-Primary-Window-Minutes", "10080".into()),
            ("X-Codex-Primary-Reset-At", epoch(weekly)),
            ("X-Codex-Secondary-Used-Percent", "100".into()),
            ("X-Codex-Secondary-Window-Minutes", "300".into()),
            ("X-Codex-Secondary-Reset-After-Seconds", "3600".into()),
        ]);
        let w = Windows::observed("codex", &both, now, now);
        assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), true));
        let w = Windows::observed("codex", &both, now, now + Duration::from_secs(3601));
        assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), false));
    }
}
