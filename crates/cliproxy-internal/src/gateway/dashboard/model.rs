//! What the dashboard shows, derived only from what the Management API reports: account
//! states and limits (`/credentials`, config API keys, limit checks), request records
//! (history rows and live usage records) and server log lines. Pure: no I/O.

use std::collections::BTreeMap;

use serde_json::Value;

use super::fmt::{self, parse_time, span};

/// Providers with a sign-in on Accounts.
pub(crate) const SIGN_INS: [&str; 4] = ["claude", "codex", "xai", "meta"];

pub(crate) fn label(id: &str) -> String {
    match id {
        "claude" | "anthropic" => "Claude".into(),
        "codex" => "Codex".into(),
        "xai" => "xAI".into(),
        "meta" => "Meta".into(),
        other => other.into(),
    }
}

pub(crate) fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn b(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn int(v: Option<&Value>) -> i64 {
    v.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

/// The provider id of an account (`anthropic` reads as `claude`).
pub(crate) fn provider(a: &Value) -> String {
    let p = [s(a, "provider"), s(a, "type")]
        .into_iter()
        .find(|v| !v.is_empty())
        .unwrap_or("unknown");
    p.replace("anthropic", "claude")
}

/// A provider API key as the server lists it among credentials.
pub(crate) fn is_api_key(a: &Value) -> bool {
    s(a, "account_type") == "api_key" || (b(a, "runtime_only") && a.get("account").is_some_and(Value::is_string))
}

/// The account's stable key: its auth index, else its file name.
pub(crate) fn key(a: &Value) -> String {
    let index = s(a, "auth_index");
    if index.is_empty() { s(a, "name") } else { index }.to_owned()
}

fn cred_name(a: &Value) -> String {
    ["email", "label", "account", "name"]
        .iter()
        .map(|k| s(a, k))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// The key shortened as Provider keys shows it; never the whole key.
pub(crate) fn key_hint(a: &Value) -> String {
    match a.get("account").and_then(Value::as_str).filter(|k| !k.is_empty()) {
        Some(k) => fmt::mask(k),
        None => format!("ID {}", s(a, "auth_index").chars().take(8).collect::<String>()),
    }
}

/// How an account is named everywhere. API keys of one group share a label, so a key is
/// its group and its shortened key.
pub(crate) fn account_name(a: &Value) -> String {
    if is_api_key(a) {
        let group = Some(s(a, "label")).filter(|l| !l.is_empty()).unwrap_or("API key");
        format!("{group} · {}", key_hint(a))
    } else {
        cred_name(a)
    }
}

pub(crate) fn with_provider(a: &Value) -> String {
    format!("{} ({})", account_name(a), label(&provider(a)))
}

/// The plan an account reports: Codex's ID-token `plan_type`, or Claude's organization
/// type with the usage multiple that ends its `rate_limit_tier`.
pub(crate) fn plan_name(a: &Value) -> String {
    if let Some(plan) = a
        .pointer("/id_token/plan_type")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    {
        return plan.into();
    }
    let kind = s(a, "organization_type");
    if provider(a) != "claude" || kind.is_empty() {
        return String::new();
    }
    let name = match kind {
        "claude_max" => "Max",
        "claude_pro" => "Pro",
        "claude_team" => "Team",
        "claude_enterprise" => "Enterprise",
        other => other,
    };
    let tier = s(a, "rate_limit_tier");
    match tier.rsplit_once('_').map(|(_, m)| m) {
        Some(m) if m.ends_with('x') && m[..m.len() - 1].chars().all(|c| c.is_ascii_digit()) && m.len() > 1 => {
            format!("{name} {m}")
        }
        _ => name.into(),
    }
}

pub(crate) fn subtitle(a: &Value) -> String {
    let p = label(&provider(a));
    let plan = plan_name(a);
    [
        if is_api_key(a) { format!("{p} API key") } else { p },
        if plan.is_empty() {
            String::new()
        } else {
            format!("{plan} plan")
        },
        s(a, "note").to_owned(),
    ]
    .into_iter()
    .filter(|v| !v.is_empty())
    .collect::<Vec<_>>()
    .join(", ")
}

/// An account that can sign in again in place: a sign-in provider's OAuth file.
pub(crate) fn can_sign_in_again(a: &Value) -> bool {
    SIGN_INS.contains(&provider(a).as_str()) && !b(a, "runtime_only") && s(a, "account_type") == "oauth"
}

/// The provider has a usage endpoint the server can call for this account.
pub(crate) fn has_limit_source(a: &Value) -> bool {
    matches!(provider(a).as_str(), "claude" | "codex") && !is_api_key(a)
}

pub(crate) fn can_check(a: &Value) -> bool {
    !b(a, "disabled") && has_limit_source(a)
}

/// Developer-key endpoints for a new API key group.
pub(crate) fn provider_endpoint(p: &str) -> &'static str {
    match p {
        "claude" => "https://api.anthropic.com",
        "codex" => "https://api.openai.com/v1",
        "xai" => "https://api.x.ai/v1",
        "meta" => "https://api.meta.ai/v1",
        _ => "",
    }
}

/// Config API keys are absent from `/credentials`. Joins the server-assigned auth index in
/// `/config` to `/observability/usage/api-keys` without inventing runtime health.
pub(crate) fn configured_accounts(config: &Value, usage: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for p in SIGN_INS {
        let groups = config.pointer(&format!("/api-keys/{p}")).and_then(Value::as_array);
        for group in groups.into_iter().flatten() {
            for k in group.get("keys").and_then(Value::as_array).into_iter().flatten() {
                let (Some(index), Some(secret)) = (
                    k.get("auth_index").and_then(Value::as_str),
                    k.get("api-key").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let base = k
                    .get("base-url")
                    .or_else(|| group.get("base-url"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let secret = secret.trim();
                let mut a = serde_json::json!({
                    "id": index, "name": index, "auth_index": index, "provider": p, "type": p,
                    "account_type": "api_key", "account": secret,
                    "label": Some(s(group, "name")).filter(|n| !n.is_empty()).unwrap_or("API key"),
                    "runtime_only": true, "configured_only": true, "status": "unknown", "disabled": false,
                    "status_message": "Configured provider key. The server reports its traffic separately, but does not report its runtime health here.",
                });
                if let Some(counts) = usage.get(p).and_then(|u| u.get(format!("{base}|{secret}")))
                    && let Some(map) = a.as_object_mut()
                {
                    for field in ["recent_requests", "success", "failed"] {
                        if let Some(v) = counts.get(field) {
                            map.insert(field.into(), v.clone());
                        }
                    }
                }
                out.push(a);
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Lamp {
    Bad,
    Warn,
    Ok,
    Off,
    Idle,
}

impl Lamp {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Lamp::Ok => "ok",
            Lamp::Warn => "warn",
            Lamp::Bad => "bad",
            Lamp::Off => "off",
            Lamp::Idle => "idle",
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Lamp::Ok => "Can serve now",
            Lamp::Warn => "Limited or cooling down",
            Lamp::Bad => "Needs attention",
            Lamp::Off => "Disabled",
            Lamp::Idle => "Configured (health unknown)",
        }
    }
    pub(crate) fn parse(v: &str) -> Option<Self> {
        Some(match v {
            "ok" => Lamp::Ok,
            "warn" => Lamp::Warn,
            "bad" => Lamp::Bad,
            "off" => Lamp::Off,
            "idle" => Lamp::Idle,
            _ => return None,
        })
    }
}

pub(crate) struct CredState {
    pub lamp: Lamp,
    pub label: String,
    pub detail: String,
    pub until: Option<i64>,
}

fn sign_in_again(message: &str) -> bool {
    let m = message.to_lowercase();
    m.split(|c: char| !c.is_ascii_digit()).any(|w| w == "401")
        || [
            "unauthorized",
            "unauthorised",
            "invalid_grant",
            "revoked",
            "refresh token",
            "refresh_token",
        ]
        .iter()
        .any(|w| m.contains(w))
}

/// One state per credential, derived only from fields `/credentials` reports.
pub(crate) fn cred_state(a: &Value, now: i64) -> CredState {
    let detail = s(a, "status_message").to_owned();
    if b(a, "disabled") {
        return CredState {
            lamp: Lamp::Off,
            label: "Disabled".into(),
            detail: String::new(),
            until: None,
        };
    }
    let all: Vec<&Value> = a
        .get("cooldowns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let at = |c: &Value, k: &str| parse_time(s(c, k)).unwrap_or(0);
    if let Some(c) = all
        .iter()
        .find(|c| s(c, "scope") != "model" && at(c, "recover_at") > now)
    {
        let (recover, retry) = (at(c, "recover_at"), at(c, "retry_at"));
        let next = if retry > now {
            format!("in {}", span(retry - now))
        } else {
            "on next request".into()
        };
        return CredState {
            lamp: Lamp::Warn,
            label: format!("Limited until {} · next check {next}", fmt::when(recover, now)),
            detail,
            until: Some(recover),
        };
    }
    let cooling: Vec<&&Value> = all.iter().filter(|c| at(c, "retry_at") > now).collect();
    let whole: Vec<&&&Value> = cooling.iter().filter(|c| s(c, "scope") != "model").collect();
    let mut until = whole.iter().map(|c| at(c, "retry_at")).min().unwrap_or(i64::MAX);
    if b(a, "unavailable")
        && let Some(t) = parse_time(s(a, "next_retry_after"))
    {
        until = until.min(t);
    }
    if until < i64::MAX && until > now {
        return CredState {
            lamp: Lamp::Warn,
            label: format!("Cooling {}", span(until - now)),
            detail,
            until: Some(until),
        };
    }
    if b(a, "unavailable") || s(a, "status") == "error" {
        let label = if sign_in_again(&detail) {
            "Sign in again"
        } else if b(a, "unavailable") {
            "Unavailable"
        } else {
            "Error"
        };
        return CredState {
            lamp: Lamp::Bad,
            label: label.into(),
            detail,
            until: None,
        };
    }
    let models = cooling.len() - whole.len();
    let detail = if models > 0 {
        format!("{models} model{} cooling", if models > 1 { "s" } else { "" })
    } else {
        String::new()
    };
    match s(a, "status") {
        "active" | "ok" | "" => CredState {
            lamp: Lamp::Ok,
            label: "Ready".into(),
            detail,
            until: None,
        },
        other => CredState {
            lamp: Lamp::Off,
            label: other.into(),
            detail,
            until: None,
        },
    }
}

/// The server's twenty ten-minute request buckets for an account; `None` when the server
/// did not report them (unknown, not zero).
pub(crate) struct Buckets {
    pub total: Vec<i64>,
    pub failed: Vec<i64>,
}

pub(crate) fn buckets(a: &Value) -> Option<Buckets> {
    let rows = a.get("recent_requests")?.as_array()?;
    Some(Buckets {
        total: rows
            .iter()
            .map(|r| int(r.get("success")) + int(r.get("failed")))
            .collect(),
        failed: rows.iter().map(|r| int(r.get("failed"))).collect(),
    })
}

/// One usage window: percent used (`None` when it does not apply) and its reset.
#[derive(Clone, Debug)]
pub(crate) struct Window {
    pub label: String,
    pub used: Option<f64>,
    pub reset: Option<i64>,
    pub detail: String,
}

fn clamp(n: f64) -> f64 {
    (n.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

fn codex_window(seconds: i64, fallback: &str) -> String {
    match seconds {
        18_000 => "5-hour limit".into(),
        604_800 => "Weekly limit".into(),
        s if s > 0 => format!("{} limit", span(s * 1000)),
        _ => fallback.into(),
    }
}

/// The windows of a usage read: Claude's `/api/oauth/usage` or Codex's `wham/usage`.
pub(crate) fn quota_windows(p: &str, payload: &Value, now: i64) -> Vec<Window> {
    let mut out = Vec::new();
    if p == "claude" {
        return claude_windows(payload);
    }
    if p == "codex" {
        let limits = payload.get("rate_limit").or_else(|| payload.get("rateLimit"));
        for (k, v) in limits.and_then(Value::as_object).into_iter().flatten() {
            let Some(used) = v.get("used_percent").and_then(Value::as_f64) else {
                continue;
            };
            let reset = v
                .get("reset_at")
                .and_then(Value::as_i64)
                .filter(|t| *t > 0)
                .map(|t| t * 1000)
                .or_else(|| {
                    v.get("reset_after_seconds")
                        .and_then(Value::as_i64)
                        .filter(|s| *s >= 0)
                        .map(|s| now + s * 1000)
                });
            out.push(Window {
                label: codex_window(
                    int(v.get("limit_window_seconds")),
                    if k == "primary_window" {
                        "Primary limit"
                    } else {
                        "Secondary limit"
                    },
                ),
                used: Some(clamp(used)),
                reset,
                detail: String::new(),
            });
        }
    }
    out
}

fn finite(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite()).map(clamp)
}

/// Anthropic's usage, as Claude Code's `/usage` renders it: the `limits` list when
/// present, else the legacy buckets; extra usage only when enabled.
pub(crate) fn claude_windows(payload: &Value) -> Vec<Window> {
    let mut out = Vec::new();
    let window = |label: String, used: Option<f64>, reset: &str| Window {
        label,
        used,
        reset: parse_time(reset),
        detail: String::new(),
    };
    let limits: Vec<&Value> = payload
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    if !limits.is_empty() {
        let mut groups: Vec<String> = Vec::new();
        for l in &limits {
            let g = l.get("group").map(Value::to_string).unwrap_or_default();
            if !groups.contains(&g) {
                groups.push(g);
            }
        }
        for g in &groups {
            for l in &limits {
                if &l.get("group").map(Value::to_string).unwrap_or_default() != g {
                    continue;
                }
                let Some(used) = finite(l.get("percent")) else {
                    continue;
                };
                let model = l.pointer("/scope/model/display_name").and_then(Value::as_str);
                let label = match (s(l, "kind"), model) {
                    ("session", _) => "Current session".to_owned(),
                    ("weekly_all", _) => "Current week (all models)".to_owned(),
                    ("weekly_scoped", Some(m)) => format!("Current week ({m} only)"),
                    _ => continue,
                };
                out.push(window(label, Some(used), s(l, "resets_at")));
            }
        }
    } else {
        for (k, label) in [
            ("five_hour", "Current session"),
            ("seven_day", "Current week (all models)"),
            ("seven_day_sonnet", "Current week (Sonnet only)"),
            ("seven_day_opus", "Current week (Opus only)"),
            ("cinder_cove", "Other limit"),
        ] {
            if let Some(used) = finite(payload.get(k).and_then(|b| b.get("utilization"))) {
                out.push(window(label.into(), Some(used), s(&payload[k], "resets_at")));
            }
        }
    }
    if let Some(extra) = payload.get("extra_usage")
        && extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
        && let Some(spent) = extra.get("used_credits").and_then(Value::as_f64)
    {
        let places = extra
            .get("decimal_places")
            .and_then(Value::as_i64)
            .unwrap_or(2)
            .clamp(0, 6) as i32;
        let currency = Some(s(extra, "currency")).filter(|c| !c.is_empty()).unwrap_or("USD");
        let money = |minor: f64| format!("{:.*} {currency}", places as usize, minor / 10f64.powi(places));
        let cap = extra.get("monthly_limit").and_then(Value::as_f64);
        let used = cap.map(|cap| {
            finite(extra.get("utilization")).unwrap_or(if cap > 0.0 { clamp(spent / cap * 100.0) } else { 0.0 })
        });
        let detail = match cap {
            None => format!("{} spent, no limit", money(spent)),
            Some(cap) => format!("{} of {}", money(spent), money(cap)),
        };
        out.push(Window {
            label: "Extra usage".into(),
            used,
            reset: None,
            detail,
        });
    }
    out
}

/// Limits the server observed passively in response headers.
pub(crate) fn signal_windows(p: &str, quota: Option<&Value>) -> Vec<Window> {
    let sig: BTreeMap<String, String> = quota
        .and_then(|q| q.get("signals"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap_or_default().to_owned()))
        .collect();
    let at = quota.and_then(|q| parse_time(s(q, "observed_at"))).unwrap_or(0);
    let number = |k: &str| {
        sig.get(k)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|f| f.is_finite())
    };
    let mut out = Vec::new();
    if p == "codex" {
        for w in ["primary", "secondary"] {
            let g = |k: &str| format!("x-codex-{w}-{k}");
            let Some(used) = sig.get(&g("used-percent")).and_then(|v| v.trim().parse::<f64>().ok()) else {
                continue;
            };
            let minutes = number(&g("window-minutes")).unwrap_or(0.0) as i64;
            let reset_at = number(&g("reset-at")).unwrap_or(0.0) as i64;
            let after = number(&g("reset-after-seconds"));
            let reset = if reset_at > 0 {
                Some(reset_at * 1000)
            } else {
                after.filter(|a| *a >= 0.0 && at > 0).map(|a| at + (a * 1000.0) as i64)
            };
            out.push(Window {
                label: codex_window(
                    minutes * 60,
                    if w == "primary" {
                        "Primary limit"
                    } else {
                        "Secondary limit"
                    },
                ),
                used: Some(clamp(used)),
                reset,
                detail: String::new(),
            });
        }
    } else if p == "claude" {
        for (w, label) in [
            ("5h", "Current session"),
            ("7d", "Current week (all models)"),
            ("overage", "Extra usage"),
        ] {
            let source = format!("anthropic-ratelimit-unified-{w}-");
            let Some(used) = number(&format!("{source}utilization")) else {
                continue;
            };
            if sig.contains_key(&format!("{source}disabled-reason")) {
                continue;
            }
            let reset = number(&format!("{source}reset"))
                .map(|r| (r * 1000.0) as i64)
                .filter(|r| *r > 0);
            out.push(Window {
                label: label.into(),
                used: Some(clamp(used * 100.0)),
                reset,
                detail: String::new(),
            });
        }
    }
    out
}

/// A limit reading this server made with an explicit check.
#[derive(Clone, Debug, Default)]
pub(crate) struct Reading {
    pub windows: Option<Vec<Window>>,
    pub at: i64,
    pub error: Option<String>,
    pub code: Option<i64>,
}

/// The limits to show: the last good check, else what the server saw, with any error.
pub(crate) struct Limits {
    pub windows: Option<Vec<Window>>,
    pub at: i64,
    pub checked: bool,
    pub error: Option<String>,
    pub code: Option<i64>,
}

pub(crate) fn limits(a: &Value, reading: Option<&Reading>) -> Limits {
    if let Some(r) = reading
        && let Some(w) = &r.windows
    {
        return Limits {
            windows: Some(w.clone()),
            at: r.at,
            checked: true,
            error: r.error.clone(),
            code: r.code,
        };
    }
    let windows = signal_windows(&provider(a), a.get("quota"));
    let error = reading.and_then(|r| r.error.clone());
    let code = reading.and_then(|r| r.code);
    if !windows.is_empty() {
        let at = a
            .get("quota")
            .and_then(|q| parse_time(s(q, "observed_at")))
            .unwrap_or(0);
        return Limits {
            windows: Some(windows),
            at,
            checked: false,
            error,
            code,
        };
    }
    Limits {
        windows: None,
        at: 0,
        checked: false,
        error,
        code,
    }
}

pub(crate) enum Bar {
    Used { used: f64, note: String },
    Unknown(String),
}

/// One Accounts row: from what the server reports and what this server read.
pub(crate) struct Row {
    pub lamp: Lamp,
    pub word: String,
    pub sub: String,
    pub session: Bar,
    pub weekly: Bar,
    pub stale: bool,
    pub age: String,
    pub last: String,
    /// Weekly reset, for sorting; `i64::MAX` when unknown.
    pub next: i64,
}

pub(crate) fn account_row(a: &Value, l: &Limits, now: i64) -> Row {
    let state = cred_state(a, now);
    let bk = buckets(a);
    let windows: Vec<&Window> = l.windows.iter().flatten().filter(|w| w.used.is_some()).collect();
    let find = |pat: &dyn Fn(&str) -> bool| windows.iter().copied().find(|w| pat(&w.label.to_lowercase()));
    let session = find(&|l| {
        l.contains("session")
            || l.contains("5-hour")
            || l.contains("5h")
            || l.contains("daily")
            || l.contains("primary")
    });
    let weekly = find(&|l| (l.contains("week") && l.contains("all")) || l.starts_with("weekly"))
        .or_else(|| find(&|l| l.contains("week") || l.contains("7d") || l.contains("secondary")));
    let sign_in = state.label == "Sign in again";
    let stale = sign_in && !windows.is_empty();
    let why = if b(a, "disabled") {
        "not checked"
    } else if !windows.is_empty() {
        "not reported"
    } else if l.error.is_some() {
        "usage read failed"
    } else if l.windows.is_some() {
        "no usage windows reported"
    } else if has_limit_source(a) {
        "not checked"
    } else {
        "no usage source"
    };
    let bar = |w: Option<&Window>| match w {
        Some(w) => Bar::Used {
            used: w.used.unwrap_or(0.0),
            note: if stale {
                format!("{} old", span(now - l.at))
            } else {
                match w.reset {
                    Some(r) if r > now => format!("resets in {}", span(r - now)),
                    _ => String::new(),
                }
            },
        },
        None => Bar::Unknown(why.into()),
    };
    let (hi, hi_name) = windows.iter().fold((-1.0f64, String::new()), |m, w| {
        let used = w.used.unwrap_or(0.0);
        if used > m.0 {
            let name = if session.is_some_and(|s| std::ptr::eq(s, *w)) {
                "Session".to_owned()
            } else if weekly.is_some_and(|s| std::ptr::eq(s, *w)) {
                "Weekly".to_owned()
            } else {
                w.label.clone()
            };
            (used, name)
        } else {
            m
        }
    });
    let ready = state.lamp == Lamp::Ok;
    let serving = ready && bk.as_ref().is_some_and(|b| b.total.last().copied().unwrap_or(0) > 0);
    let low = ready && hi >= 85.0;
    let last = match &bk {
        None => String::new(),
        Some(b) => match b.total.iter().rposition(|n| *n > 0) {
            None => format!("no requests in {} min", b.total.len() * 10),
            Some(i) if i + 1 == b.total.len() => "used now".into(),
            Some(i) => format!("used {}", fmt::elapsed((b.total.len() - 1 - i) as i64 * 600_000)),
        },
    };
    Row {
        lamp: state.lamp,
        word: if serving {
            "In use".into()
        } else if state.lamp == Lamp::Warn
            && let Some(u) = state.until
        {
            format!("Cooling until {}", fmt::when(u, now))
        } else {
            state.label.clone()
        },
        sub: if serving {
            "serving now".into()
        } else if low {
            format!("{hi_name} {hi}% used")
        } else if ready {
            "can serve now".into()
        } else if sign_in {
            "token refused".into()
        } else if b(a, "disabled") {
            "not in rotation".into()
        } else if !state.detail.is_empty() {
            state.detail.clone()
        } else if state.lamp == Lamp::Warn {
            "cooling down".into()
        } else {
            String::new()
        },
        session: bar(session),
        weekly: bar(weekly),
        stale,
        age: if b(a, "disabled") {
            "disabled".into()
        } else if l.at == 0 {
            "never checked".into()
        } else {
            format!("{} {}", if l.checked { "checked" } else { "seen" }, fmt::ago(l.at, now))
        },
        last,
        next: weekly.and_then(|w| w.reset).unwrap_or(i64::MAX),
    }
}

/// Where an account stands on Accounts: idle for config keys, else its lamp.
pub(crate) fn account_lamp(a: &Value, row: &Row) -> Lamp {
    if b(a, "configured_only") {
        Lamp::Idle
    } else if b(a, "disabled") {
        Lamp::Off
    } else {
        match row.lamp {
            Lamp::Bad => Lamp::Bad,
            Lamp::Ok => Lamp::Ok,
            _ => Lamp::Warn,
        }
    }
}

/// `routing.strategy` values, with a one-line explanation each.
pub(crate) const STRATEGIES: [(&str, &str, &str); 4] = [
    (
        "round-robin",
        "Round robin",
        "Takes the accounts in turn, one request each.",
    ),
    (
        "fill-first",
        "Fill first",
        "Uses one account until it cools down or reaches a limit, then moves to the next.",
    ),
    (
        "weighted-round-robin",
        "Weighted round robin",
        "Takes the accounts in turn in proportion to each account's weight, set on Accounts.",
    ),
    (
        "soonest-reset",
        "Soonest reset first",
        "Uses the account whose weekly limit resets soonest until it cools down or uses up a window, then moves to the next. Conversations bound to an account stay on it. This is the default.",
    ),
];

/// The strategy a configured value selects, aliases included: unset is soonest reset.
pub(crate) fn strategy(value: &str) -> (&'static str, &'static str, &'static str) {
    let v = value.trim().to_ascii_lowercase();
    let v = match v.as_str() {
        "" => "soonest-reset",
        "rr" | "roundrobin" => "round-robin",
        "ff" | "fillfirst" => "fill-first",
        "wrr" | "weightedroundrobin" => "weighted-round-robin",
        "reset-first" => "soonest-reset",
        other => other,
    };
    STRATEGIES.iter().copied().find(|s| s.0 == v).unwrap_or(STRATEGIES[0])
}

pub(crate) const TOOLS: [(&str, &str); 6] = [
    ("claude-code", "Claude Code"),
    ("codex", "Codex CLI"),
    ("cursor", "Cursor"),
    ("openai-sdk", "OpenAI SDK"),
    ("anthropic-sdk", "Anthropic SDK"),
    ("curl", "curl"),
];

/// A POSIX shell single-quoted literal.
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A shell word, quoted only when it holds characters the shell would interpret.
fn shw(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        s.to_owned()
    } else {
        shq(s)
    }
}

/// A double-quoted string that Python and TOML read back unchanged.
fn qs(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// How a snippet writes the proxy address: the browser may fill it in again (Tools,
/// behind a reverse-proxy path prefix), so it quotes the same way `dashboard.js` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Quote {
    /// A shell word, single-quoted when it holds characters the shell would interpret.
    Shell,
    /// A JSON string, which Python and TOML read back unchanged.
    Json,
    Plain,
}

impl Quote {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Quote::Shell => "shell",
            Quote::Json => "json",
            Quote::Plain => "plain",
        }
    }
    pub(crate) fn apply(self, s: &str) -> String {
        match self {
            Quote::Shell => shw(s),
            Quote::Json => qs(s),
            Quote::Plain => s.to_owned(),
        }
    }
}

/// A piece of a tool's setup text: literal text, or the proxy address and a path after it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Text(String),
    Base { suffix: &'static str, quote: Quote },
}

/// Setup text for one tool, with the proxy address left as `Part::Base`.
pub(crate) fn snippet(tool: &str, key: &str, model: &str) -> Vec<Part> {
    let t = |s: String| Part::Text(s);
    let base = |suffix, quote| Part::Base { suffix, quote };
    match tool {
        "claude-code" => vec![
            t("export ANTHROPIC_BASE_URL=".into()),
            base("", Quote::Shell),
            t(format!("\nexport ANTHROPIC_AUTH_TOKEN={}\nclaude", shq(key))),
        ],
        "codex" => vec![
            t("# ~/.codex/config.toml\nmodel_provider = \"cliproxy\"\n\n[model_providers.cliproxy]\nname = \"cliproxy\"\nbase_url = ".into()),
            base("/v1", Quote::Json),
            t(format!(
                "\nenv_key = \"CLIPROXY_API_KEY\"\nwire_api = \"responses\"\n\n# then, in your shell\nexport CLIPROXY_API_KEY={}",
                shq(key)
            )),
        ],
        "cursor" => vec![
            t(format!("OpenAI API key:            {key}\nOverride OpenAI Base URL:  ")),
            base("/v1", Quote::Plain),
        ],
        "openai-sdk" => vec![
            t("from openai import OpenAI\n\nclient = OpenAI(base_url=".into()),
            base("/v1", Quote::Json),
            t(format!(
                ", api_key={})\nr = client.chat.completions.create(\n    model={}, messages=[{{\"role\": \"user\", \"content\": \"Hello\"}}]\n)\nprint(r.choices[0].message.content)",
                qs(key),
                qs(model)
            )),
        ],
        "anthropic-sdk" => vec![
            t("import anthropic\n\nclient = anthropic.Anthropic(base_url=".into()),
            base("", Quote::Json),
            t(format!(
                ", api_key={})\nr = client.messages.create(\n    model={}, max_tokens=256, messages=[{{\"role\": \"user\", \"content\": \"Hello\"}}]\n)\nprint(r.content[0].text)",
                qs(key),
                qs(model)
            )),
        ],
        _ => vec![
            // --globoff: a prefix may hold [ ] or { }, which curl would expand.
            t("curl --globoff ".into()),
            base("/v1/models", Quote::Shell),
            t(format!(" -H {}", shq(&format!("Authorization: Bearer {key}")))),
        ],
    }
}

/// The setup text with the proxy address `base` (no trailing slash) filled in.
pub(crate) fn snippet_text(parts: &[Part], base: &str) -> String {
    parts
        .iter()
        .map(|p| match p {
            Part::Text(t) => t.clone(),
            Part::Base { suffix, quote } => quote.apply(&format!("{base}{suffix}")),
        })
        .collect()
}

// ---- requests and log lines ---------------------------------------------------------------

/// One request the proxy sent upstream, from a history row or a live usage record.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    /// This session's number for it, used in links.
    pub n: u64,
    /// The history row id; 0 for a live record.
    pub row: i64,
    /// When it started (ms).
    pub at: i64,
    pub id: String,
    pub failed: bool,
    pub status: i64,
    pub fail_body: String,
    pub fail_message: String,
    pub fail_code: String,
    pub model: String,
    pub provider: String,
    pub auth: String,
    pub endpoint: String,
    pub client: String,
    pub stream: bool,
    pub effort: String,
    pub latency: i64,
    pub ttft: i64,
    pub usage_reported: bool,
    pub input: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    pub reasoning: i64,
    pub stages: Vec<(String, i64)>,
    /// The record as the server stored it, without client keys or addresses.
    pub raw: Value,
}

impl Request {
    /// When it finished: its start plus [`Request::took`], wherever a finish is shown.
    pub(crate) fn ended(&self) -> i64 {
        self.at + self.took()
    }
    /// How long it took: the latency, or the last stage the server timed if that came
    /// later. One value for the list, the detail's header and its Timing.
    pub(crate) fn took(&self) -> i64 {
        self.stages.iter().map(|s| s.1).max().unwrap_or(0).max(self.latency)
    }
    pub(crate) fn uncached(&self) -> i64 {
        (self.input - self.cache_read - self.cache_write).max(0)
    }
}

const STAGES: [(&str, &str); 7] = [
    ("client_body_received_ms", "Request received"),
    ("upstream_started_ms", "Upstream request started"),
    ("upstream_connected_ms", "Connected to provider"),
    ("upstream_body_sent_ms", "Request sent"),
    ("upstream_headers_ms", "Provider answered"),
    ("upstream_first_byte_ms", "First byte from provider"),
    ("client_first_byte_ms", "First byte to client"),
];

fn failure_message(body: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        return String::new();
    };
    json.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| json.get("message").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn stages(timings: Option<&Value>) -> Vec<(String, i64)> {
    STAGES
        .iter()
        .filter_map(|(k, label)| timings?.get(*k)?.as_i64().map(|ms| ((*label).to_owned(), ms)))
        .collect()
}

/// One history row (`persistence::history::RequestEntry`); its `at` is when the attempt
/// finished.
pub(crate) fn parse_history_row(row: &Value) -> Option<Request> {
    let id = row.get("id")?.as_i64()?;
    let at = row.get("at")?.as_i64()?;
    let failed = b(row, "failed");
    let latency = int(row.get("latency_ms"));
    let body = s(row, "fail_body").to_owned();
    Some(Request {
        n: 0,
        row: id,
        at: at - latency,
        id: s(row, "request_id").into(),
        failed,
        status: Some(int(row.get("status")))
            .filter(|s| *s != 0)
            .unwrap_or(if failed { 0 } else { 200 }),
        fail_message: if failed { failure_message(&body) } else { String::new() },
        fail_body: if failed { body } else { String::new() },
        fail_code: String::new(),
        model: Some(s(row, "model"))
            .filter(|m| !m.is_empty())
            .unwrap_or("unknown")
            .into(),
        provider: Some(s(row, "provider"))
            .filter(|m| !m.is_empty())
            .unwrap_or("unknown")
            .into(),
        auth: s(row, "auth_index").into(),
        endpoint: s(row, "endpoint").into(),
        client: s(row, "user_agent").into(),
        stream: b(row, "stream"),
        effort: s(row, "reasoning_effort").into(),
        latency,
        ttft: int(row.get("ttft_ms")),
        usage_reported: row.get("usage_reported").and_then(Value::as_bool) != Some(false),
        input: int(row.get("input_tokens")),
        cache_read: int(row.get("cache_read_tokens")),
        cache_write: int(row.get("cache_creation_tokens")),
        output: int(row.get("output_tokens")),
        reasoning: int(row.get("reasoning_tokens")),
        stages: stages(row.get("timings")),
        raw: row.clone(),
    })
}

/// Fields of a usage record that hold a client key, a token digest or a client address.
const PRIVATE_RECORD_FIELDS: [&str; 6] = [
    "api_key",
    "access_token_sha256",
    "client_ip",
    "resolved_client_ip",
    "x_forwarded_for",
    "response_headers",
];

/// One live usage record (`gateway::usage_record`): `timestamp` is when it started.
pub(crate) fn parse_usage_record(record: &Value) -> Option<Request> {
    let at = parse_time(s(record, "timestamp"))?;
    let failed = b(record, "failed");
    let tokens = record.get("tokens");
    let t = |k: &str| int(tokens.and_then(|t| t.get(k)));
    let body = record
        .pointer("/fail/body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut raw = record.clone();
    if let Some(map) = raw.as_object_mut() {
        for k in PRIVATE_RECORD_FIELDS {
            map.remove(k);
        }
    }
    Some(Request {
        n: 0,
        row: 0,
        at,
        id: s(record, "request_id").into(),
        failed,
        status: if failed {
            int(record.pointer("/fail/status_code"))
        } else {
            200
        },
        fail_message: if failed { failure_message(&body) } else { String::new() },
        fail_body: if failed { body } else { String::new() },
        fail_code: record
            .pointer("/fail/code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        model: Some(s(record, "model"))
            .filter(|m| !m.is_empty())
            .unwrap_or("unknown")
            .into(),
        provider: Some(s(record, "provider"))
            .filter(|m| !m.is_empty())
            .unwrap_or("unknown")
            .into(),
        auth: s(record, "auth_index").into(),
        endpoint: s(record, "endpoint").into(),
        client: s(record, "user_agent").into(),
        stream: b(record, "stream"),
        effort: s(record, "reasoning_effort").into(),
        latency: int(record.get("latency_ms")),
        ttft: int(record.get("ttft_ms")),
        usage_reported: record.get("usage_observed").and_then(Value::as_bool) != Some(false),
        input: t("input_tokens"),
        cache_read: t("cache_read_tokens"),
        cache_write: t("cache_creation_tokens"),
        output: t("output_tokens"),
        reasoning: t("reasoning_tokens"),
        stages: stages(record.get("timings")),
        raw,
    })
}

/// Counters include reported usage from failed streams; timing describes successful ones.
pub(crate) struct Totals {
    pub requests: i64,
    pub failed: i64,
    pub reported: i64,
    pub input: i64,
    pub cached: i64,
    pub output: i64,
    pub reasoning: i64,
    pub ttft: Option<i64>,
    pub slowest: i64,
}

pub(crate) fn request_totals<'a>(requests: impl IntoIterator<Item = &'a Request>) -> Totals {
    let mut t = Totals {
        requests: 0,
        failed: 0,
        reported: 0,
        input: 0,
        cached: 0,
        output: 0,
        reasoning: 0,
        ttft: None,
        slowest: 0,
    };
    let mut ttfts = Vec::new();
    for r in requests {
        t.requests += 1;
        if r.failed {
            t.failed += 1;
        } else if r.ttft > 0 {
            ttfts.push(r.ttft);
            t.slowest = t.slowest.max(r.ttft);
        }
        if r.usage_reported {
            t.reported += 1;
            t.input += r.input;
            t.cached += r.cache_read;
            t.output += r.output;
            t.reasoning += r.reasoning;
        }
    }
    ttfts.sort_unstable();
    t.ttft = (!ttfts.is_empty()).then(|| ttfts[(ttfts.len() - 1) / 2]);
    t
}

/// One server log line: `[2026-11-15 14:02:11] [a1b2c3d4] [info ] message`.
#[derive(Clone, Debug)]
pub(crate) struct LogLine {
    pub n: u64,
    /// The history event id.
    pub row: i64,
    pub raw: String,
    /// Server-local wall clock without a timezone.
    pub timestamp: String,
    pub id: String,
    pub level: String,
    pub message: String,
    pub access: Option<Access>,
    /// The dashboard's or the Management API's own call.
    pub own: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Access {
    pub status: i64,
    pub duration: String,
    pub client: String,
    pub method: String,
    pub path: String,
}

fn line_pattern() -> &'static regex::Regex {
    static P: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        regex::Regex::new(
            r"(?s)^\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)\] \[([^\]]*)\] \[(\w+)\s*\] (?:\[[^\]]*:\d+\] )?(.*)$",
        )
        .expect("valid pattern")
    })
}

fn access_pattern() -> &'static regex::Regex {
    static P: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        regex::Regex::new(r#"^\s*(\d{3}) \|\s*(\S+) \|\s*(\S+) \| (\w+)\s+"?(.*?)"?$"#).expect("valid pattern")
    })
}

pub(crate) fn parse_line(raw: &str, row: i64) -> LogLine {
    let Some(m) = line_pattern().captures(raw) else {
        return LogLine {
            n: 0,
            row,
            raw: raw.into(),
            timestamp: String::new(),
            id: String::new(),
            level: String::new(),
            message: raw.into(),
            access: None,
            own: false,
        };
    };
    let message = m[4].to_owned();
    let level = match &m[3] {
        l @ ("error" | "warn" | "info" | "debug" | "trace") => l.to_owned(),
        _ => String::new(),
    };
    let access = access_pattern().captures(&message).map(|a| Access {
        status: a[1].parse().unwrap_or(0),
        duration: a[2].into(),
        client: a[3].into(),
        method: a[4].into(),
        path: a[5].into(),
    });
    LogLine {
        n: 0,
        row,
        raw: raw.into(),
        timestamp: m[1].into(),
        id: if m[2].chars().any(|c| c != '-') {
            m[2].into()
        } else {
            String::new()
        },
        level,
        own: message.contains("/management/") || message.contains("/dashboard/"),
        message,
        access,
    }
}

// ---- issues ------------------------------------------------------------------------------

pub(crate) const ISSUE_WINDOW: i64 = 15 * 60_000;

pub(crate) struct Issue {
    pub bad: bool,
    pub kind: &'static str,
    pub title: String,
    pub detail: String,
    pub last: i64,
    /// A dashboard-relative link.
    pub action: Option<(&'static str, String)>,
}

fn who(a: &Value) -> String {
    format!("{} ({})", account_name(a), label(&provider(a)))
}

fn account_href(a: &Value) -> String {
    format!("accounts/{}", url_component(&key(a)))
}

/// `s` percent-encoded for a URL path segment or query value: every byte but the RFC
/// 3986 unreserved ones (`A-Z a-z 0-9 - . _ ~`) becomes `%XX`, so a space is `%20`, never
/// the form encoding's `+`, which a path does not decode.
pub(crate) fn url_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What is wrong now that stops, or will soon stop, requests from being served.
pub(crate) fn issues(
    accounts: &[Value],
    readings: &BTreeMap<String, Reading>,
    requests: &[Request],
    recording: Option<bool>,
    watch_problem: &str,
    now: i64,
) -> Vec<Issue> {
    let mut out = Vec::new();
    for a in accounts {
        if b(a, "disabled") {
            continue;
        }
        let st = cred_state(a, now);
        let href = account_href(a);
        match st.lamp {
            Lamp::Bad => out.push(Issue {
                bad: true,
                kind: "Account",
                title: if st.label == "Sign in again" {
                    format!("{} needs you to sign in again", who(a))
                } else {
                    format!("{} cannot serve requests", who(a))
                },
                detail: Some(st.detail.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "The server marks this account as failing.".into()),
                last: 0,
                action: Some(("Open account", href)),
            }),
            Lamp::Warn => out.push(Issue {
                bad: false,
                kind: "Account",
                title: format!(
                    "{} is out of rotation until {}",
                    who(a),
                    st.until.map_or_else(|| "it recovers".to_owned(), |u| fmt::when(u, now))
                ),
                detail: Some(st.detail.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "The provider limited it; the proxy is waiting before it tries again.".into()),
                last: 0,
                action: Some(("Open account", href)),
            }),
            _ => {
                let l = limits(a, readings.get(&key(a)));
                let tight = l
                    .windows
                    .iter()
                    .flatten()
                    .filter(|w| w.used.is_some_and(|u| u >= 90.0))
                    .max_by(|x, y| x.used.partial_cmp(&y.used).unwrap_or(std::cmp::Ordering::Equal));
                if let Some(w) = tight {
                    out.push(Issue {
                        bad: false,
                        kind: "Account",
                        title: format!("{} has used {}% of its limit", who(a), w.used.unwrap_or(0.0).round()),
                        detail: format!(
                            "{}{}.",
                            w.label,
                            w.reset
                                .filter(|r| *r > now)
                                .map(|r| format!(", resets in {}", span(r - now)))
                                .unwrap_or_default()
                        ),
                        last: 0,
                        action: Some(("Open account", href)),
                    });
                }
            }
        }
    }
    if !accounts.is_empty() && accounts.iter().all(|a| b(a, "disabled")) {
        out.push(Issue {
            bad: true,
            kind: "Proxy",
            title: "Every account is switched off".into(),
            detail: "The proxy has no account to send requests to, so every request fails.".into(),
            last: 0,
            action: Some(("Open Accounts", "accounts".into())),
        });
    }
    let mut providers: Vec<String> = accounts.iter().filter(|a| !b(a, "disabled")).map(provider).collect();
    providers.sort();
    providers.dedup();
    for p in providers {
        let all_down = accounts.iter().filter(|a| provider(a) == p).all(|a| {
            let st = cred_state(a, now);
            b(a, "disabled") || matches!(st.lamp, Lamp::Bad | Lamp::Warn)
        });
        if all_down {
            out.push(Issue {
                bad: true,
                kind: "Proxy",
                title: format!("No {} account can serve right now", label(&p)),
                detail: format!(
                    "Requests for {} models fail until one of its accounts recovers.",
                    label(&p)
                ),
                last: 0,
                action: Some(("Open Accounts", "accounts".into())),
            });
        }
    }
    let mut groups: BTreeMap<(String, i64), Vec<&Request>> = BTreeMap::new();
    for r in requests {
        if r.failed && r.ended() >= now - ISSUE_WINDOW {
            groups.entry((r.auth.clone(), r.status)).or_default().push(r);
        }
    }
    for ((auth, status), list) in groups {
        let r = list[list.len() - 1];
        let a = accounts.iter().find(|a| s(a, "auth_index") == auth);
        let on = a.map(who).unwrap_or_else(|| label(&r.provider));
        let n = fmt::plural_s(list.len() as i64, "request");
        let name = a.map(account_name).unwrap_or_else(|| "an account".into());
        let (kind, bad, title) = match status {
            401 | 403 => (
                "Account",
                true,
                format!("{on} had its token rejected on {n} ({status})"),
            ),
            429 => ("Account", false, format!("{on} was rate limited on {n} (429)")),
            s if s >= 500 => (
                "Provider",
                list.len() >= 3,
                format!("{} failed {n} on {name} ({s})", label(&r.provider)),
            ),
            0 => ("Proxy", true, format!("{n} on {on} ended without an answer")),
            s => (
                "Request",
                false,
                format!("{} refused {n} on {name} ({s})", label(&r.provider)),
            ),
        };
        out.push(Issue {
            bad,
            kind,
            title,
            detail: [&r.fail_message, &r.fail_code]
                .into_iter()
                .find(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| "The server recorded no reason.".into()),
            last: r.ended(),
            action: Some((
                "Show requests",
                format!(
                    "activity?failed=1&account={}&q={}",
                    url_component(&auth),
                    if status == 0 {
                        "failed".to_owned()
                    } else {
                        status.to_string()
                    }
                ),
            )),
        });
    }
    match recording {
        Some(false) => out.push(Issue {
            bad: false,
            kind: "Proxy",
            title: "The server is not recording requests".into(),
            detail: "The history store is off (storage.backend: none) or failed to open, so failed requests cannot be seen here. The server log says which.".into(),
            last: 0,
            action: Some(("Open Settings", "settings".into())),
        }),
        _ if !watch_problem.is_empty() => out.push(Issue {
            bad: false,
            kind: "Proxy",
            title: "Live requests cannot be read".into(),
            detail: watch_problem.into(),
            last: 0,
            action: None,
        }),
        _ => {}
    }
    out.sort_by(|x, y| y.bad.cmp(&x.bad).then(y.last.cmp(&x.last)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_states_follow_the_reported_fields() {
        let now = 1_800_000_000_000;
        assert_eq!(cred_state(&json!({"disabled": true}), now).lamp, Lamp::Off);
        assert_eq!(cred_state(&json!({"status": "active"}), now).label, "Ready");
        let refused =
            json!({"status": "error", "unavailable": true, "status_message": "unauthorized (refresh token invalid)"});
        assert_eq!(cred_state(&refused, now).label, "Sign in again");
        let cooling = json!({"status": "error", "unavailable": true,
            "cooldowns": [{"scope": "credential", "retry_at": "2027-01-15T09:00:00Z"}]});
        let st = cred_state(&cooling, 1_800_000_000_000);
        assert_eq!(st.lamp, Lamp::Warn, "{}", st.label);
    }

    #[test]
    fn unknown_buckets_are_not_zero() {
        assert!(buckets(&json!({})).is_none());
        let b =
            buckets(&json!({"recent_requests": [{"success": 2, "failed": 1}, {"success": 0, "failed": 0}]})).unwrap();
        assert_eq!(b.total, [3, 0]);
        assert_eq!(b.failed, [1, 0]);
    }

    #[test]
    fn usage_windows_read_both_providers() {
        let claude = claude_windows(&json!({
            "five_hour": {"utilization": 37, "resets_at": "2027-01-15T08:00:00Z"},
            "seven_day": {"utilization": 12.5},
            "seven_day_opus": {"utilization": null},
        }));
        assert_eq!(claude.len(), 2);
        assert_eq!(claude[0].label, "Current session");
        assert_eq!(claude[1].used, Some(12.5));
        let codex = quota_windows(
            "codex",
            &json!({"rate_limit": {"primary_window": {"used_percent": 40, "limit_window_seconds": 18000, "reset_after_seconds": 60}}}),
            1000,
        );
        assert_eq!(codex[0].label, "5-hour limit");
        assert_eq!(codex[0].reset, Some(61_000));
        let seen = signal_windows(
            "claude",
            Some(&json!({"signals": {"Anthropic-Ratelimit-Unified-5h-Utilization": "0.5"}})),
        );
        assert_eq!(seen[0].used, Some(50.0));
    }

    #[test]
    fn log_lines_and_records_parse() {
        let l = parse_line(
            "[2026-11-15 14:02:11] [a1b2c3d4] [info ] 200 |  1.2ms |  127.0.0.1 | GET \"/v1/models\"",
            7,
        );
        assert_eq!(l.level, "info");
        assert_eq!(l.id, "a1b2c3d4");
        let a = l.access.unwrap();
        assert_eq!(
            (a.status, a.method.as_str(), a.path.as_str()),
            (200, "GET", "/v1/models")
        );
        let r = parse_usage_record(&json!({
            "timestamp": "2026-11-15T14:02:11Z", "latency_ms": 1200, "api_key": "sk-client-secret",
            "client_ip": "203.0.113.9", "failed": false, "tokens": {"input_tokens": 8, "output_tokens": 3}
        }))
        .unwrap();
        assert_eq!(r.input, 8);
        assert!(r.raw.get("api_key").is_none() && r.raw.get("client_ip").is_none());
    }

    #[test]
    fn components_encode_for_paths_not_forms() {
        assert_eq!(url_component("team a+b/c.json"), "team%20a%2Bb%2Fc.json");
        assert_eq!(url_component("é~_-."), "%C3%A9~_-.");
    }

    /// V5: one duration everywhere; a request never finishes before its last stage.
    #[test]
    fn a_request_takes_at_least_its_last_stage() {
        let row = |timings: serde_json::Value| {
            parse_history_row(&json!({"id": 1, "at": 10_000, "latency_ms": 2, "timings": timings})).unwrap()
        };
        assert_eq!(row(json!({"upstream_first_byte_ms": 7})).took(), 7);
        assert_eq!(row(json!({"upstream_started_ms": 1})).took(), 2);
        assert_eq!(row(json!({})).took(), 2);
    }

    /// Q2: a reverse-proxy prefix may hold any character a path allows; each snippet
    /// quotes the address for its own language.
    #[test]
    fn snippets_quote_hostile_prefixes() {
        let cases = [
            ("http://h:1/a'b(c)/dashboard/x", "'http://h:1/a'\\''b(c)/dashboard/x'"),
            ("http://h:1/$HOME/p", "'http://h:1/$HOME/p'"),
            ("http://h:1/a b", "'http://h:1/a b'"),
            ("http://h:1/dashboard/dashboard", "http://h:1/dashboard/dashboard"),
            ("http://h:1/team[1-2]", "'http://h:1/team[1-2]'"),
        ];
        for (base, shell) in cases {
            let claude = snippet_text(&snippet("claude-code", "k", "m"), base);
            assert!(
                claude.starts_with(&format!("export ANTHROPIC_BASE_URL={shell}\n")),
                "{claude}"
            );
            let curl = snippet_text(&snippet("curl", "k", "m"), base);
            assert!(
                curl.starts_with(&format!(
                    "curl --globoff {} -H",
                    Quote::Shell.apply(&format!("{base}/v1/models"))
                )),
                "{curl}"
            );
            for tool in ["codex", "openai-sdk"] {
                let text = snippet_text(&snippet(tool, "k", "m"), base);
                assert!(
                    text.contains(&serde_json::to_string(&format!("{base}/v1")).unwrap()),
                    "{text}"
                );
            }
            let sdk = snippet_text(&snippet("anthropic-sdk", "k", "m"), base);
            assert!(
                sdk.contains(&format!("base_url={}", serde_json::to_string(base).unwrap())),
                "{sdk}"
            );
            let cursor = snippet_text(&snippet("cursor", "k", "m"), base);
            assert!(cursor.ends_with(&format!("  {base}/v1")), "{cursor}");
        }
        // W7: curl takes a bracketed prefix literally.
        let curl = snippet_text(&snippet("curl", "k", "m"), "http://h:1/team[1-2]");
        assert!(
            curl.starts_with("curl --globoff 'http://h:1/team[1-2]/v1/models' -H"),
            "{curl}"
        );
        // Every tool has exactly one address, so the browser fills in one place.
        for (tool, _) in TOOLS {
            let parts = snippet(tool, "k", "m");
            assert_eq!(
                parts.iter().filter(|p| matches!(p, Part::Base { .. })).count(),
                1,
                "{tool}"
            );
        }
        assert_eq!(Quote::Json.apply("http://h/a\"b"), "\"http://h/a\\\"b\"");
    }

    #[test]
    fn snippets_quote_keys_for_their_language() {
        let text = snippet_text(&snippet("claude-code", "k'ey", "m"), "http://127.0.0.1:8317");
        assert!(text.contains("ANTHROPIC_AUTH_TOKEN='k'\\''ey'"));
        assert_eq!(strategy("").0, "soonest-reset");
        assert_eq!(strategy("RR").0, "round-robin");
        assert_eq!(
            plan_name(
                &json!({"provider": "claude", "organization_type": "claude_max", "rate_limit_tier": "default_claude_max_20x"})
            ),
            "Max 20x"
        );
    }
}
