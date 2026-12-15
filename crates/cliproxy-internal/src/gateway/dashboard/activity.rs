//! Activity: what the proxy is doing now and what happened to a request.
//!
//! Requests come from the history store by row cursor (`/history/requests?after=`), so a
//! new session reads the last hour back; with the store off they come from the live
//! usage feed by its cursor (`/observability/usage/live?after=`). The session keeps the
//! last hour, at most 2,000 requests, and labels the time it did not see. The server log
//! comes from the history store's events. Both refresh every 3 seconds while the page is
//! open; one session's reads never overlap.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::{Html, html};
use serde_json::Value;

use super::auth::{Ctx, begin};
use super::charts;
use super::data;
use super::fmt::{self, compact, duration, num, percent, plural_s, time};
use super::model::{self, LogLine, Request as Req, b, s, url_component};
use super::{Nav, csrf, dot, notice, respond};
use crate::gateway::management::{self, Management};

const HOUR: i64 = 3_600_000;
/// Rows one history read returns at most (the store's page limit).
const PAGE: usize = 1000;
/// Requests and log lines a session keeps.
const KEEP: usize = 2000;

#[derive(Default)]
enum Source {
    #[default]
    None,
    History {
        cursor: i64,
    },
    Live {
        cursor: String,
        at: i64,
    },
}

/// One session's watch of finished requests.
#[derive(Default)]
pub(crate) struct Watch {
    pub on: bool,
    /// The start of what this session holds: an hour before it first started; 0 before.
    pub since: i64,
    pub resumed_at: i64,
    pub stopped_at: i64,
    /// Oldest first.
    pub requests: Vec<Req>,
    /// Requests through this completion time are not held and are unknown.
    pub retained_after: i64,
    /// Spans the live feed reported it could not deliver.
    pub gaps: Vec<(i64, i64)>,
    /// Whether the history store records: `None` before the first read.
    pub recording: Option<bool>,
    /// Whether the live feed delivers (usage statistics on), when the store is off.
    pub live: bool,
    pub problem: String,
    source: Source,
    next: u64,
    /// When this session last read requests; other pages reuse a read this recent.
    last_read: Option<std::time::Instant>,
}

fn history_uri(query: &str) -> String {
    format!("/v8/management/history/requests?{query}")
}

async fn history_page(state: &Arc<Management>, query: &str) -> Result<(Vec<Value>, bool), Box<data::Answer>> {
    let a = data::get(state, management::history::requests, &history_uri(query)).await;
    if !a.ok() {
        return Err(Box::new(a));
    }
    let v = a.json();
    Ok((
        v.get("requests").and_then(Value::as_array).cloned().unwrap_or_default(),
        b(&v, "more"),
    ))
}

async fn live_page(state: &Arc<Management>, after: &str) -> Result<Value, String> {
    let uri = if after.is_empty() {
        "/v8/management/observability/usage/live?count=500".to_owned()
    } else {
        format!(
            "/v8/management/observability/usage/live?count=500&after={}",
            url_component(after)
        )
    };
    let a = data::get(state, management::observability::usage_live, &uri).await;
    if a.ok() { Ok(a.json()) } else { Err(a.message()) }
}

impl Watch {
    fn number(&mut self, mut list: Vec<Req>) -> Vec<Req> {
        for r in &mut list {
            self.next += 1;
            r.n = self.next;
        }
        list
    }

    /// Keeps a complete suffix of completion times within the hour and the cap.
    fn retain(&mut self, now: i64) {
        let after = (now - HOUR).max(self.retained_after);
        self.requests.retain(|r| r.ended() > after);
        self.requests.sort_by_key(|r| (r.ended(), r.n));
        if self.requests.len() > KEEP {
            let cut = self.requests.len() - KEEP;
            let boundary = self.requests[..cut].iter().map(Req::ended).max().unwrap_or(after);
            self.retained_after = self.retained_after.max(boundary);
            self.requests.retain(|r| r.ended() > boundary);
        }
        self.gaps.retain(|(_, to)| *to > now - HOUR);
    }

    /// Starts (or restarts) watching: reads the last hour back from the store, or opens
    /// the live feed at its newest record.
    pub(crate) async fn start(&mut self, state: &Arc<Management>) {
        let now = fmt::now_ms();
        self.problem.clear();
        match history_page(state, &format!("since={}&limit={PAGE}", now - HOUR)).await {
            Ok((rows, more)) => {
                let mut list: Vec<Req> = rows.iter().filter_map(model::parse_history_row).collect();
                list.sort_by_key(|r| r.row);
                let mut cursor = list.last().map_or(0, |r| r.row);
                if list.is_empty() {
                    match history_page(state, "limit=1").await {
                        Ok((newest, _)) => {
                            let newest: Vec<Req> = newest.iter().filter_map(model::parse_history_row).collect();
                            cursor = newest.last().map_or(0, |r| r.row);
                            list = newest.into_iter().filter(|r| r.ended() > now - HOUR).collect();
                        }
                        Err(a) => {
                            self.problem = a.message();
                            return;
                        }
                    }
                }
                self.retained_after = match (more, list.first()) {
                    (true, Some(oldest)) => oldest.ended() - 1,
                    _ => 0,
                };
                self.recording = Some(true);
                self.source = Source::History { cursor };
                self.requests = self.number(list);
            }
            Err(a) if a.status == StatusCode::SERVICE_UNAVAILABLE => {
                self.recording = Some(false);
                match live_page(state, "").await {
                    Ok(v) => {
                        self.live = b(&v, "usage_statistics_enabled");
                        self.source = Source::Live {
                            cursor: s(&v, "cursor").to_owned(),
                            at: now,
                        };
                        self.requests.clear();
                        self.retained_after = 0;
                    }
                    Err(e) => {
                        self.problem = e;
                        return;
                    }
                }
            }
            Err(a) => {
                self.problem = a.message();
                return;
            }
        }
        if self.since > 0 {
            self.resumed_at = now;
        }
        self.since = now - HOUR;
        self.stopped_at = 0;
        self.on = true;
        self.retain(now);
    }

    pub(crate) fn stop(&mut self) {
        if self.on {
            self.stopped_at = fmt::now_ms();
        }
        self.on = false;
    }

    /// Reads what finished since the last read, at most five pages.
    pub(crate) async fn poll(&mut self, state: &Arc<Management>) {
        if !self.on {
            return;
        }
        let now = fmt::now_ms();
        match &mut self.source {
            Source::None => {}
            Source::History { cursor } => {
                let mut fresh = Vec::new();
                let mut at = *cursor;
                for _ in 0..5 {
                    match history_page(state, &format!("after={at}&limit={PAGE}")).await {
                        Ok((rows, more)) => {
                            let mut list: Vec<Req> = rows.iter().filter_map(model::parse_history_row).collect();
                            list.sort_by_key(|r| r.row);
                            let Some(last) = list.last() else { break };
                            at = last.row;
                            fresh.extend(list);
                            if !more {
                                break;
                            }
                        }
                        Err(a) => {
                            if a.status == StatusCode::SERVICE_UNAVAILABLE {
                                self.recording = Some(false);
                            }
                            self.problem = a.message();
                            break;
                        }
                    }
                }
                if let Source::History { cursor } = &mut self.source {
                    *cursor = at;
                }
                if !fresh.is_empty() {
                    self.problem.clear();
                }
                let fresh = self.number(fresh);
                self.requests.extend(fresh);
            }
            Source::Live { cursor, at } => {
                let (mut after, mut last) = (cursor.clone(), *at);
                let mut fresh = Vec::new();
                for _ in 0..5 {
                    match live_page(state, &after).await {
                        Ok(v) => {
                            self.live = b(&v, "usage_statistics_enabled");
                            if b(&v, "gap") {
                                self.gaps.push((last, now));
                            }
                            fresh.extend(
                                v.get("records")
                                    .and_then(Value::as_array)
                                    .into_iter()
                                    .flatten()
                                    .filter_map(model::parse_usage_record),
                            );
                            after = s(&v, "cursor").to_owned();
                            last = now;
                            self.problem.clear();
                            if !b(&v, "more") {
                                break;
                            }
                        }
                        Err(e) => {
                            self.problem = e;
                            break;
                        }
                    }
                }
                self.source = Source::Live {
                    cursor: after,
                    at: last,
                };
                let fresh = self.number(fresh);
                self.requests.extend(fresh);
            }
        }
        self.retain(now);
    }

    /// Reads for a page view: starts on the first visit, then polls.
    pub(crate) async fn refresh(&mut self, state: &Arc<Management>) {
        self.last_read = Some(std::time::Instant::now());
        if self.since == 0 && !self.on {
            self.start(state).await;
        } else {
            self.poll(state).await;
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum LogState {
    #[default]
    Loading,
    Ok,
    Off,
}

/// One session's copy of the server log: the newest 300 lines first, then what is
/// appended since.
#[derive(Default)]
pub(crate) struct LogBuffer {
    lines: Vec<LogLine>,
    after: i64,
    state: LogState,
    error: String,
    at: i64,
    next: u64,
}

impl LogBuffer {
    pub(crate) async fn read(&mut self, state: &Arc<Management>) {
        let uri = if self.after > 0 {
            format!("/v8/management/history/events?after={}&limit=1000", self.after)
        } else {
            "/v8/management/history/events?limit=300".to_owned()
        };
        let a = data::get(state, management::history::events, &uri).await;
        if a.status == StatusCode::SERVICE_UNAVAILABLE {
            self.state = LogState::Off;
            self.lines.clear();
            self.after = 0;
            self.error.clear();
            return;
        }
        if !a.ok() {
            self.error = a.message();
            if self.state == LogState::Loading {
                self.state = LogState::Ok;
            }
            return;
        }
        let mut events: Vec<LogLine> = a
            .json()
            .get("events")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(model::parse_line(e.get("line")?.as_str()?, e.get("id")?.as_i64()?)))
            .collect();
        events.sort_by_key(|e| e.row);
        for e in &mut events {
            self.next += 1;
            e.n = self.next;
        }
        if let Some(last) = events.last() {
            self.after = last.row;
        }
        self.lines.extend(events);
        if self.lines.len() > KEEP {
            self.lines.drain(..self.lines.len() - KEEP);
        }
        self.state = LogState::Ok;
        self.error.clear();
        self.at = fmt::now_ms();
    }
}

/// Starts or stops watching.
pub(crate) async fn watch(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let mut watch = ctx.session().watch.lock().await;
    if form.get("action") == "stop" {
        watch.stop();
        drop(watch);
        return ctx.done(
            "activity",
            "Stopped watching. Requests finishing now are not captured.",
            false,
        );
    }
    watch.start(&state).await;
    let problem = watch.problem.clone();
    drop(watch);
    if problem.is_empty() {
        ctx.done("activity", "Watching requests.", false)
    } else {
        ctx.done("activity", format!("Could not start watching: {problem}"), true)
    }
}

/// First-run setup: asks this proxy for its model list with the first client key.
/// Without a client key the proxy is keyless (it serves only this machine), and the
/// test asks as such a tool would.
pub(crate) async fn setup_test(State(state): State<Arc<Management>>, req: Request) -> Response {
    let vantage = data::Vantage::of(&req);
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if form.get("action") == "done" {
        let mut st = ctx.session().state();
        st.setup_started = false;
        st.setup_verified = false;
        drop(st);
        return ctx.done("activity", "", false);
    }
    let config = data::config_value(&state).await.unwrap_or(Value::Null);
    let key = data::client_keys(&config).into_iter().next().unwrap_or_default();
    let with = if key.is_empty() {
        "the proxy's keyless mode"
    } else {
        "your client key"
    };
    match data::client_models(&state, &key, &vantage).await {
        Ok(models) if !models.is_empty() => {
            let mut st = ctx.session().state();
            st.setup_key_hash = Some(data::digest_hex(&key));
            st.setup_verified = true;
            drop(st);
            ctx.done(
                "activity",
                format!(
                    "Setup verified: the proxy answered {with} with {}.",
                    plural_s(models.len() as i64, "model")
                ),
                false,
            )
        }
        Ok(_) => ctx.done(
            "activity",
            "The proxy accepted the request, but no model is available right now: accounts are cooling down or disabled.",
            true,
        ),
        Err(e) => ctx.done("activity", e, true),
    }
}

/// A saved failed-request log, as the Management API serves it.
pub(crate) async fn error_log(
    State(state): State<Arc<Management>>,
    axum::extract::Path(name): axum::extract::Path<String>,
    req: Request,
) -> Response {
    if let Err(r) = begin(&state, req).await {
        return *r;
    }
    let uri = format!("/v8/management/observability/logs/errors/{}", url_component(&name));
    let a = data::routed(
        &state,
        "/v8/management/observability/logs/errors/{name}",
        get(management::logs::download_error_log),
        &uri,
    )
    .await;
    let mut response = (a.status, a.body).into_response();
    for name in [header::CONTENT_TYPE, header::CONTENT_DISPOSITION] {
        if let Some(v) = a.headers.get(&name) {
            response.headers_mut().insert(name, v.clone());
        }
    }
    response
}

/// The top bar's issue count, the same on every page: accounts, limit readings and the
/// session's watched requests, as Activity lists them. Not needed for a live region.
pub(crate) async fn badge(ctx: &Ctx) -> Option<(usize, bool)> {
    if ctx.fragment {
        return None;
    }
    let snap = data::accounts(&ctx.state).await;
    let mut watch = ctx.session().watch.lock().await;
    // Recent failures count on every page: read what finished since, at most once every
    // few seconds per session.
    if watch.last_read.is_none_or(|t| t.elapsed() >= BADGE_FRESH) {
        watch.refresh(&ctx.state).await;
    }
    issue_badge(&model::issues(
        &snap.list,
        &ctx.state.dashboard.limits.readings(),
        &watch.requests,
        watch.recording,
        &watch.problem,
        fmt::now_ms(),
    ))
}

const BADGE_FRESH: std::time::Duration = std::time::Duration::from_secs(3);

/// The issue count for the top bar.
pub(crate) fn issue_badge(issues: &[model::Issue]) -> Option<(usize, bool)> {
    (!issues.is_empty()).then(|| (issues.len(), issues.iter().any(|i| i.bad)))
}

fn name_of(accounts: &[Value], auth: &str) -> String {
    match accounts.iter().find(|a| s(a, "auth_index") == auth) {
        Some(a) => model::account_name(a),
        None if auth.is_empty() => "Unknown".into(),
        None => format!("Removed account {}", auth.chars().take(6).collect::<String>()),
    }
}

/// Query parameters of the requests view, as a link keeps them.
struct Filters {
    q: String,
    failed: bool,
    account: String,
    span: i64,
    full: bool,
}

impl Filters {
    fn of(ctx: &Ctx) -> Self {
        let span = match ctx.q("span") {
            "5" => 5,
            "60" => 60,
            _ => 15,
        };
        Self {
            q: ctx.q("q").trim().to_owned(),
            failed: ctx.q("failed") == "1",
            account: ctx.q("account").to_owned(),
            span,
            full: ctx.q("charts") == "full",
        }
    }
    fn query(&self, extra: &[(&str, &str)]) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if !self.q.is_empty() {
            q.append_pair("q", &self.q);
        }
        if self.failed {
            q.append_pair("failed", "1");
        }
        if !self.account.is_empty() {
            q.append_pair("account", &self.account);
        }
        if self.span != 15 {
            q.append_pair("span", &self.span.to_string());
        }
        if self.full {
            q.append_pair("charts", "full");
        }
        for (k, v) in extra {
            q.append_pair(k, v);
        }
        q.finish()
    }
    fn link(&self, base: &str, extra: &[(&str, &str)]) -> String {
        let q = self.query(extra);
        if q.is_empty() {
            base.to_owned()
        } else {
            format!("{base}?{q}")
        }
    }
    fn matches(&self, r: &Req, accounts: &[Value]) -> bool {
        let needle = self.q.to_lowercase();
        (!self.failed || r.failed)
            && (self.account.is_empty() || r.auth == self.account)
            && (needle.is_empty()
                || [
                    r.model.clone(),
                    r.id.clone(),
                    r.status.to_string(),
                    r.endpoint.clone(),
                    r.provider.clone(),
                    name_of(accounts, &r.auth),
                ]
                .iter()
                .any(|v| v.to_lowercase().contains(&needle)))
    }
    fn active(&self) -> bool {
        self.failed || !self.account.is_empty() || !self.q.is_empty()
    }
}

fn source_tabs(ctx: &Ctx, server: bool) -> Html {
    html! {
        div.seg role="group" aria-label="Source" {
            a href={ (ctx.root) "activity" } aria-current=[(!server).then_some("page")] { "Requests" }
            a href={ (ctx.root) "activity/server" } aria-current=[server.then_some("page")] { "Server log" }
        }
    }
}

/// The requests view.
pub(crate) async fn requests_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let session = ctx.session().clone();
    let snap = data::accounts(&state).await;
    let mut watch = session.watch.lock().await;
    watch.refresh(&state).await;
    let mut log = session.log.lock().await;
    let opened: Option<u64> = ctx.q("open").parse().ok();
    // A detail lists the request's log lines, so the log is read with it.
    if opened.is_some() {
        log.read(&state).await;
    }
    let now = fmt::now_ms();
    let readings = state.dashboard.limits.readings();
    let issues = model::issues(
        &snap.list,
        &readings,
        &watch.requests,
        watch.recording,
        &watch.problem,
        now,
    );
    let filters = Filters::of(&ctx);
    let keys = data::client_keys(&snap.config);
    // First run, as the former dashboard had it: no accounts, or setup was started in
    // this session (it saw no accounts) and is not finished. A client key is optional:
    // a keyless proxy with accounts shows its requests.
    let (setup_key, started) = {
        let mut st = session.state();
        if snap.error.is_none() && snap.list.is_empty() {
            st.setup_started = true;
        }
        (st.setup_key_hash.clone(), st.setup_started)
    };
    let current_key = keys.first().cloned().unwrap_or_default();
    let tested = setup_key.is_some_and(|h| data::digest_hex(&current_key) == h);
    let first_run = snap.error.is_none() && (snap.list.is_empty() || started);
    let open_id = opened
        .and_then(|n| watch.requests.iter().find(|r| r.n == n))
        .map(|r| r.id.clone());
    let live_text = if open_id.is_some() {
        "Paused: a request is open"
    } else if !watch.on {
        "Stopped: not watching"
    } else {
        "Live"
    }
    .to_owned();
    let live = requests_live(
        &ctx, &watch, &log, &snap, &issues, &filters, first_run, tested, now, &live_text,
    );
    let live = with_request_log(&ctx, &state, live, open_id.as_deref()).await;
    drop(log);
    drop(watch);
    let badge = issue_badge(&issues);
    respond(&ctx, "Activity", Nav::Activity, badge, live, |live| {
        html! {
            div.page.fill {
                (toolbar(&ctx, &filters, &snap.list, first_run, &live_text))
                (live)
            }
        }
    })
}

/// The Live label: whether this view refreshes now, and if not, why. The script updates
/// it while it holds the list still.
fn live_state(text: &str) -> Html {
    let live = text == "Live";
    html! {
        span.live-state data-live-state {
            span class={ "dot " (if live { "live pulse" } else { "off" }) } {}
            span { (text) }
            @if live { noscript { span.small.muted { " (reload to update)" } } }
        }
    }
}

fn toolbar(ctx: &Ctx, f: &Filters, accounts: &[Value], first_run: bool, live: &str) -> Html {
    html! {
        div.toolbar {
            h1.sr { "Activity" }
            (source_tabs(ctx, false))
            @if !first_run {
            form.filters-form method="get" action={ (ctx.root) "activity" } data-autosubmit {
                label.search {
                    span.sr { "Search requests" }
                    input type="search" name="q" value=(f.q) placeholder="Search model, account, status or ID";
                }
                details.filters-box {
                    summary.btn { "Filters" @if f.failed || !f.account.is_empty() || f.span != 15 { span.dot.live aria-hidden="true" {} span.sr { " (on)" } } }
                    div.filters {
                        label.inline-field { span { "Window" }
                            select name="span" {
                                @for (m, name) in [(5, "5 min"), (15, "15 min"), (60, "1 hour")] {
                                    option value=(m) selected[f.span == m] { (name) }
                                }
                            }
                        }
                        label.inline-field { span { "Show" }
                            select name="failed" {
                                option value="" selected[!f.failed] { "All" }
                                option value="1" selected[f.failed] { "Failed" }
                            }
                        }
                        label.inline-field { span.sr { "Account" }
                            select name="account" {
                                option value="" { "All accounts" }
                                @for a in accounts {
                                    @let k = s(a, "auth_index");
                                    option value=(k) selected[k == f.account] { (model::label(&model::provider(a))) ": " (model::account_name(a)) }
                                }
                            }
                        }
                    }
                }
                @if f.full { input type="hidden" name="charts" value="full"; }
                button.btn type="submit" data-js-hide { "Apply" }
            }
            div.end {
                (live_state(live))
                @if live == "Live" { button.btn type="button" data-pause aria-pressed="false" title="Hold the list still; new entries wait" hidden { "Pause" } }
                a.btn.quiet href=(f.link(&ctx.to("activity"), &[])) data-refresh-link { "Refresh" }
                @let charts = Filters { full: !f.full, q: f.q.clone(), account: f.account.clone(), failed: f.failed, span: f.span };
                a.btn.quiet href=(charts.link(&ctx.to("activity"), &[])) {
                    span.long-label { (if f.full { "Hide trends and timeline" } else { "Show trends and timeline" }) }
                    span.short-label aria-hidden="true" { (if f.full { "Hide trends" } else { "Trends" }) }
                }
            }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn requests_live(
    ctx: &Ctx,
    watch: &Watch,
    log: &LogBuffer,
    snap: &data::Accounts,
    issues: &[model::Issue],
    f: &Filters,
    first_run: bool,
    tested: bool,
    now: i64,
    live_text: &str,
) -> Html {
    let accounts = &snap.list;
    let open: Option<&Req> = ctx
        .q("open")
        .parse::<u64>()
        .ok()
        .and_then(|n| watch.requests.iter().find(|r| r.n == n));
    let to = now;
    let from = to - f.span * 60_000;
    let shown: Vec<&Req> = watch
        .requests
        .iter()
        .filter(|r| f.matches(r, accounts) && r.ended() > from && r.at < to)
        .collect();
    let total = model::request_totals(shown.iter().copied());
    let window = if f.span == 60 {
        "hour".to_owned()
    } else {
        format!("{} minutes", f.span)
    };
    // What of the window this session did not see: counts over it are lower bounds.
    let mut blind: Vec<(i64, i64, &str)> = Vec::new();
    if watch.since == 0 {
        blind.push((from, to, "before"));
    } else if watch.since > from {
        blind.push((from, watch.since.min(to), "before"));
    }
    for (a, b2) in &watch.gaps {
        if *b2 > from {
            blind.push(((*a).max(from), (*b2).min(to), "gap"));
        }
    }
    if watch.retained_after > from {
        blind.push((from, watch.retained_after.min(to), "retained"));
    }
    if !watch.on && watch.stopped_at > 0 {
        blind.push((watch.stopped_at.max(from), to, "stopped"));
    }
    let watched = watched_ms(from, to, &blind);
    let held = open.is_some();
    let poll_src = f.link(&ctx.to("activity"), &[("fragment", "1")]);
    let detail = open.map(|r| request_detail(ctx, r, accounts, log, f));
    html! {
        div #live .live data-poll=[(!held && watch.on).then_some("3000")] data-src=(poll_src) data-live-text=(live_text) {
            @if !watch.problem.is_empty() {
                (notice("bad", html! { "Could not read live requests: " (watch.problem) @if watch.on { " Trying again every few seconds." } }))
            }
            @if watch.recording == Some(false) {
                (notice("warn", html! {
                    "This server records no request history: the history store is off ("
                    span.mono { "storage.backend: none" } ") or failed to open. "
                    @if watch.live { "Requests come from the live usage feed while this page is open." }
                    @else { "The live usage feed is off too (" span.mono { "observability.usage.usage-statistics-enabled" } "), so no requests can be shown. " }
                    a href={ (ctx.root) "settings/system" } { "See Settings" }
                }))
            }
            div class={ "split" (if detail.is_some() { " open" } else { "" }) } {
                div.list {
                    @if first_run {
                        div.scroll { (setup(ctx, snap, tested)) }
                    } @else if !watch.on && watch.since == 0 {
                        div.empty {
                            h2 { "Not watching requests" }
                            p.muted { "Draws each request as it finishes: which account took it, how long it ran, its tokens and cache use. Starting reads the last hour back from the server's history." }
                            (watch_button(ctx, "start", "Start watching", "primary"))
                        }
                    } @else {
                        div.scroll {
                            (issue_list(ctx, issues, accounts, now))
                            section.live-sum aria-label={ "Live requests, last " (window) } {
                                dl.figures-inline {
                                    div.window { dt.sr { "Window" } dd { strong { "Last " (window) } } }
                                    div { dt.small.muted { "Requests" } dd { strong { (num(total.requests)) } } dd class={ "small " (if total.failed > 0 { "code-status bad" } else { "muted" }) } { (num(total.failed)) " failed" } dd.small.muted { (rate_text(total.requests, watched)) } }
                                    div { dt.small.muted { "Input" } dd { strong { (if total.reported > 0 { compact(total.input) } else { "—".into() }) } } dd.small.muted { (if total.reported > 0 { format!("{} from cache", percent(total.cached, total.input)) } else { "no reported usage".into() }) } }
                                    div { dt.small.muted { "Output" } dd { strong { (if total.reported > 0 { compact(total.output) } else { "—".into() }) } } }
                                    div { dt.small.muted { "First token" } dd { strong { (total.ttft.map_or("—".into(), duration)) } } dd.small.muted { (if total.ttft.is_some() { format!("median; slowest {}", duration(total.slowest)) } else { "no successful timing".into() }) } }
                                }
                                @if !blind.is_empty() {
                                    p.small.muted.watched {
                                        span.hatch-key aria-hidden="true" {}
                                        span {
                                            (if watched > 0 { format!("Watched {} of the last {window}", fmt::span(watched)) } else { format!("Nothing watched in the last {window}") })
                                            (if !watch.on { ", not watching now" } else { "" })
                                            ", so these counts are lower bounds."
                                        }
                                    }
                                }
                            }
                            @if f.full { (charts_section(ctx, &shown, accounts, from, to, f, &total, watched)) }
                            (request_table(ctx, watch, &shown, &blind, accounts, f, &window, open.map(|r| r.n)))
                        }
                    }
                    div.status-line {
                        span role="status" data-status tabindex="-1" {
                            @if first_run { (if accounts.is_empty() { "No accounts, so nothing is sent through the proxy." } else { "Finish setup to verify your tool can reach the proxy." }) }
                            @else if !watch.on { (if watch.since > 0 { format!("Stopped watching at {}. Requests finishing now are not captured.", time(if watch.stopped_at > 0 { watch.stopped_at } else { now }, false)) } else { "Not watching.".into() }) }
                            @else if watch.resumed_at > 0 { "Watching again since " (time(watch.resumed_at, false)) "; first started at " (time(watch.since + HOUR, false)) "." }
                            @else { "Watching since " (time(watch.since + HOUR, false)) "." }
                        }
                        @if watch.on && !first_run { (watch_button(ctx, "stop", "Stop watching", "link")) }
                        @if !watch.on && watch.since > 0 { (watch_button(ctx, "start", "Start again", "link")) }
                        span.wide-only.grow.end-note { "A request appears when it finishes. The last hour, at most 2,000." }
                    }
                }
                @if let Some(d) = detail { (d) }
            }
        }
    }
}

fn watch_button(ctx: &Ctx, action: &str, label: &str, class: &str) -> Html {
    html! {
        form.inline method="post" action={ (ctx.root) "activity/watch" } {
            (csrf(ctx))
            input type="hidden" name="action" value=(action);
            button type="submit" class=(if class == "link" { "link".to_owned() } else { format!("btn {class}") }) { (label) }
        }
    }
}

fn watched_ms(from: i64, to: i64, blind: &[(i64, i64, &str)]) -> i64 {
    let mut spans: Vec<(i64, i64)> = blind
        .iter()
        .map(|(a, b, _)| ((*a).max(from), (*b).min(to)))
        .filter(|(a, b)| b > a)
        .collect();
    spans.sort();
    let (mut seen, mut at) = (0, from);
    for (a, b) in spans {
        if a > at {
            seen += a.min(to) - at;
        }
        at = at.max(b);
        if at >= to {
            break;
        }
    }
    if at < to {
        seen += to - at;
    }
    seen.max(0)
}

fn rate_text(count: i64, watched: i64) -> String {
    if watched < 30_000 {
        return if watched > 0 {
            "rate after 30 s of watching".into()
        } else {
            "nothing watched in this window".into()
        };
    }
    if count == 0 {
        return "none in this window".into();
    }
    let r = count as f64 / (watched as f64 / 60_000.0);
    if r < 0.1 {
        "under 0.1 a minute".into()
    } else if r < 10.0 {
        format!("{r:.1} a minute")
    } else {
        format!("{} a minute", r.round())
    }
}

/// An issue's stable key, from what it is about rather than its place in the list.
fn issue_key(kind: &str, title: &str, href: &str) -> String {
    data::digest_hex(&format!("{kind}\u{0}{title}\u{0}{href}"))[..12].to_owned()
}

fn issue_list(ctx: &Ctx, issues: &[model::Issue], accounts: &[Value], now: i64) -> Html {
    let serving = accounts
        .iter()
        .filter(|a| !b(a, "disabled") && model::cred_state(a, now).lamp == model::Lamp::Ok && !b(a, "configured_only"))
        .count();
    let unknown = accounts
        .iter()
        .filter(|a| b(a, "configured_only") && !b(a, "disabled"))
        .count();
    html! {
        section.issues aria-labelledby="issues-title" {
            @if issues.is_empty() {
                p.small.muted.state-line #issues-title {
                    (dot("ok"))
                    span {
                        "No issues in the last 15 minutes: " (plural_s(serving as i64, "account")) " reported ready"
                        @if unknown > 0 { ", " (plural_s(unknown as i64, "configured key")) " with unknown health" }
                        "."
                    }
                }
            } @else {
                details.issue-box open[issues.len() <= 3] {
                    summary { h2 #issues-title { (plural_s(issues.len() as i64, "issue")) " in the last 15 minutes" } }
                    ul {
                        @for i in issues {
                            li class=(if i.bad { "bad" } else { "warn" }) {
                                (dot(if i.bad { "bad" } else { "warn" }))
                                div.what {
                                    strong { (i.title) }
                                    span.small.muted { (i.detail) " " span.meta { "· " (i.kind) @if i.last > 0 { ", last " (time(i.last, true)) } } }
                                }
                                @if let Some((label, href)) = &i.action { a.btn.small #{ "issue-" (issue_key(i.kind, &i.title, href)) } href={ (ctx.root) (href) } { (label) } }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn charts_section(
    ctx: &Ctx,
    shown: &[&Req],
    accounts: &[Value],
    from: i64,
    to: i64,
    f: &Filters,
    total: &model::Totals,
    watched: i64,
) -> Html {
    let size = ((to - from) / 30).max(1);
    let first = from / size * size;
    let steps = |pick: &dyn Fn(&Req) -> (i64, i64)| {
        let mut out = vec![(0i64, 0i64); ((to - first) / size + 1) as usize];
        for r in shown {
            let i = ((r.ended() - first) / size) as usize;
            if let Some(s) = out.get_mut(i) {
                let (a, b2) = pick(r);
                s.0 += a;
                s.1 += b2;
            }
        }
        out
    };
    let requests = steps(&|r| if r.failed { (0, 1) } else { (1, 0) });
    let input = steps(&|r| {
        if r.usage_reported {
            (r.cache_read, r.input - r.cache_read)
        } else {
            (0, 0)
        }
    });
    let output = steps(&|r| (if r.usage_reported { r.output } else { 0 }, 0));
    let ttft = step_medians(shown, first, size, ((to - first) / size + 1) as usize);
    let lanes = lanes(accounts, shown, &f.account, to, |r| {
        format!("{}#detail", f.link(&ctx.to("activity"), &[("open", &r.n.to_string())]))
    });
    html! {
        section.activity-charts aria-label="Trends and timeline" {
            div.trends {
                (charts::trend("Requests", &num(total.requests), &format!("{}, {} failed", rate_text(total.requests, watched), total.failed), &requests, "bad"))
                (charts::trend("Input tokens", &(if total.reported > 0 { compact(total.input) } else { "—".into() }), &(if total.reported > 0 { format!("{} read from cache", percent(total.cached, total.input)) } else { "no reported usage".into() }), &input, "light"))
                (charts::trend("Output tokens", &(if total.reported > 0 { compact(total.output) } else { "—".into() }), &(if total.reasoning > 0 { format!("{} reasoning", compact(total.reasoning)) } else { "no reasoning tokens".into() }), &output, "light"))
                (charts::medians("First token, median", &total.ttft.map_or("—".into(), duration), &(if total.ttft.is_some() { format!("median per step; slowest {}; a gap has no timing", duration(total.slowest)) } else { "no successful timing".into() }), &ttft))
            }
            @if !lanes.is_empty() { (charts::timeline(&lanes, from, to)) }
        }
    }
}

/// The median time to first token of the successful requests in each step; `None` for a
/// step without one. Durations are never summed.
fn step_medians(shown: &[&Req], first: i64, size: i64, n: usize) -> Vec<Option<i64>> {
    let mut steps: Vec<Vec<i64>> = vec![Vec::new(); n];
    for r in shown.iter().filter(|r| !r.failed && r.ttft > 0) {
        if let Some(s) = usize::try_from((r.ended() - first) / size)
            .ok()
            .and_then(|i| steps.get_mut(i))
        {
            s.push(r.ttft);
        }
    }
    steps
        .into_iter()
        .map(|mut v| {
            v.sort_unstable();
            match v.len() {
                0 => None,
                n if n % 2 == 1 => Some(v[n / 2]),
                n => Some((v[n / 2 - 1] + v[n / 2]) / 2),
            }
        })
        .collect()
}

/// The timeline's lanes: one per account that can take requests, in the server's
/// order, then one per removed account a shown request names. Lanes and marks are keyed
/// by auth index, never by display name, so accounts sharing a name keep their own.
fn lanes(accounts: &[Value], shown: &[&Req], only: &str, to: i64, href: impl Fn(&Req) -> String) -> Vec<charts::Lane> {
    let mut lanes: Vec<charts::Lane> = Vec::new();
    for a in accounts {
        let k = s(a, "auth_index");
        if (!only.is_empty() && only != k) || (b(a, "disabled") && !shown.iter().any(|r| r.auth == k)) {
            continue;
        }
        let lamp = if b(a, "disabled") || b(a, "configured_only") {
            "off"
        } else {
            model::cred_state(a, to).lamp.class()
        };
        let (name, hint) = if model::is_api_key(a) {
            (
                Some(s(a, "label"))
                    .filter(|l| !l.is_empty())
                    .unwrap_or("API key")
                    .to_owned(),
                model::key_hint(a),
            )
        } else {
            (model::account_name(a), String::new())
        };
        lanes.push(charts::Lane {
            key: k.to_owned(),
            name,
            hint,
            sub: model::label(&model::provider(a)),
            lamp,
            marks: Vec::new(),
        });
    }
    for r in shown {
        let title = format!(
            "{}, {} {}, {}",
            time(r.ended(), true),
            if r.failed { "failed" } else { "" },
            r.status,
            r.model
        );
        let mark = (r.at, r.ended(), r.failed, href(r), title);
        match lanes.iter_mut().find(|l| l.key == r.auth) {
            Some(lane) => lane.marks.push(mark),
            None => lanes.push(charts::Lane {
                key: r.auth.clone(),
                name: name_of(accounts, &r.auth),
                hint: String::new(),
                sub: String::new(),
                lamp: "off",
                marks: vec![mark],
            }),
        }
    }
    lanes
}

#[allow(clippy::too_many_arguments)]
fn request_table(
    ctx: &Ctx,
    watch: &Watch,
    shown: &[&Req],
    blind: &[(i64, i64, &str)],
    accounts: &[Value],
    f: &Filters,
    window: &str,
    selected: Option<u64>,
) -> Html {
    let gaps: Vec<&(i64, i64, &str)> = blind.iter().filter(|g| g.2 == "gap" || g.2 == "retained").collect();
    enum Row<'a> {
        Request(&'a Req),
        Gap(i64, i64, bool),
    }
    let mut rows: Vec<(i64, Row)> = shown.iter().map(|r| (r.ended(), Row::Request(r))).collect();
    rows.extend(gaps.iter().map(|g| (g.1, Row::Gap(g.0, g.1, g.2 == "retained"))));
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    html! {
        @if rows.is_empty() {
            div.empty {
                @if f.active() && !watch.requests.is_empty() {
                    h2 { "No requests match" }
                    p.muted { (plural_s(watch.requests.len() as i64, "request")) " watched; none match the search and filters in this window." }
                    a.btn href={ (ctx.root) "activity" } { "Clear search and filters" }
                } @else if !watch.requests.is_empty() {
                    h2 { "Nothing in the last " (window) }
                    p.muted { (plural_s(watch.requests.len() as i64, "request")) " finished earlier. " a href=(Filters { span: 60, q: f.q.clone(), account: f.account.clone(), failed: f.failed, full: f.full }.link(&ctx.to("activity"), &[])) { "Show the last hour" } }
                } @else {
                    h2 { "No requests yet" }
                    p.muted { "Each request shows up here when it finishes. Earlier days are on " a href={ (ctx.root) "usage" } { "Usage" } ", from the same history." }
                }
            }
        } @else {
            table.requests {
                caption.sr { "Requests that finished in the last " (window) ", newest first" }
                thead { tr {
                    th scope="col" { "Finished" } th scope="col" { "Status" } th scope="col" { "Model" } th.c-acct scope="col" { "Account" }
                    th.num.c-dur scope="col" { "Duration" } th.num.c-wide scope="col" { "First token" } th.num.c-mid scope="col" { "Input" }
                    th.num.c-wide scope="col" { "From cache" } th.num.c-mid scope="col" { "Output" }
                } }
                tbody {
                    @for (_, row) in &rows {
                        @match row {
                            Row::Gap(a, b2, retained) => tr.gap-row { td colspan="9" { (dot("warn")) " " (if *retained { "Discarded locally" } else { "Not captured" }) ": requests between " (time(*a, true)) " and " (time(*b2, true)) "." } },
                            Row::Request(r) => {
                                @let name = name_of(accounts, &r.auth);
                                tr class={ (if r.failed { "failed" } else { "" }) (if selected == Some(r.n) { " sel" } else { "" }) } {
                                    td { a.cellbtn #{ "req-" (r.n) } href={ (f.link(&ctx.to("activity"), &[("open", &r.n.to_string())])) "#detail" } aria-label={ (time(r.ended(), true)) ", " (if r.failed { "failed " } else { "" }) (r.status) ", " (r.model) ": open this request" } { (time(r.ended(), true)) } }
                                    td { span class={ "code-status" (if r.failed { " bad" } else { "" }) } { (if r.status > 0 { r.status.to_string() } else { "Failed".into() }) } }
                                    td { span.mono.model { (r.model) } div.acct-under.small.muted { (name) " · " (model::label(&r.provider)) } }
                                    td.c-acct { (name) " " span.faint { (model::label(&r.provider)) } }
                                    td.num.c-dur { (duration(r.took())) }
                                    td.num.c-wide { (if r.ttft > 0 { duration(r.ttft) } else { "—".into() }) }
                                    td.num.c-mid { (if r.usage_reported { num(r.input) } else { "—".into() }) }
                                    td.num.c-wide { (if r.usage_reported { percent(r.cache_read, r.input) } else { "—".into() }) }
                                    td.num.c-mid { (if r.usage_reported { num(r.output) } else { "—".into() }) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A detail beside its list (or over it, below 1100 px). Links open it at `#detail`, so
/// focus lands in it; Close returns to the row that opened it.
pub(crate) fn detail_panel(close: &str, label: &str, head: Html, body: Html) -> Html {
    html! {
        aside.panel #detail tabindex="-1" aria-label=(label) {
            header {
                div.grow { (head) }
                a.btn.small.quiet.close href=(close) data-close { "Close" }
            }
            div.body { (body) }
        }
    }
}

fn log_body(l: &LogLine) -> Html {
    html! {
        @if let Some(a) = &l.access {
            span.msg { span class={ "code-status" (if a.status >= 400 { " bad" } else { "" }) } { (a.status) } " " (a.method) " " (a.path) "  " span.faint { (fmt::go_duration(&a.duration)) } }
        } @else {
            span.msg { (l.message) }
        }
    }
}

fn request_detail(ctx: &Ctx, r: &Req, accounts: &[Value], log: &LogBuffer, f: &Filters) -> Html {
    let close = format!("{}#req-{}", f.link(&ctx.to("activity"), &[]), r.n);
    let related: Vec<&LogLine> = log
        .lines
        .iter()
        .filter(|l| !l.id.is_empty() && r.id.ends_with(&l.id))
        .collect();
    let known = accounts.iter().any(|a| s(a, "auth_index") == r.auth);
    let raw = serde_json::to_string_pretty(&r.raw).unwrap_or_default();
    let head = html! {
        h2 { span class={ "code-status" (if r.failed { " bad" } else { "" }) } { (if r.status > 0 { r.status.to_string() } else { "Failed".into() }) } " " span.mono { (r.model) } }
        p.small.muted { "Started " (time(r.at, true)) ", finished " (time(r.ended(), true)) ", took " (duration(r.took())) }
    };
    let body = html! {
        @if r.failed {
            section {
                h3 { "Failure" }
                (notice("bad", html! { "The provider answered HTTP " (r.status) @if !r.fail_code.is_empty() { " (" (r.fail_code) ")" } @if !r.fail_message.is_empty() { ": " (r.fail_message) } @else { "." } }))
                @if !r.fail_body.is_empty() { pre.code #fail-body { (fmt::pretty(&r.fail_body)) } (copy_button("#fail-body", "Copy response")) }
                @else { p.small.muted { "The server recorded no response body." } }
            }
        }
        section {
            dl.facts {
                dt { "Account" }
                dd { @if known { a href={ (ctx.root) "accounts/" (url_component(&r.auth)) } { (name_of(accounts, &r.auth)) } } @else { (name_of(accounts, &r.auth)) } " " span.faint { (model::label(&r.provider)) } }
                dt { "Endpoint" } dd.mono { (if r.endpoint.is_empty() { "Not reported" } else { &r.endpoint }) }
                dt { "Client" } dd { (if r.client.is_empty() { "Not reported" } else { &r.client }) }
                dt { "Response" } dd { (if r.stream { "Streamed" } else { "Sent whole" }) }
                @if !r.effort.is_empty() { dt { "Reasoning effort" } dd { (r.effort) } }
                dt { "Request ID" } dd.row { span.mono #request-id { (r.id) } (copy_button("#request-id", "Copy ID")) }
            }
        }
        section {
            h3 { "Timing" }
            @if r.stages.is_empty() {
                p.small.muted { "Took " (duration(r.took())) @if r.ttft > 0 { ", first token after " (duration(r.ttft)) } ". The server reported no stage timings for this request." }
            } @else {
                ol.stages {
                    // A request never finishes before the stages the server timed in it.
                    @let finished = r.took();
                    @for (label, ms) in r.stages.iter().cloned().chain(std::iter::once(("Finished".to_owned(), finished))) {
                        li {
                            span { (label) }
                            svg.track viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true" { rect x="0" y="0" height="4" width=(format!("{:.1}", (ms as f64 / finished.max(1) as f64 * 100.0).clamp(0.0, 100.0))) {} }
                            span.num { (duration(ms)) }
                        }
                    }
                }
                p.small.muted { "Time since the request arrived. The server timed only the stages listed." }
            }
        }
        section {
            h3 { "Tokens" }
            @if r.usage_reported {
                dl.facts {
                    dt { "Input" } dd { (num(r.input)) }
                    dt.sub { "Read from cache" } dd { (num(r.cache_read)) " " span.faint { (percent(r.cache_read, r.input)) } }
                    dt.sub { "Written to cache" } dd { (num(r.cache_write)) }
                    dt.sub { "Not cached" } dd { (num(r.uncached())) }
                    dt { "Output" } dd { (num(r.output)) }
                    @if r.reasoning > 0 { dt.sub { "Reasoning" } dd { (num(r.reasoning)) } }
                }
            } @else { p.small.muted { "The provider did not report usage for this request." } }
        }
        section {
            h3 { "Server log lines" }
            @if related.is_empty() {
                p.small.muted { (if log.state == LogState::Off { "The server records no history, so no log lines are kept for this request." } else { "No loaded log line has this request ID." }) }
            } @else {
                div.loglines.card {
                    @for l in &related {
                        a class={ "logline " (l.level) } href={ (ctx.root) "activity/server?open=" (l.n) "#detail" } { span.t { (log_time(l)) } span.lvl { (l.level) } (log_body(l)) }
                    }
                }
            }
        }
        (request_log_section(ctx, &r.id, &f.link(&ctx.to("activity"), &[("open", &r.n.to_string()), ("log", "1")])))
        details {
            summary.small { "Record as the server sent it" }
            pre.code #raw-record { (raw) }
            div.row { (copy_button("#raw-record", "Copy record")) span.small.muted { "Client keys and addresses are left out." } }
        }
    };
    detail_panel(
        &close,
        &format!(
            "Request {} details",
            r.id.chars()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>()
        ),
        head,
        body,
    )
}

fn log_time(l: &LogLine) -> String {
    l.timestamp
        .get(11..)
        .map(str::to_owned)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "—".into())
}

pub(crate) fn copy_button(target: &str, label: &str) -> Html {
    // A stable id, so focus on it survives a refresh of its region.
    html! { button.btn.small #{ "copy-" (target.trim_start_matches('#')) } type="button" data-copy=(target) hidden { (label) } }
}

/// The full request log for one request ID: read only when asked for (it holds prompts).
fn request_log_section(ctx: &Ctx, id: &str, read: &str) -> Html {
    let asked = ctx.q("log") == "1";
    html! {
        section #request-log {
            h3 { "Full request log" }
            @if !asked {
                div.row {
                    a.btn.small href={ (read) "#request-log" } { "Read request and response" }
                    span.small.muted { "Includes the prompt and the provider's answer." }
                }
            } @else {
                (PendingLog(id.to_owned()).placeholder())
            }
        }
    }
}

/// The request log is read by the page handler before rendering (see `with_request_log`).
struct PendingLog(String);

impl PendingLog {
    fn placeholder(&self) -> Html {
        html! { div data-request-log=(self.0) {} }
    }
}

/// The log as the Management API serves it, or why there is none.
async fn read_request_log(state: &Arc<Management>, id: &str) -> Result<Option<String>, String> {
    let uri = format!("/v8/management/observability/logs/requests/{}", url_component(id));
    let a = data::routed(
        state,
        "/v8/management/observability/logs/requests/{id}",
        get(management::logs::request_log),
        &uri,
    )
    .await;
    if a.ok() {
        Ok(Some(a.text()))
    } else if a.status == StatusCode::NOT_FOUND {
        Ok(None)
    } else {
        Err(a.message())
    }
}

fn request_log_markup(ctx: &Ctx, result: Result<Option<String>, String>) -> Html {
    html! {
        @match result {
            Ok(Some(text)) => {
                pre.code #request-log-text { (text) }
                div.row { (copy_button("#request-log-text", "Copy log")) }
                p.small.muted { "Headers that carry credentials are redacted by the server before the log is written." }
            }
            Ok(None) => p.small.muted { "The server has no request log for this ID. It saves one for every request only while request logging is on; with it off, only failed requests are saved. " a href={ (ctx.root) "settings" } { "Logging settings" } },
            Err(e) => (notice("bad", html! { "Could not read the request log: " (e) })),
        }
    }
}

/// Replaces the request-log placeholder of a rendered page with the log itself. The log
/// is read only here, after an explicit ask (`log=1`).
async fn with_request_log(ctx: &Ctx, state: &Arc<Management>, markup: Html, id: Option<&str>) -> Html {
    let Some(id) = id.filter(|_| ctx.q("log") == "1") else {
        return markup;
    };
    let placeholder = PendingLog(id.to_owned()).placeholder().into_string();
    let log = request_log_markup(ctx, read_request_log(state, id).await).into_string();
    Html::from_already_escaped(markup.into_string().replacen(&placeholder, &log, 1))
}

/// The server log view.
pub(crate) async fn log_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let session = ctx.session().clone();
    let snap = data::accounts(&state).await;
    // Always the watch before the log, as the requests view takes them.
    let watch = session.watch.lock().await;
    let mut log = session.log.lock().await;
    log.read(&state).await;
    let now = fmt::now_ms();
    let issues = model::issues(
        &snap.list,
        &state.dashboard.limits.readings(),
        &watch.requests,
        watch.recording,
        &watch.problem,
        now,
    );
    let q = ctx.q("q").trim().to_owned();
    let kind = match ctx.q("kind") {
        k @ ("requests" | "problems") => k.to_owned(),
        _ => "all".to_owned(),
    };
    let own = ctx.q("own") == "1";
    let link = |extra: &[(&str, &str)]| {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        if !q.is_empty() {
            s.append_pair("q", &q);
        }
        if kind != "all" {
            s.append_pair("kind", &kind);
        }
        if own {
            s.append_pair("own", "1");
        }
        for (k, v) in extra {
            s.append_pair(k, v);
        }
        let s = s.finish();
        if s.is_empty() {
            ctx.to("activity/server")
        } else {
            format!("{}?{s}", ctx.to("activity/server"))
        }
    };
    let needle = q.to_lowercase();
    let shown: Vec<&LogLine> = log
        .lines
        .iter()
        .rev()
        .filter(|l| own || !l.own)
        .filter(|l| match kind.as_str() {
            "requests" => l.access.is_some(),
            "problems" => l.level == "warn" || l.level == "error",
            _ => true,
        })
        .filter(|l| needle.is_empty() || l.raw.to_lowercase().contains(&needle))
        .collect();
    let open = ctx
        .q("open")
        .parse::<u64>()
        .ok()
        .and_then(|n| log.lines.iter().find(|l| l.n == n));
    let files = ctx.q("files") == "1";
    let error_files = if files {
        let a = data::get(
            &state,
            management::logs::error_logs,
            "/v8/management/observability/logs/errors",
        )
        .await;
        Some(if a.ok() {
            Ok(a.json()
                .get("files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default())
        } else {
            Err(a.message())
        })
    } else {
        None
    };
    let request_log = state
        .rt
        .config()
        .document
        .get("observability")
        .and_then(|o| o.get("logs"))
        .and_then(|l| l.get("request-log"))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false);
    let held = open.is_some() || files;
    let detail = match (open, &error_files) {
        (Some(l), _) => Some(line_detail(
            &ctx,
            l,
            &log,
            &watch,
            &snap.list,
            &format!("{}#line-{}", link(&[]), l.n),
        )),
        (None, Some(list)) => Some(files_detail(&ctx, list, request_log, &link(&[]))),
        _ => None,
    };
    let live_text = if held { "Paused: a detail is open" } else { "Live" };
    let live = html! {
        div #live .live data-poll=[(!held).then_some("3000")] data-src=(link(&[("fragment", "1")])) data-live-text=(live_text) {
            @if !log.error.is_empty() {
                (notice("bad", html! { "Could not read the server log: " (log.error) @if !log.lines.is_empty() { " The lines below were read at " (time(log.at, true)) "." } }))
            }
            div class={ "split" (if detail.is_some() { " open" } else { "" }) } {
                div.list {
                    @if log.state == LogState::Off {
                        div.empty {
                            h2 { "The server records no history" }
                            p.muted { "The server log is read from the history store, which is off (" span.mono { "storage.backend: none" } ") or failed to open. Standard output still has the log." }
                        }
                    } @else if shown.is_empty() {
                        div.empty {
                            @if (!q.is_empty() || kind != "all" || own) && !log.lines.is_empty() {
                                h2 { "No lines match" }
                                p.muted { (num(log.lines.len() as i64)) " lines are loaded; none match the search and filters." }
                                a.btn href={ (ctx.root) "activity/server" } { "Clear search and filters" }
                            } @else {
                                h2 { "The log is empty" }
                                p.muted { "Lines appear here as the server writes them." }
                            }
                        }
                    } @else {
                        div.scroll.loglines #log-lines role="log" aria-label="Server log, newest first" tabindex="0" {
                            @for (i, l) in shown.iter().enumerate() {
                                @if i > 0 && !l.timestamp.is_empty() && !shown[i - 1].timestamp.is_empty() && l.timestamp.get(..10) != shown[i - 1].timestamp.get(..10) {
                                    div.logday { (l.timestamp.get(..10).unwrap_or_default()) }
                                }
                                a #{ "line-" (l.n) } class={ "logline " (l.level) (if open.is_some_and(|o| o.n == l.n) { " sel" } else { "" }) } href={ (link(&[("open", &l.n.to_string())])) "#detail" } {
                                    span.t { (log_time(l)) } span.lvl { (l.level) } (log_body(l))
                                }
                            }
                        }
                    }
                    div.status-line {
                        span role="status" data-status tabindex="-1" { "Newest first. New lines join as the server writes them." }
                        @if log.state == LogState::Ok { span.wide-only { (num(shown.len() as i64)) " of " (num(log.lines.len() as i64)) " loaded lines; this session keeps the newest " (num(KEEP as i64)) } }
                    }
                }
                @if let Some(d) = detail { (d) }
            }
        }
    };
    let live = with_request_log(&ctx, &state, live, open.map(|l| l.id.as_str())).await;
    drop(watch);
    drop(log);
    let badge = issue_badge(&issues);
    respond(&ctx, "Server log", Nav::Activity, badge, live, |live| {
        html! {
            div.page.fill {
                div.toolbar {
                    h1.sr { "Activity" }
                    (source_tabs(&ctx, true))
                    form.filters-form method="get" action={ (ctx.root) "activity/server" } data-autosubmit {
                        label.search { span.sr { "Search log lines" } input type="search" name="q" value=(q) placeholder="Search lines, a path or a request ID"; }
                        label.inline-field { span { "Show" }
                            select name="kind" {
                                option value="all" selected[kind == "all"] { "All" }
                                option value="requests" selected[kind == "requests"] { "Requests" }
                                option value="problems" selected[kind == "problems"] { "Warnings and errors" }
                            }
                        }
                        label.check.small { input type="checkbox" name="own" value="1" checked[own]; "Dashboard's own calls" }
                        button.btn type="submit" data-js-hide { "Apply" }
                    }
                    div.end {
                        (live_state(live_text))
                        @if !held { button.btn type="button" data-pause aria-pressed="false" hidden { "Pause" } }
                        @if files { a.btn href=(link(&[])) aria-current="true" { "Hide log files" } }
                        @else { a.btn href={ (link(&[("files", "1")])) "#detail" } { "Log files" } }
                    }
                }
                (live)
            }
        }
    })
}

fn line_detail(ctx: &Ctx, l: &LogLine, log: &LogBuffer, watch: &Watch, accounts: &[Value], close: &str) -> Html {
    let related: Vec<&LogLine> = log
        .lines
        .iter()
        .filter(|x| !l.id.is_empty() && x.id == l.id && x.n != l.n)
        .collect();
    let seen = watch
        .requests
        .iter()
        .find(|r| !l.id.is_empty() && r.id.ends_with(&l.id));
    let head = html! {
        h2 { @if let Some(a) = &l.access { (a.status) " " (a.method) " " (a.path) } @else { "Log line" } }
        p.small.muted { @if l.timestamp.is_empty() { "No timestamp" } @else { (l.timestamp) " (server local time; timezone not reported)" } @if !l.level.is_empty() { ", " (l.level) } }
    };
    let body = html! {
        section { pre.code.tall #log-raw { (l.raw) } div.row { (copy_button("#log-raw", "Copy line")) } }
        @if let Some(a) = &l.access {
            section { dl.facts {
                dt { "Status" } dd { span class={ "code-status" (if a.status >= 400 { " bad" } else { "" }) } { (a.status) } }
                dt { "Server handled in" } dd { (fmt::go_duration(&a.duration)) }
                dt { "Request" } dd.mono { (a.method) " " (a.path) }
                dt { "From" } dd.mono { (a.client) }
            } }
        }
        @if !l.id.is_empty() {
            section {
                h3 { "Same request " span.mono.faint { (l.id) } }
                @if let Some(r) = seen {
                    p.small { "Recorded: " span.mono { (r.model) } " on " (name_of(accounts, &r.auth)) @if r.usage_reported { ", " (num(r.input + r.output)) " tokens" } ". "
                        a href={ (ctx.root) "activity?span=60&open=" (r.n) "#detail" } { "Model, timing and tokens" } }
                }
                @if !related.is_empty() {
                    div.loglines.card { @for x in &related { a class={ "logline " (x.level) } href={ (ctx.root) "activity/server?open=" (x.n) "#detail" } { span.t { (log_time(x)) } span.lvl { (x.level) } (log_body(x)) } } }
                } @else if seen.is_none() { p.small.muted { "No other loaded line has this request ID." } }
            }
            @if !l.own { (request_log_section(ctx, &l.id, &format!("{}?open={}&log=1", ctx.to("activity/server"), l.n))) }
        }
    };
    detail_panel(close, "Log line details", head, body)
}

fn files_detail(ctx: &Ctx, list: &Result<Vec<Value>, String>, request_log: bool, close: &str) -> Html {
    let now = fmt::now_ms();
    let head = html! { h2 { "Log files" } };
    let body = html! {
        section {
            h3 { "Saved failed requests" }
            p.small.muted { "With request logging off, the server saves the full request and response of each failed request." }
            @match list {
                Err(e) => (notice("bad", html! { "Could not list the files: " (e) })),
                Ok(files) if files.is_empty() => p.small { "No files. " (if request_log { "Request logging is on, so failed requests are in the request logs instead." } else { "No request has failed since the log was last cleared." }) },
                Ok(files) => ul.keys {
                    @for f in files {
                        @let name = s(f, "name");
                        li {
                            span.grow {
                                span.mono.wrap-anywhere { (name) }
                                span.small.muted.block {
                                    @if let Some(m) = f.get("modified").and_then(Value::as_i64) { (fmt::when(m * 1000, now)) }
                                    @if let Some(size) = f.get("size").and_then(Value::as_i64).filter(|s| *s > 0) { ", " (num((size + 1023) / 1024)) " KB" }
                                }
                            }
                            a.btn.small href={ (ctx.root) "activity/error-logs/" (url_component(name)) } download=(name) { "Download" span.sr { " " (name) } }
                        }
                    }
                },
            }
        }
    };
    detail_panel(close, "Log files", head, body)
}

/// First run: what to do before the proxy can serve anything. Each step is done when the
/// server says so; the client key is optional (without one the proxy is keyless and
/// serves only this machine).
fn setup(ctx: &Ctx, snap: &data::Accounts, tested: bool) -> Html {
    let keys = data::client_keys(&snap.config);
    let verified = ctx.session().state().setup_verified;
    let has_accounts = !snap.list.is_empty();
    let steps = [
        (
            has_accounts,
            "Add an account",
            "Sign in to a Claude, Codex, xAI or Meta subscription, or add a provider API key.",
            Some(("add-account", "Add an account")),
        ),
        (
            !keys.is_empty(),
            "Create a client key (optional)",
            "Tools prove themselves to this proxy with a client key, separate from your management key. Without one the proxy serves only tools on this machine.",
            Some(("tools", "Create a client key")),
        ),
        (
            tested,
            "Send a test request",
            "Asks this proxy for its model list, as a tool would. It uses none of your plan's limits.",
            None,
        ),
    ];
    let required = [0usize, 2];
    let left = required.iter().filter(|i| !steps[**i].0).count();
    // The primary button is the next required step; the optional key never is.
    let next = required.iter().copied().find(|i| !steps[*i].0);
    let finish = |label: &str, class: &str| {
        html! {
            form.inline method="post" action={ (ctx.root) "activity/setup" } {
                (csrf(ctx))
                input type="hidden" name="action" value="done";
                button type="submit" class=(class) { (label) }
            }
        }
    };
    html! {
        section.setup {
            @if verified && tested {
                h2.row { (dot("ok")) "Setup verified" }
                p { "The proxy answered with its model list. Your tools can use it now; their requests appear here as they finish." }
                div { (finish("Show live requests", "btn primary")) }
            } @else {
                h2 { "Set up the proxy " span.muted.small { (2 - left) " of 2 required steps done" } }
                p.small.muted { "Complete these steps to connect a tool and verify that it can reach the proxy." }
                ol {
                    @for (i, (done, title, text, href)) in steps.iter().enumerate() {
                        li class={ (if *done { "done" } else { "" }) (if Some(i) == next { " next" } else { "" }) } {
                            span.mark aria-hidden="true" { (if *done { "✓".to_owned() } else { (i + 1).to_string() }) }
                            div {
                                strong { (title) } @if *done { span.sr { ", done" } }
                                @if !*done { p.small.muted { (text) @if i == 2 && !has_accounts { " Available once an account is added." } } }
                            }
                            @if !*done {
                                div {
                                    @if let Some((href, label)) = href {
                                        a class={ "btn small" (if Some(i) == next { " primary" } else { "" }) } href={ (ctx.root) (href) } { (label) }
                                    } @else if has_accounts {
                                        form.inline method="post" action={ (ctx.root) "activity/setup" } {
                                            (csrf(ctx))
                                            button type="submit" class={ "btn small" (if Some(i) == next { " primary" } else { "" }) } { "Send test request" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                @if has_accounts { p.small { (finish("Skip setup and show live requests", "link")) } }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two credentials with the same display name keep separate lanes, each with its own
    /// requests.
    #[test]
    fn timeline_lanes_are_keyed_by_auth_index() {
        let account = |index: &str| serde_json::json!({"auth_index": index, "provider": "claude", "email": "same@example.invalid"});
        let accounts = [account("a1"), account("b2")];
        let row = |id: i64, auth: &str| {
            model::parse_history_row(&serde_json::json!({"id": id, "at": 2_000, "latency_ms": 10, "auth_index": auth}))
                .unwrap()
        };
        let (r1, r2, r3) = (row(1, "a1"), row(2, "b2"), row(3, "gone"));
        let shown = [&r1, &r2, &r2, &r3];
        let lanes = lanes(&accounts, &shown, "", 3_000, |r| r.row.to_string());
        let marks: Vec<(&str, usize)> = lanes.iter().map(|l| (l.key.as_str(), l.marks.len())).collect();
        assert_eq!(marks, [("a1", 1), ("b2", 2), ("gone", 1)]);
        assert_eq!(lanes[0].name, lanes[1].name, "the same display name");
    }

    /// W8: each step shows the median first-token time of its successful requests, and
    /// a step without one stays empty rather than zero.
    #[test]
    fn first_token_steps_are_medians_not_sums() {
        let row = |id: i64, at: i64, ttft: i64, status: i64| {
            model::parse_history_row(&serde_json::json!({"id": id, "at": at, "latency_ms": 0, "ttft_ms": ttft, "status": status, "failed": status >= 400}))
                .unwrap()
        };
        let rs = [
            row(1, 10, 100, 200),
            row(2, 20, 300, 200),
            row(3, 30, 900, 200),
            row(4, 40, 5_000, 529),
            row(5, 250, 40, 200),
            row(6, 260, 60, 200),
        ];
        let shown: Vec<&Req> = rs.iter().collect();
        assert_eq!(step_medians(&shown, 0, 100, 4), [Some(300), None, Some(50), None]);
    }

    /// Issues of the same kind and link, for different providers, keep separate ids.
    #[test]
    fn issue_keys_include_the_title() {
        let a = issue_key("Accounts", "No Claude account can serve", "accounts");
        let b = issue_key("Accounts", "No Codex account can serve", "accounts");
        assert_ne!(a, b);
        assert_eq!(a, issue_key("Accounts", "No Claude account can serve", "accounts"));
    }

    #[test]
    fn watched_time_excludes_blind_spans() {
        assert_eq!(watched_ms(0, 100, &[]), 100);
        assert_eq!(watched_ms(0, 100, &[(0, 30, "before"), (20, 50, "gap")]), 50);
        assert_eq!(watched_ms(0, 100, &[(0, 100, "before")]), 0);
        assert_eq!(rate_text(10, 10_000), "rate after 30 s of watching");
        assert_eq!(rate_text(30, 60_000), "30 a minute");
    }
}
