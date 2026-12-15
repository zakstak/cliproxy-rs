//! Limit checks: a check asks the provider through `requests/api-call` with the
//! account's own token, so it runs only after an explicit action, one account at a time
//! for the whole server, and at most once per account every two minutes. A failed check
//! keeps the last good windows and adds why it failed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::Method;
use serde_json::{Value, json};

use super::model::{self, Reading};
use crate::gateway::management::{self, Management};

pub(crate) const WAIT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(crate) struct Checks {
    readings: Mutex<BTreeMap<String, Reading>>,
    tried: Mutex<HashMap<String, Instant>>,
    /// Checks waiting for their turn or running, by account key.
    pending: Mutex<HashMap<String, &'static str>>,
    /// One check at a time.
    queue: tokio::sync::Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Checks {
    pub(crate) fn readings(&self) -> BTreeMap<String, Reading> {
        lock(&self.readings).clone()
    }
    pub(crate) fn reading(&self, key: &str) -> Option<Reading> {
        lock(&self.readings).get(key).cloned()
    }
    /// "Queued" or "Checking…" while a check for `key` waits or runs.
    pub(crate) fn pending(&self, key: &str) -> Option<&'static str> {
        lock(&self.pending).get(key).copied()
    }
    /// How long until `key` may be checked again; a pending check counts as a full wait.
    pub(crate) fn wait(&self, key: &str) -> Duration {
        if self.pending(key).is_some() {
            return WAIT;
        }
        lock(&self.tried)
            .get(key)
            .map_or(Duration::ZERO, |t| WAIT.saturating_sub(t.elapsed()))
    }
}

/// A check waiting for its turn or running. Dropping it, also when the request that
/// started the check goes away mid-way, clears the account's pending state, so an
/// abandoned check never leaves it stuck at "Checking…".
pub(crate) struct Pending<'a> {
    checks: &'a Checks,
    key: String,
}

impl Pending<'_> {
    fn running(&self) {
        lock(&self.checks.pending).insert(self.key.clone(), "Checking…");
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        lock(&self.checks.pending).remove(&self.key);
    }
}

impl Checks {
    /// Queues a check of `key`, or says why it is not due. Deciding and queueing hold one
    /// lock, so two requests cannot both pass.
    pub(crate) fn queue_check(&self, key: &str) -> Result<Pending<'_>, String> {
        let mut pending = lock(&self.pending);
        let wait = if pending.contains_key(key) {
            WAIT
        } else {
            lock(&self.tried)
                .get(key)
                .map_or(Duration::ZERO, |t| WAIT.saturating_sub(t.elapsed()))
        };
        if !wait.is_zero() {
            return Err(format!(
                "One check per account every 2 minutes; check again in {}.",
                super::fmt::span(wait.as_millis() as i64)
            ));
        }
        pending.insert(key.to_owned(), "Queued");
        Ok(Pending {
            checks: self,
            key: key.to_owned(),
        })
    }
}

fn usage_url(state: &Management, provider: &str) -> Option<String> {
    // Tests point every provider endpoint at one local fake (`Options::login_base`).
    let (base, path) = match provider {
        "claude" => ("https://api.anthropic.com", "/api/oauth/usage"),
        "codex" => ("https://chatgpt.com", "/backend-api/wham/usage"),
        _ => return None,
    };
    Some(format!("{}{path}", state.login_base.as_deref().unwrap_or(base)))
}

/// Checks one account now, unless it is not due, cannot be checked or another check
/// holds the queue (then it waits its turn). `Err` says why nothing was asked.
pub(crate) async fn check(state: &Arc<Management>, account: &Value) -> Result<(), String> {
    let checks = &state.dashboard.limits;
    let key = model::key(account);
    if !model::can_check(account) {
        return Err("This account has no usage the proxy can read.".into());
    }
    let pending = checks.queue_check(&key)?;
    let _turn = checks.queue.lock().await;
    lock(&checks.tried).insert(key.clone(), Instant::now());
    pending.running();
    let reading = read(state, account).await;
    drop(pending);
    let mut readings = lock(&checks.readings);
    let entry = readings.entry(key).or_default();
    match reading {
        Ok(windows) => {
            *entry = Reading {
                windows: Some(windows),
                at: super::fmt::now_ms(),
                error: None,
                code: None,
            }
        }
        // The last good windows stay, with why this check failed.
        Err((error, code)) => {
            entry.error = Some(error);
            entry.code = code;
        }
    }
    Ok(())
}

async fn read(state: &Arc<Management>, a: &Value) -> Result<Vec<model::Window>, (String, Option<i64>)> {
    let p = model::provider(a);
    let url = usage_url(state, &p).ok_or_else(|| ("This provider has no usage endpoint.".to_owned(), None))?;
    let mut header = json!({"Authorization": "Bearer $TOKEN$", "Content-Type": "application/json"});
    if p == "claude" {
        header["anthropic-beta"] = "oauth-2025-04-20".into();
        header["User-Agent"] = "claude-cli/2.1.280 (external, cli)".into();
    }
    if p == "codex" {
        header["User-Agent"] = "codex-tui/0.149.1".into();
        let account = [
            model::s(a, "account_id"),
            a.pointer("/id_token/chatgpt_account_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ]
        .into_iter()
        .find(|v| !v.is_empty());
        if let Some(account) = account {
            header["Chatgpt-Account-Id"] = account.into();
        }
    }
    let body = json!({"authIndex": model::s(a, "auth_index"), "method": "GET", "url": url, "header": header});
    let answer = super::data::call_json(
        state,
        management::api_call::api_call,
        Method::POST,
        "/v8/management/requests/api-call",
        &body,
    )
    .await;
    if !answer.ok() {
        return Err((
            format!("The server could not ask the provider: {}.", answer.message()),
            None,
        ));
    }
    let r = answer.json();
    let status = r.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if !(200..300).contains(&status) {
        let text = if p == "claude" && status == 403 {
            "Claude denied access to usage (HTTP 403). Setup tokens cannot read usage; sign in to this account from Accounts to check its limits.".to_owned()
        } else if status == 401 || status == 403 {
            format!("The provider rejected this account's token (HTTP {status}). Sign in to the account again.")
        } else {
            format!("The provider answered HTTP {status}. Try again later.")
        };
        return Err((text, Some(status)));
    }
    let payload = match r.get("body") {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    Ok(model::quota_windows(&p, &payload, super::fmt::now_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A check abandoned while queued or running (the browser left, the request was
    /// dropped) clears its pending state; one that ran still counts towards the wait.
    #[tokio::test]
    async fn an_abandoned_check_does_not_stay_pending() {
        let checks = Checks::default();
        let held = checks.queue.lock().await;
        let queued = async {
            let pending = checks.queue_check("a").unwrap();
            let _turn = checks.queue.lock().await;
            pending.running();
        };
        tokio::select! {
            () = queued => unreachable!("the queue is held"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(checks.pending("a"), None, "the dropped future cleared it");
        assert!(checks.wait("a").is_zero(), "nothing ran, so nothing to wait for");
        drop(held);
        let pending = checks.queue_check("a").unwrap();
        lock(&checks.tried).insert("a".into(), Instant::now());
        pending.running();
        assert_eq!(checks.pending("a"), Some("Checking…"));
        assert!(checks.queue_check("a").is_err(), "one at a time");
        drop(pending);
        assert_eq!(checks.pending("a"), None);
        assert!(
            !checks.wait("a").is_zero(),
            "the check ran: two minutes before the next"
        );
    }
}
