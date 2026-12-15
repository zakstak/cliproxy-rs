//! Accounts: which ones work, which need attention, and when limits reset; enabling,
//! disabling, renewing and deleting; and adding an account through the Management API's
//! sign-in flows (`oauth/auth-url`, `oauth/status`, `oauth/callback`, `oauth/session`).
//! The list refreshes every 10 seconds while open.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use maud::{Html, html};
use serde_json::{Value, json};

use super::auth::{Ctx, begin};
use super::data;
use super::fmt::{self, plural_s, span};
use super::model::{self, Bar, Lamp, b, s, url_component};
use super::session::{Login, LoginEnd};
use super::{Nav, csrf, dot, html_response, meter, notice, respond};
use crate::gateway::management::{self, Management};

struct Item {
    a: Value,
    row: model::Row,
    lamp: Lamp,
    limits: model::Limits,
    key: String,
}

fn items(state: &Management, list: &[Value], now: i64) -> Vec<Item> {
    list.iter()
        .map(|a| {
            let key = model::key(a);
            let limits = model::limits(a, state.dashboard.limits.reading(&key).as_ref());
            let mut row = model::account_row(a, &limits, now);
            if b(a, "configured_only") {
                row.word = "Configured".into();
            }
            let lamp = model::account_lamp(a, &row);
            Item {
                a: a.clone(),
                row,
                lamp,
                limits,
                key,
            }
        })
        .collect()
}

fn lookup(a: &Value) -> Value {
    let mut v = json!({"name": s(a, "name")});
    if !s(a, "auth_index").is_empty() {
        v["auth_index"] = s(a, "auth_index").into();
    }
    v
}

fn bar_meter(name: &str, bar: &Bar, stale: bool) -> Html {
    match bar {
        Bar::Used { used, note } => meter(name, Some(*used), note, "", stale),
        Bar::Unknown(why) => meter(name, None, "", why, stale),
    }
}

fn check_label(state: &Management, key: &str) -> String {
    if let Some(p) = state.dashboard.limits.pending(key) {
        return p.into();
    }
    let wait = state.dashboard.limits.wait(key);
    if wait.is_zero() {
        "Check limits".into()
    } else {
        format!("Check again in {}", span(wait.as_millis() as i64))
    }
}

fn action_for(ctx: &Ctx, it: &Item) -> Html {
    let a = &it.a;
    let base = format!("{}accounts/{}", ctx.root, url_component(&it.key));
    html! {
        @if it.lamp == Lamp::Bad && model::can_sign_in_again(a) {
            (super::action_button(ctx, &ctx.to("add-account"), html! { "Sign in again" span.sr { " to " (model::with_provider(a)) } }, "small primary", &[("target", s(a, "name")), ("target_index", s(a, "auth_index"))]))
        } @else if b(a, "disabled") && !b(a, "runtime_only") {
            (super::action_button(ctx, &format!("{base}/enable"), html! { "Enable" span.sr { " " (model::with_provider(a)) } }, "small", &[]))
        } @else if model::can_check(a) {
            @let blocked = !ctx.state.dashboard.limits.wait(&it.key).is_zero();
            form.inline method="post" action={ (base) "/check" } {
                (csrf(ctx))
                button.btn.small type="submit" aria-disabled=[blocked.then_some("true")] { (check_label(&ctx.state, &it.key)) span.sr { " for " (model::with_provider(a)) } }
            }
        }
    }
}

/// Filters of the list, kept in the address.
struct View {
    provider: String,
    status: String,
    q: String,
    sort: String,
}

impl View {
    fn of(ctx: &Ctx) -> Self {
        Self {
            provider: Some(ctx.q("provider"))
                .filter(|p| model::SIGN_INS.contains(p))
                .unwrap_or("all")
                .into(),
            status: Some(ctx.q("status"))
                .filter(|s| Lamp::parse(s).is_some())
                .unwrap_or("all")
                .into(),
            q: ctx.q("q").trim().into(),
            sort: Some(ctx.q("sort"))
                .filter(|s| ["reset", "name", "provider"].contains(s))
                .unwrap_or("attention")
                .into(),
        }
    }
    fn query(&self, provider: &str) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if provider != "all" {
            q.append_pair("provider", provider);
        }
        if self.status != "all" {
            q.append_pair("status", &self.status);
        }
        if !self.q.is_empty() {
            q.append_pair("q", &self.q);
        }
        if self.sort != "attention" {
            q.append_pair("sort", &self.sort);
        }
        q.finish()
    }
    fn filtered(&self) -> bool {
        self.provider != "all" || self.status != "all" || !self.q.is_empty()
    }
}

pub(crate) async fn list_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    render(&ctx, None).await
}

pub(crate) async fn detail_page(
    State(state): State<Arc<Management>>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    render(&ctx, Some(key)).await
}

async fn render(ctx: &Ctx, open: Option<String>) -> Response {
    let state = &ctx.state;
    let snap = data::accounts(state).await;
    let now = fmt::now_ms();
    let all = items(state, &snap.list, now);
    let view = View::of(ctx);
    let needle = view.q.to_lowercase();
    let in_provider: Vec<&Item> = all
        .iter()
        .filter(|i| view.provider == "all" || model::provider(&i.a) == view.provider)
        .collect();
    let mut rows: Vec<&Item> = in_provider
        .iter()
        .copied()
        .filter(|i| view.status == "all" || i.lamp.class() == view.status)
        .filter(|i| {
            needle.is_empty()
                || [
                    model::account_name(&i.a),
                    s(&i.a, "name").into(),
                    s(&i.a, "note").into(),
                    s(&i.a, "label").into(),
                    model::plan_name(&i.a),
                    model::label(&model::provider(&i.a)),
                ]
                .iter()
                .any(|v| v.to_lowercase().contains(&needle))
        })
        .collect();
    rows.sort_by(|x, y| {
        let name = model::account_name(&x.a).cmp(&model::account_name(&y.a));
        match view.sort.as_str() {
            "name" => name,
            "provider" => model::provider(&x.a).cmp(&model::provider(&y.a)).then(name),
            "reset" => x.row.next.cmp(&y.row.next).then(name),
            _ => x.lamp.cmp(&y.lamp).then(x.row.next.cmp(&y.row.next)).then(name),
        }
    });
    let opened = open
        .as_deref()
        .and_then(|k| all.iter().find(|i| i.key == k || s(&i.a, "name") == k));
    let count = |l: Lamp| all.iter().filter(|i| i.lamp == l).count();
    let summary: Vec<String> = [Lamp::Ok, Lamp::Warn, Lamp::Bad, Lamp::Off, Lamp::Idle]
        .into_iter()
        .filter(|l| count(*l) > 0)
        .map(|l| {
            if l == Lamp::Bad {
                format!(
                    "{} attention",
                    plural_s(count(l) as i64, "needs").replace("needss", "need")
                )
            } else {
                format!("{} {}", count(l), l.name().to_lowercase())
            }
        })
        .collect();
    let providers: Vec<&str> = model::SIGN_INS
        .iter()
        .copied()
        .filter(|p| all.iter().any(|i| model::provider(&i.a) == *p))
        .collect();
    let batch = ctx.session().state().batch.take();
    let here = if let Some(o) = opened {
        format!("accounts/{}", url_component(&o.key))
    } else {
        "accounts".into()
    };
    let q = view.query(&view.provider);
    let poll = format!(
        "{}{}{}fragment=1",
        ctx.to(&here),
        "?",
        if q.is_empty() { String::new() } else { format!("{q}&") }
    );
    // The models an account offers, for its detail (`/credentials/models`).
    let models = match opened.filter(|i| !model::is_api_key(&i.a)) {
        Some(i) => {
            let uri = format!(
                "/v8/management/credentials/models?name={}",
                url_component(s(&i.a, "name"))
            );
            let r = data::get(state, management::auth_files::models, &uri).await;
            Some(if r.ok() {
                Ok(r.json()
                    .get("models")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect::<Vec<_>>())
            } else {
                Err(r.message())
            })
        }
        None => None,
    };
    let detail = opened.map(|i| detail(ctx, i, &view, models.as_ref()));
    let live = html! {
        div #live .live data-poll=[opened.is_none().then_some("10000")] data-src=(poll) {
            @if let Some(e) = &snap.error {
                (notice("bad", html! { "Could not refresh accounts: " (e) }))
            }
            @if let Some((text, bad, failed)) = &batch {
                p class={ "small batch-result notice " (if *bad { "bad" } else { "live" }) } role=(if *bad { "alert" } else { "status" }) {
                    (dot(if *bad { "bad" } else { "live" })) span.grow { (text) @if *bad && !failed.is_empty() { " The failed accounts are still selected." } }
                }
            }
            @if all.is_empty() && snap.error.is_none() {
                div.empty {
                    h2 { "No accounts yet" }
                    p.muted { "The proxy answers your tools with the accounts you add here: a Claude, Codex, xAI or Meta subscription you sign in to, or a provider API key." }
                    div.row { a.btn.primary href={ (ctx.root) "add-account" } { "Add an account" } a.btn href={ (ctx.root) "tools" } { "Create a client key" } }
                }
            } @else {
                p.small.muted.summary role="status" data-status tabindex="-1" {
                    (plural_s(all.len() as i64, "account")) ": " (summary.join(", ")) "."
                    @if view.filtered() { " Showing " (rows.len()) ". " a href={ (ctx.root) "accounts" } { "Clear filters" } }
                }
                form #batch method="post" action={ (ctx.root) "accounts/batch" } {
                    (csrf(ctx))
                    div.batch {
                        span.small.muted { "Selected accounts:" }
                        button.btn.small type="submit" name="action" value="enable" { "Enable" }
                        button.btn.small type="submit" name="action" value="disable" { "Disable" }
                        button.btn.small type="submit" name="action" value="renew" { "Renew tokens" }
                        button.btn.small.danger type="submit" name="action" value="delete" { "Delete…" }
                        span.small.muted.hint { "API keys are managed in " a href={ (ctx.root) "settings/keys" } { "Provider keys" } "." }
                    }
                }
                div class={ "split accounts" (if detail.is_some() { " open" } else { "" }) } {
                    div.list {
                        @if rows.is_empty() {
                            div.empty {
                                h2 { "No accounts match" }
                                p.muted { (plural_s(all.len() as i64, "account")) " in total; none match the provider, state and search chosen." }
                                a.btn href={ (ctx.root) "accounts" } { "Clear filters" }
                            }
                        } @else {
                            div.scroll {
                                table.acct-table {
                                    caption.sr { "Accounts" }
                                    thead { tr {
                                        th.pickcol scope="col" { span.sr { "Select" } }
                                        th scope="col" { "Account" } th scope="col" { "Status" }
                                        th.c-lim scope="col" { "Session limit" } th.c-lim scope="col" { "Weekly limit" }
                                        th.c-read scope="col" { "Limits read" } th.num scope="col" { span.sr { "Action" } }
                                    } }
                                    tbody {
                                        @for it in &rows {
                                            @let a = &it.a;
                                            @let selected = batch.as_ref().is_some_and(|(_, _, f)| f.contains(&it.key));
                                            tr class={ (if opened.is_some_and(|o| o.key == it.key) { "sel" } else { "" }) (if b(a, "disabled") { " dim" } else { "" }) } {
                                                td.pickcol {
                                                    @if !b(a, "runtime_only") {
                                                        label.pick-hit { input #{ "pick-" (url_component(&it.key)) } type="checkbox" form="batch" name="k" value=(it.key) checked[selected] aria-label={ "Select " (model::with_provider(a)) }; }
                                                    }
                                                }
                                                td {
                                                    a.cellbtn.name #{ "acct-" (url_component(&it.key)) } href={ (ctx.root) "accounts/" (url_component(&it.key)) @if !q.is_empty() { "?" (q) } "#detail" } { strong { (model::account_name(a)) } }
                                                    div.small.muted { (model::subtitle(a)) }
                                                }
                                                td {
                                                    span.state-line { (dot(it.lamp.class())) span { (it.row.word) } }
                                                    @if !it.row.sub.is_empty() && it.lamp != Lamp::Ok { span.small.muted.reason { (it.row.sub) } }
                                                    @if let Some(e) = &it.limits.error { span.small.check-failed { span.code-status.bad { "Last check failed" @if let Some(c) = it.limits.code { " (HTTP " (c) ")" } ":" } " " (first_sentence(e)) } }
                                                    @if !it.row.last.is_empty() { span.small.muted.block { (it.row.last) } }
                                                    // The limit columns as one line, for the card layout on phones.
                                                    span.small.muted.lim-under { (limit_summary(it)) }
                                                }
                                                td.c-lim { (bar_meter("", &it.row.session, it.row.stale)) }
                                                td.c-lim { (bar_meter("", &it.row.weekly, it.row.stale)) }
                                                td.c-read.small.muted { (if model::has_limit_source(a) || it.limits.windows.is_some() { it.row.age.clone() } else { "no limit source".into() }) }
                                                td.num { span #{ "act-" (url_component(&it.key)) } { (action_for(ctx, it)) } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    @if let Some(d) = detail { (d) }
                }
            }
        }
    };
    let badge = super::activity::badge(ctx).await;
    respond(ctx, "Accounts", Nav::Accounts, badge, live, |live| {
        html! {
            div.page.fill.accounts-page {
                div.head {
                    h1 { "Accounts" }
                    // Only accounts with a usage source can be checked.
                    @if all.iter().any(|i| model::can_check(&i.a)) {
                        form.inline method="post" action={ (ctx.root) "accounts/check-all" } {
                            (csrf(ctx))
                            button.btn type="submit" aria-describedby="check-all-help" { "Check all limits" }
                        }
                        span.sr #check-all-help { "Asks each provider once, one account at a time. Each account at most once every 2 minutes." }
                    }
                    a.btn.primary href={ (ctx.root) "add-account" } { "Add account" }
                }
                @if !all.is_empty() {
                    form.acct-tools method="get" action={ (ctx.root) "accounts" } data-autosubmit {
                        div.seg role="group" aria-label="Provider" {
                            a href={ (ctx.root) "accounts" @let q = view.query("all"); @if !q.is_empty() { "?" (q) } } aria-current=[(view.provider == "all").then_some("page")] { "All " span.n { (all.len()) } }
                            @for p in &providers {
                                a href={ (ctx.root) "accounts?" (view.query(p)) } aria-current=[(view.provider == *p).then_some("page")] { (model::label(p)) " " span.n { (all.iter().filter(|i| model::provider(&i.a) == *p).count()) } }
                            }
                        }
                        @if view.provider != "all" { input type="hidden" name="provider" value=(view.provider); }
                        label.search { span.sr { "Search accounts" } input type="search" name="q" value=(view.q) placeholder="Search name, note or file"; }
                        details.filters-box {
                        summary.btn { "Filter and sort" @if view.status != "all" || view.sort != "attention" { span.dot.live aria-hidden="true" {} span.sr { " (changed)" } } }
                        div.filters {
                        label.inline-field { span { "Show" }
                            select name="status" {
                                option value="all" { "Any state (" (in_provider.len()) ")" }
                                @for l in [Lamp::Bad, Lamp::Warn, Lamp::Ok, Lamp::Off, Lamp::Idle] {
                                    option value=(l.class()) selected[view.status == l.class()] { (l.name()) " (" (in_provider.iter().filter(|i| i.lamp == l).count()) ")" }
                                }
                            }
                        }
                        label.inline-field { span { "Sort" }
                            select name="sort" {
                                @for (v, name) in [("attention", "Needs attention first"), ("reset", "Soonest weekly reset"), ("name", "Name"), ("provider", "Provider")] {
                                    option value=(v) selected[view.sort == v] { (name) }
                                }
                            }
                        }
                        }
                        }
                        button.btn type="submit" data-js-hide { "Apply" }
                    }
                }
                (live)
            }
        }
    })
}

/// Session and weekly use and how fresh they are, in one line; or why there are none.
fn limit_summary(it: &Item) -> String {
    let part = |name: &str, bar: &Bar| match bar {
        Bar::Used { used, .. } => Some(format!("{name} {}%", used.round())),
        Bar::Unknown(_) => None,
    };
    let parts: Vec<String> = [part("Session", &it.row.session), part("weekly", &it.row.weekly)]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        return match &it.row.weekly {
            Bar::Unknown(why) => format!("Limits: {why}"),
            Bar::Used { .. } => String::new(),
        };
    }
    format!("{} · {}", parts.join(", "), it.row.age)
}

fn first_sentence(text: &str) -> String {
    let t = regex_lite_strip_http(text);
    match t.find(". ") {
        Some(i) => t[..=i].to_owned(),
        None => t,
    }
}

fn regex_lite_strip_http(text: &str) -> String {
    match (text.find(" (HTTP "), text.find(')')) {
        (Some(a), Some(z)) if z > a => format!("{}{}", &text[..a], &text[z + 1..]),
        _ => text.to_owned(),
    }
}

fn detail(ctx: &Ctx, it: &Item, view: &View, models: Option<&Result<Vec<String>, String>>) -> Html {
    let a = &it.a;
    let now = fmt::now_ms();
    let q = view.query(&view.provider);
    let close = if q.is_empty() {
        format!("{}#acct-{}", ctx.to("accounts"), url_component(&it.key))
    } else {
        format!("{}?{q}#acct-{}", ctx.to("accounts"), url_component(&it.key))
    };
    let base = format!("{}accounts/{}", ctx.root, url_component(&it.key));
    let blocked = !ctx.state.dashboard.limits.wait(&it.key).is_zero();
    let confirm_delete = ctx.q("confirm") == "delete";
    let fields = |k: &str| {
        a.get(k)
            .map(|v| v.to_string().trim_matches('"').to_owned())
            .filter(|v| v != "null")
            .unwrap_or_default()
    };
    html! {
        aside.panel #detail tabindex="-1" aria-label={ (model::account_name(a)) " details" } {
            header {
                div.grow { h2 { (model::account_name(a)) } p.small.muted { (model::subtitle(a)) } }
                a.btn.small.quiet.close href=(close) data-close { "Close" }
            }
            div.body {
                @if model::is_api_key(a) {
                    section {
                        dl.facts {
                            dt { "Key" } dd.mono { (model::key_hint(a)) }
                            dt { "Group" } dd { (Some(s(a, "label")).filter(|l| !l.is_empty()).unwrap_or("No name")) }
                            dt { "ID" } dd.mono { (s(a, "auth_index").chars().take(8).collect::<String>()) }
                        }
                        p { a.btn.small href={ (ctx.root) "settings/keys?provider=" (model::provider(a)) "&key=" (url_component(s(a, "auth_index"))) } { "Manage this key in Provider keys" } }
                    }
                }
                section {
                    p.row { (dot(it.lamp.class())) strong { (it.row.word) } }
                    @if !s(a, "status_message").is_empty() { p.small { (s(a, "status_message")) } }
                    @if it.lamp == Lamp::Bad && model::can_sign_in_again(a) {
                        p.small.muted { "The provider no longer accepts this account's token. Signing in again replaces it in the same file and keeps the account's settings." }
                    }
                    @for c in a.get("cooldowns").and_then(Value::as_array).into_iter().flatten() {
                        @let retry = fmt::parse_time(s(c, "retry_at")).unwrap_or(0);
                        p.small.muted {
                            (if s(c, "model_key").is_empty() { "The whole account".to_owned() } else { format!("Model {}", s(c, "model_key")) })
                            " is waiting" @if let Some(st) = c.get("http_status").and_then(Value::as_i64) { " after HTTP " (st) } ": next try "
                            (if retry > now { format!("in {}", span(retry - now)) } else { "on the next request".into() })
                        }
                    }
                    div.row {
                        @if model::can_sign_in_again(a) {
                            (super::action_button(ctx, &ctx.to("add-account"), html! { "Sign in again" }, if it.lamp == Lamp::Bad { "small primary" } else { "small" }, &[("target", s(a, "name")), ("target_index", s(a, "auth_index"))]))
                        }
                        @if a.get("cooldowns").and_then(Value::as_array).is_some_and(|c| !c.is_empty()) {
                            (super::action_button(ctx, &format!("{base}/reset-cooldown"), html! { "Clear cooldown" }, "small", &[]))
                        }
                        @if !b(a, "runtime_only") {
                            (super::action_button(ctx, &format!("{base}/{}", if b(a, "disabled") { "enable" } else { "disable" }), html! { (if b(a, "disabled") { "Enable" } else { "Disable" }) }, "small", &[]))
                        }
                    }
                }
                section {
                    h3 { "Limits" }
                    @if let Some(windows) = &it.limits.windows {
                        @for w in windows {
                            (meter(&w.label, w.used, &w.reset.filter(|r| *r > now).map(|r| format!("resets {}, in {}", fmt::when(r, now), span(r - now))).unwrap_or_else(|| w.detail.clone()), &w.detail, it.row.stale))
                        }
                        p.small.muted {
                            (if it.limits.checked { "Read from the provider" } else { "Seen by the server in a response" })
                            @if it.limits.at > 0 { " " (fmt::when(it.limits.at, now)) }
                            @if it.row.stale { ". The account has not worked since, so this may be out of date" } "."
                        }
                    } @else if b(a, "disabled") {
                        p.small.muted { "Not read: the account is disabled." }
                    } @else if !model::has_limit_source(a) {
                        p.small.muted { (model::label(&model::provider(a))) " has no usage endpoint the proxy can read, so limits are unknown. A limit shows up as a status when the provider refuses a request." }
                    } @else if it.limits.error.is_none() {
                        p.small.muted { "Not read yet. The server also picks limits up from response headers once the account serves a request." }
                    }
                    @if let Some(e) = &it.limits.error {
                        (notice("bad", html! { "The last check failed: " (e) @if it.limits.windows.is_some() { " The limits above are the last good reading." } }))
                    }
                    @if model::can_check(a) {
                        div.row {
                            form.inline method="post" action={ (base) "/check" } {
                                (csrf(ctx))
                                button.btn.small type="submit" aria-disabled=[blocked.then_some("true")] { (check_label(&ctx.state, &it.key)) }
                            }
                            @if blocked && ctx.state.dashboard.limits.pending(&it.key).is_none() { span.small.muted { "One check per account every 2 minutes, so the provider is not asked too often." } }
                        }
                    }
                }
                section {
                    h3 { "Models" }
                    @match models {
                        _ if model::is_api_key(a) => p.small.muted { "Model routing for this key is configured under " a href={ (ctx.root) "settings/keys?provider=" (model::provider(a)) } { "Provider keys" } ". The server does not expose a per-key model list here." },
                        Some(Ok(list)) if !list.is_empty() => ul.chips { @for m in list { li.chip.mono { (m) } } },
                        Some(Ok(_)) => p.small.muted { "The server reports no models for this account." },
                        Some(Err(e)) => (notice("bad", html! { "Could not read models: " (e) })),
                        None => p.small.muted { "Models are not known for this account." },
                    }
                }
                section {
                    h3 { "Activity" }
                    ul.grid {
                        li { a href={ (ctx.root) "activity?account=" (url_component(s(a, "auth_index"))) } { "Live requests from this account" } }
                        li { a href={ (ctx.root) "usage?account=" (url_component(s(a, "auth_index"))) } { "Usage for this account" } }
                    }
                }
                details open[confirm_delete] {
                    summary.small { (if b(a, "runtime_only") { "Limit headers and where to manage this key" } else { "Routing, file and removal" }) }
                    div.stack {
                        @if !b(a, "runtime_only") {
                            form.stack method="post" action={ (base) "/fields" } novalidate {
                                (csrf(ctx))
                                h3 { "Routing" }
                                label.field { "Note" input type="text" name="note" value=(fields("note")); }
                                div.three {
                                    label.field { "Priority" input type="text" inputmode="numeric" name="priority" value=(fields("priority")) placeholder="0"; }
                                    label.field { "Weight" input type="text" inputmode="numeric" name="weight" value=(fields("weight")) placeholder="1"; }
                                    label.field { "Retries" input type="text" inputmode="numeric" name="request_retry" value=(fields("request_retry")) placeholder="Global"; }
                                }
                                div.row { button.btn.small type="submit" { "Save routing settings" } }
                            }
                            section {
                                h3 { "Credential file" }
                                dl.facts.small {
                                    dt { "File" } dd.mono { (s(a, "name")) }
                                    dt { "Auth index" } dd.mono { (s(a, "auth_index")) }
                                    @if let Some(t) = fmt::parse_time(s(a, "last_refresh")) { dt { "Token renewed" } dd { (fmt::when(t, now)) } }
                                    dt { "Lifetime" } dd { @match a.get("success").and_then(Value::as_i64) { Some(ok) => { (ok) " succeeded, " (a.get("failed").and_then(Value::as_i64).unwrap_or(0)) " failed" }, None => "Not reported" } }
                                }
                                div.row {
                                    (super::action_button(ctx, &format!("{base}/renew"), html! { "Renew token now" }, "small", &[]))
                                    a.btn.small href={ (base) "/download" } download=(s(a, "name")) title="The file holds the account's tokens." { "Download file" }
                                }
                            }
                        } @else {
                            p.small.muted { "This API key is part of the configuration. Its endpoint, weight and the other keys of its group are in Provider keys." }
                        }
                        @if let Some(signals) = a.pointer("/quota/signals").and_then(Value::as_object).filter(|m| !m.is_empty()) {
                            section {
                                h3 { "Limit headers the server saw" }
                                pre.code { @for (k, v) in signals { (k) ": " (v.as_str().unwrap_or_default()) "\n" } }
                            }
                        }
                        @if !b(a, "runtime_only") {
                            section #delete {
                                h3 { "Delete this account" }
                                p.small.muted { "Deletes " (s(a, "name")) " from the server. The sign-in at the provider is not revoked." }
                                @if confirm_delete {
                                    div.row.delete-confirm {
                                        a.btn.small.keep #keep href={ (base) "#detail" } autofocus { "Keep it" }
                                        (super::action_button(ctx, &format!("{base}/delete"), html! { "Delete " (model::account_name(a)) }, "danger small", &[]))
                                    }
                                } @else {
                                    div.row { a.btn.danger.small href={ (base) "?confirm=delete#keep" } { "Delete account…" } }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn find(state: &Arc<Management>, key: &str) -> Option<Value> {
    data::accounts(state)
        .await
        .list
        .into_iter()
        .find(|a| model::key(a) == key || s(a, "name") == key)
}

async fn set_disabled(state: &Arc<Management>, a: &Value, disabled: bool) -> data::Answer {
    let mut body = lookup(a);
    body["disabled"] = disabled.into();
    data::call_json(
        state,
        management::auth_files::status,
        Method::PATCH,
        "/v8/management/credentials/status",
        &body,
    )
    .await
}

async fn renew(state: &Arc<Management>, a: &Value) -> data::Answer {
    data::call_json(
        state,
        management::auth_files::refresh,
        Method::POST,
        "/v8/management/credentials/refresh",
        &lookup(a),
    )
    .await
}

async fn delete(state: &Arc<Management>, a: &Value) -> data::Answer {
    data::call_json(
        state,
        management::auth_files::delete,
        Method::DELETE,
        "/v8/management/credentials",
        &json!({"names": [s(a, "name")]}),
    )
    .await
}

/// One account action: enable, disable, check, renew, reset-cooldown, fields, delete.
pub(crate) async fn act(
    State(state): State<Arc<Management>>,
    Path((key, action)): Path<(String, String)>,
    req: Request,
) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let here = format!("accounts/{}", url_component(&key));
    let Some(a) = find(&state, &key).await else {
        return ctx.done("accounts", "That account is gone.", true);
    };
    let who = model::with_provider(&a);
    let result: Result<String, String> = match action.as_str() {
        "enable" | "disable" => {
            let r = set_disabled(&state, &a, action == "disable").await;
            if r.ok() {
                Ok(format!("{who} {action}d."))
            } else {
                Err(format!(
                    "{} {who} failed: {}",
                    if action == "enable" { "Enabling" } else { "Disabling" },
                    r.message()
                ))
            }
        }
        "check" => match super::limits::check(&state, &a).await {
            Ok(()) => match state.dashboard.limits.reading(&model::key(&a)).and_then(|r| r.error) {
                Some(e) => Err(format!("Limit check for {who} failed: {}", first_sentence(&e))),
                None => Ok(format!("Limits read for {who}.")),
            },
            Err(e) => Err(e),
        },
        "renew" => {
            let r = renew(&state, &a).await;
            if r.ok() {
                Ok("Token renewed.".into())
            } else {
                Err(format!("Renewing the token failed: {}", r.message()))
            }
        }
        "reset-cooldown" => {
            let r = data::call_json(
                &state,
                management::auth_files::cooldown_reset,
                Method::POST,
                "/v8/management/routing/cooldown/reset",
                &json!({"auth_index": s(&a, "auth_index")}),
            )
            .await;
            if r.ok() {
                Ok("Cooldown cleared.".into())
            } else {
                Err(format!("Clearing the cooldown failed: {}", r.message()))
            }
        }
        "fields" => {
            let name = [s(&a, "id"), s(&a, "name")]
                .into_iter()
                .find(|v| !v.is_empty())
                .unwrap_or_default();
            let mut patch = json!({"name": name, "note": form.get("note").trim()});
            for (k, name) in [
                ("priority", "Priority"),
                ("weight", "Weight"),
                ("request_retry", "Retries"),
            ] {
                let v = form.get(k).trim();
                if v.is_empty() {
                    if a.get(k).is_some_and(|v| !v.is_null()) {
                        patch[k] = Value::Null;
                    }
                } else if let Ok(n) = v.parse::<i64>() {
                    patch[k] = n.into();
                } else {
                    return ctx.done(
                        &here,
                        format!("{name} must be a whole number, such as 2. Nothing was saved."),
                        true,
                    );
                }
            }
            let r = data::call_json(
                &state,
                management::auth_files::fields,
                Method::PATCH,
                "/v8/management/credentials/fields",
                &patch,
            )
            .await;
            if r.ok() {
                Ok("Routing settings saved.".into())
            } else {
                Err(format!("Saving routing settings failed: {}", r.message()))
            }
        }
        "delete" => {
            let r = delete(&state, &a).await;
            return if r.ok() {
                ctx.done("accounts", format!("{who} deleted."), false)
            } else {
                ctx.done(&here, format!("Deleting {who} failed: {}", r.message()), true)
            };
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match result {
        Ok(text) => ctx.done(&here, text, false),
        Err(text) => ctx.done(&here, text, true),
    }
}

/// The credential file, as the Management API serves it.
pub(crate) async fn download(State(state): State<Arc<Management>>, Path(key): Path<String>, req: Request) -> Response {
    if let Err(r) = begin(&state, req).await {
        return *r;
    }
    let Some(a) = find(&state, &key).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let uri = format!(
        "/v8/management/credentials/download?name={}",
        url_component(s(&a, "name"))
    );
    let r = data::get(&state, management::auth_files::download, &uri).await;
    let mut response = (r.status, r.body).into_response();
    for name in [header::CONTENT_TYPE, header::CONTENT_DISPOSITION] {
        if let Some(v) = r.headers.get(&name) {
            response.headers_mut().insert(name, v.clone());
        }
    }
    response
}

/// Selected accounts: enable, disable, renew or delete (asking first).
pub(crate) async fn batch(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let keys = form.all("k");
    let action = form.get("action").to_owned();
    if keys.is_empty() {
        return ctx.done("accounts", "Select accounts first.", true);
    }
    let list = data::accounts(&state).await.list;
    let picked: Vec<Value> = keys
        .iter()
        .filter_map(|k| list.iter().find(|a| &model::key(a) == k))
        .filter(|a| !b(a, "runtime_only"))
        .cloned()
        .collect();
    if action == "delete" {
        // Ask first, naming each account.
        let main = html! {
            div.page.narrow {
                div.head { h1 { "Delete " (plural_s(picked.len() as i64, "account")) "?" } }
                div.stack {
                    p { (if picked.len() == 1 { "Deletes this account from the server. The sign-in at the provider is not revoked." } else { "Deletes these accounts from the server. Sign-ins at the providers are not revoked." }) }
                    ul.bullets { @for a in &picked { li { (model::with_provider(a)) } } }
                    form.row method="post" action={ (ctx.root) "accounts/batch" } {
                        (csrf(&ctx))
                        @for a in &picked { input type="hidden" name="k" value=(model::key(a)); }
                        a.btn.keep #keep href={ (ctx.root) "accounts" } autofocus { (if picked.len() == 1 { "Keep it" } else { "Keep them" }) }
                        button.btn.danger type="submit" name="action" value="delete-confirmed" { (if picked.len() == 1 { "Delete it".to_owned() } else { format!("Delete {}", picked.len()) }) }
                    }
                }
            }
        };
        return html_response(
            StatusCode::OK,
            super::document(
                &ctx,
                "Delete accounts",
                Nav::Accounts,
                super::activity::badge(&ctx).await,
                main,
            ),
        );
    }
    let verb = match action.as_str() {
        "enable" => "enabled",
        "disable" => "disabled",
        "renew" => "renewed",
        "delete-confirmed" => "deleted",
        _ => return ctx.done("accounts", "Unknown action.", true),
    };
    let mut ok = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for a in &picked {
        let r = match action.as_str() {
            "enable" => set_disabled(&state, a, false).await,
            "disable" => set_disabled(&state, a, true).await,
            "renew" => renew(&state, a).await,
            _ => delete(&state, a).await,
        };
        if r.ok() {
            ok.push(model::with_provider(a));
        } else {
            failed.push((model::key(a), format!("{} ({})", model::with_provider(a), r.message())));
        }
    }
    let mut text = format!("{} {verb}.", plural_s(ok.len() as i64, "account"));
    if !failed.is_empty() {
        text = format!(
            "{text} Failed: {}.",
            failed.iter().map(|f| f.1.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    ctx.session().state().batch = Some((text, !failed.is_empty(), failed.into_iter().map(|f| f.0).collect()));
    super::see_other(&ctx.to("accounts"))
}

/// Checks every due account, one after another, in the background.
pub(crate) async fn check_all(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let due: Vec<Value> = data::accounts(&state)
        .await
        .list
        .into_iter()
        .filter(|a| model::can_check(a) && state.dashboard.limits.wait(&model::key(a)).is_zero())
        .collect();
    if due.is_empty() {
        return ctx.done("accounts", "No account is due for a limit check.", false);
    }
    let n = due.len();
    let worker = state.clone();
    tokio::spawn(async move {
        for a in due {
            let _ = super::limits::check(&worker, &a).await;
        }
    });
    ctx.done(
        "accounts",
        format!("Checking limits for {}, one at a time.", plural_s(n as i64, "account")),
        false,
    )
}

// ---- adding an account -------------------------------------------------------------------

fn owner(p: &str) -> String {
    if p == "codex" { "OpenAI".into() } else { model::label(p) }
}

/// The first step: provider and method, or the key form.
pub(crate) async fn add_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let p = Some(ctx.q("provider"))
        .filter(|p| model::SIGN_INS.contains(p))
        .unwrap_or("claude")
        .to_owned();
    let key_form = ctx.q("method") == "key";
    let label = model::label(&p);
    let main = html! {
        div.page.narrow {
            div.head { h1 { "Add an account" } a.btn.quiet href={ (ctx.root) "accounts" } { "Close" } }
            @if key_form {
                form.stack.card.pad method="post" action={ (ctx.root) "add-account/key" } {
                    (csrf(&ctx))
                    input type="hidden" name="provider" value=(p);
                    h2 { "Use a " (label) " API key" }
                    label.field { "Name" input type="text" name="name" required placeholder="For example, Console key"; }
                    label.field { (label) " API key" input type="password" name="key" autocomplete="off" required; }
                    details {
                        summary.small { "Use a different endpoint" }
                        label.field { "Base URL" input type="url" name="url" placeholder="Provider default"; }
                    }
                    div.row {
                        button.btn.primary type="submit" { "Add API key" }
                        a.btn href={ (ctx.root) "add-account?provider=" (p) } { "Back" }
                    }
                }
            } @else {
                form.stack.card.pad method="post" action={ (ctx.root) "add-account" } {
                    (csrf(&ctx))
                    fieldset.plain {
                        legend { "Provider" }
                        div.choices { @for id in model::SIGN_INS { label.choice { input type="radio" name="provider" value=(id) checked[id == p]; (model::label(id)) } } }
                    }
                    fieldset.plain {
                        legend { "How" }
                        div.stack.tight {
                            label.setting { input type="radio" name="method" value="signin" checked; span { "Sign in with a subscription" } small { "You approve on the provider's own page. The proxy keeps the token and renews it; it never sees your password." } }
                            label.setting { input type="radio" name="method" value="key"; span { "Use an API key" } small { "A key from the provider's developer platform, billed per request." } }
                        }
                    }
                    div.row { button.btn.primary type="submit" { "Continue" } }
                }
                form.stack.card.pad method="post" action={ (ctx.root) "add-account/upload" } enctype="multipart/form-data" {
                    (csrf(&ctx))
                    h2 { "Upload credential files instead" }
                    label.field { "Credential files (.json)" input type="file" name="file" accept=".json,application/json" multiple required; }
                    div.row { button.btn type="submit" { "Upload" } }
                }
            }
        }
    };
    html_response(
        StatusCode::OK,
        super::document(
            &ctx,
            "Add an account",
            Nav::Accounts,
            super::activity::badge(&ctx).await,
            main,
        ),
    )
}

/// Starts a sign-in (new, or again for `target`) or moves on to the key form.
pub(crate) async fn add_start(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let target = Some(form.get("target"))
        .filter(|t| !t.is_empty())
        .map(|t| (t.to_owned(), form.get("target_index").to_owned()));
    let list = data::accounts(&state).await.list;
    let p = match &target {
        Some((name, index)) => list
            .iter()
            .find(|a| s(a, "name") == name && (index.is_empty() || s(a, "auth_index") == index))
            .map(model::provider)
            .unwrap_or_default(),
        None => form.get("provider").to_owned(),
    };
    if target.is_none() && !model::SIGN_INS.contains(&p.as_str()) {
        return ctx.done("add-account", "Choose a provider.", true);
    }
    if target.is_none() && form.get("method") == "key" {
        return super::see_other(&format!("{}?provider={p}&method=key", ctx.to("add-account")));
    }
    // The serializer is not Send: it ends before the next await.
    let uri = {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        match &target {
            Some((name, index)) => {
                q.append_pair("name", name);
                if !index.is_empty() {
                    q.append_pair("auth_index", index);
                }
            }
            None => {
                q.append_pair("provider", &p);
            }
        }
        // The server forwards the provider's localhost callback to its own listener when a
        // web UI asks; that needs a known port (with port 0 the address is pasted instead).
        if ["claude", "codex"].contains(&p.as_str()) && state.rt.config().port != 0 {
            q.append_pair("is_webui", "true");
        }
        format!("/v8/management/oauth/auth-url?{}", q.finish())
    };
    let r = data::get(&state, management::oauth::auth_url, &uri).await;
    let v = r.json();
    let sid = s(&v, "state").to_owned();
    let url = s(&v, "url").to_owned();
    if !r.ok() || sid.is_empty() {
        return ctx.done("add-account", format!("No sign-in was started: {}", r.message()), true);
    }
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        cancel(&state, &sid).await;
        return ctx.done("add-account", "The server returned an unsafe sign-in address.", true);
    }
    let login = Login {
        state: sid.clone(),
        provider: p,
        target,
        url,
        user_code: s(&v, "user_code").to_owned(),
        device: s(&v, "flow") == "device",
        expires_at: v
            .get("expires_in")
            .and_then(Value::as_i64)
            .map_or(0, |e| fmt::now_ms() + e * 1000),
        before: list.iter().map(|a| s(a, "name").to_owned()).collect(),
        done: None,
    };
    let id = super::session::random_token()[..32].to_owned();
    ctx.session().state().logins.insert(id.clone(), login);
    super::see_other(&ctx.to(&format!("add-account/{id}")))
}

async fn cancel(state: &Arc<Management>, sid: &str) -> data::Answer {
    let uri = format!("/v8/management/oauth/session?state={}", url_component(sid));
    data::call(
        state,
        management::oauth::cancel,
        Method::DELETE,
        &uri,
        None,
        Body::empty(),
    )
    .await
}

async fn status(state: &Arc<Management>, sid: &str) -> Value {
    let uri = format!("/v8/management/oauth/status?state={}", url_component(sid));
    let r = data::get(state, management::oauth::status, &uri).await;
    if r.ok() {
        r.json()
    } else {
        json!({"status": "unreachable", "error": r.message()})
    }
}

/// After the server confirms: the account the sign-in added or renewed.
async fn finish(state: &Arc<Management>, login: &Login) -> Option<String> {
    let list = data::accounts(state).await.list;
    match &login.target {
        Some((name, index)) => list
            .iter()
            .find(|a| s(a, "name") == name && (index.is_empty() || s(a, "auth_index") == index)),
        None => {
            let fresh: Vec<&Value> = list
                .iter()
                .filter(|a| !login.before.iter().any(|n| n == s(a, "name")) && model::provider(a) == login.provider)
                .collect();
            (fresh.len() == 1).then(|| fresh[0])
        }
    }
    .map(model::key)
}

fn sentence(text: &str) -> String {
    let t = text.trim();
    let mut c = t.chars();
    match c.next() {
        None => String::new(),
        Some(first) => {
            let rest: String = c.collect();
            let end = if t.ends_with(['.', '!', '?']) { "" } else { "." };
            format!("{}{rest}{end}", first.to_uppercase())
        }
    }
}

/// Why a sign-in ended without an account, in the page's words. The server forgets a
/// sign-in that was cancelled (in another tab, say) or that ran out of time.
fn failure(error: &str) -> String {
    match error.trim() {
        "" => "The sign-in did not finish.".into(),
        "unknown or expired state" => "This sign-in was cancelled or expired.".into(),
        e => e.into(),
    }
}

/// One sign-in's page: waiting for approval, done or failed. While waiting it asks the
/// server how the sign-in ended; the script refreshes it every 2 seconds.
pub(crate) async fn login_page(State(state): State<Arc<Management>>, Path(id): Path<String>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(mut login) = ctx.session().state().logins.get(&id).cloned() else {
        return ctx.done("accounts", "That sign-in is no longer open.", true);
    };
    let mut polling_error = String::new();
    if login.done.is_none() {
        let v = status(&state, &login.state).await;
        match s(&v, "status") {
            "wait" => {}
            "unreachable" => polling_error = s(&v, "error").to_owned(),
            "ok" => login.done = Some(LoginEnd::Saved(finish(&state, &login).await)),
            _ => login.done = Some(LoginEnd::Failed(failure(s(&v, "error")))),
        }
        if login.done.is_some()
            && let Some(l) = ctx.session().state().logins.get_mut(&id)
        {
            l.done = login.done.clone();
        }
    }
    let p = login.provider.clone();
    let label = model::label(&p);
    let now = fmt::now_ms();
    let list = data::accounts(&state).await.list;
    let target_name = login
        .target
        .as_ref()
        .and_then(|(name, index)| {
            list.iter()
                .find(|a| s(a, "name") == name && (index.is_empty() || s(a, "auth_index") == index))
        })
        .map(model::account_name);
    let base = format!("{}add-account/{id}", ctx.root);
    let title = match &target_name {
        Some(n) => format!("Sign in again: {n}"),
        None => format!("Add a {label} account"),
    };
    let live = html! {
        div #live .live.stack data-poll=[login.done.is_none().then_some("2000")] data-src={ (base) "?fragment=1" } {
            @match &login.done {
                None => {
                    p.row { span.dot.live.pulse {} strong { "Waiting for you to approve on " (owner(&p)) "'s page" } }
                    @if !polling_error.is_empty() { (notice("bad", html! { (polling_error) " The proxy will check again while this page is open." })) }
                    @if let Some(n) = &target_name { p.small { "Sign in as " strong { (n) } ". A sign-in to any other account is refused and saves nothing." } }
                    @if !login.user_code.is_empty() {
                        div.stack.tight {
                            span.small.muted { "Enter this code on the sign-in page"
                                @if login.expires_at > 0 { @if login.expires_at > now { ". It expires in " (span(login.expires_at - now)) } @else { ". It has expired; start again" } } "." }
                            div.row { span.usercode #user-code { (login.user_code) } (super::activity::copy_button("#user-code", "Copy code")) }
                        }
                    }
                    div.row {
                        a.btn.primary #open-signin href=(login.url) target="_blank" rel="noopener noreferrer" { "Open sign-in page" }
                        span.mono.small.wrap-anywhere #signin-url hidden { (login.url) }
                        (super::activity::copy_button("#signin-url", "Copy link"))
                    }
                    @if login.device {
                        p.small.muted { "No browser on this machine? Open the link on any device." }
                    } @else {
                        details {
                            summary.small { "The browser ended on a page that won't load" }
                            form.stack.tight method="post" action={ (base) "/callback" } {
                                (csrf(&ctx))
                                label.field { "Paste that page's full address" input type="url" name="redirect_url" required placeholder="http://localhost:…/callback?code=…"; }
                                div.row { button.btn.small type="submit" { "Send address" } }
                            }
                        }
                    }
                    div.row {
                        form.inline method="post" action={ (base) "/cancel" } { (csrf(&ctx)) button.btn.quiet #cancel-signin type="submit" { "Cancel sign-in" } }
                        a.btn.quiet #check-again href=(base) { "Check again" }
                    }
                }
                Some(LoginEnd::Saved(account)) => {
                    @let a = account.as_ref().and_then(|k| list.iter().find(|a| &model::key(a) == k));
                    p.row #login-status data-status tabindex="-1" { (dot("ok")) strong { (if login.target.is_some() { "Signed in again".to_owned() } else { format!("{label} account connected") }) @if let Some(a) = a { ": " (model::account_name(a)) } } }
                    @if login.target.is_some() { p.small.muted { "The account's file holds the new sign-in. Its settings are unchanged." } }
                    @if let Some(a) = a.filter(|a| model::can_check(a)) {
                        p.small.muted { "Limits are read only when you ask, at most once every 2 minutes." }
                        (super::action_button(&ctx, &format!("{}accounts/{}/check", ctx.root, url_component(&model::key(a))), html! { "Check its limits" }, "small", &[]))
                    } @else if a.is_some() { p.small.muted { (label) " has no usage endpoint the proxy can read, so this account shows no limits." } }
                    div.row {
                        form.inline method="post" action={ (base) "/close" } { (csrf(&ctx)) button.btn.primary type="submit" { "Done" } }
                        @if login.target.is_none() { a.btn href={ (ctx.root) "add-account" } { "Add another" } }
                    }
                }
                Some(LoginEnd::Failed(why)) => {
                    p.notice.bad #login-status role="alert" data-status tabindex="-1" { (dot("bad")) span { strong { (if login.target.is_some() { "Not signed in." } else { "No account was added." }) } " " (sentence(why)) } }
                    p.small.muted { (match &target_name { Some(n) => format!("{n} is unchanged."), None => "Nothing was saved.".into() }) " Starting again asks " (owner(&p)) " for a new sign-in" (if login.target.is_some() { " for the same account" } else { "" }) "." }
                    div.row {
                        form.inline method="post" action={ (base) "/restart" } { (csrf(&ctx)) button.btn.primary type="submit" { "Start again" } }
                        @if login.target.is_none() { a.btn href={ (ctx.root) "add-account" } { "Choose another way" } }
                        form.inline method="post" action={ (base) "/close" } { (csrf(&ctx)) button.btn.quiet type="submit" { "Close" } }
                    }
                }
            }
        }
    };
    let badge = super::activity::badge(&ctx).await;
    respond(&ctx, &title, Nav::Accounts, badge, live, |live| {
        html! {
            div.page.narrow {
                div.head { h1 { (title) } }
                div.card.pad { (live) }
            }
        }
    })
}

/// Sign-in actions: paste the callback address, cancel, restart or close.
pub(crate) async fn login_act(
    State(state): State<Arc<Management>>,
    Path((id, action)): Path<(String, String)>,
    req: Request,
) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(login) = ctx.session().state().logins.get(&id).cloned() else {
        return ctx.done("accounts", "That sign-in is no longer open.", true);
    };
    let here = format!("add-account/{id}");
    match action.as_str() {
        "callback" => {
            let body = json!({"provider": login.provider, "redirect_url": form.get("redirect_url").trim()});
            let r = data::call_json(
                &state,
                management::oauth::callback_post,
                Method::POST,
                "/v8/management/oauth/callback",
                &body,
            )
            .await;
            // The sign-in page itself says how it went: no message on top of it.
            if r.ok() {
                ctx.done(&here, "", false)
            } else {
                ctx.done(&here, format!("The address was not accepted: {}", r.message()), true)
            }
        }
        "cancel" => {
            let r = cancel(&state, &login.state).await;
            if r.ok() && r.json().get("cancelled").and_then(Value::as_bool) == Some(false) {
                // It ended meanwhile: show how.
                return super::see_other(&ctx.to(&here));
            }
            if !r.ok() {
                return ctx.done(&here, format!("Sign-in was not cancelled: {}", r.message()), true);
            }
            ctx.session().state().logins.remove(&id);
            ctx.done("accounts", "Sign-in cancelled.", false)
        }
        "close" => {
            let opened = match login.done {
                Some(LoginEnd::Saved(Some(k))) => format!("accounts/{}", url_component(&k)),
                None => {
                    cancel(&state, &login.state).await;
                    "accounts".into()
                }
                _ => "accounts".into(),
            };
            ctx.session().state().logins.remove(&id);
            super::see_other(&ctx.to(&opened))
        }
        "restart" => {
            ctx.session().state().logins.remove(&id);
            let mut fields: Vec<(&str, String)> = vec![("provider", login.provider.clone())];
            if let Some((name, index)) = &login.target {
                fields = vec![("target", name.clone()), ("target_index", index.clone())];
            }
            // A new sign-in is a new server session: post again through the start form.
            let main = html! {
                div.page.narrow {
                    div.head { h1 { "Start the sign-in again" } }
                    form.row method="post" action={ (ctx.root) "add-account" } {
                        (csrf(&ctx))
                        @for (k, v) in &fields { input type="hidden" name=(k) value=(v); }
                        input type="hidden" name="method" value="signin";
                        button.btn.primary type="submit" { "Start again" }
                        a.btn.quiet href={ (ctx.root) "accounts" } { "Close" }
                    }
                }
            };
            html_response(
                StatusCode::OK,
                super::document(&ctx, "Sign in", Nav::Accounts, super::activity::badge(&ctx).await, main),
            )
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Adds a provider API key group, as Provider keys does.
pub(crate) async fn add_key(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let p = form.get("provider").to_owned();
    if !model::SIGN_INS.contains(&p.as_str()) {
        return ctx.done("add-account", "Choose a provider.", true);
    }
    let secret = form.get("key").trim().to_owned();
    let name = form.get("name").trim().to_owned();
    if secret.is_empty() || name.is_empty() {
        return ctx.done(
            &format!("add-account?provider={p}&method=key"),
            "Give the key a name and paste the key.",
            true,
        );
    }
    let url = Some(form.get("url").trim())
        .filter(|u| !u.is_empty())
        .unwrap_or(model::provider_endpoint(&p))
        .to_owned();
    let path = format!("api-keys/{p}");
    // The value as it is now: the group is appended to whatever the server holds.
    let current = data::versioned(&state, &path)
        .await
        .ok()
        .and_then(|v| v.0)
        .unwrap_or(json!([]));
    let expected = data::version_of(&path, &current);
    let group = json!({"name": name, "keys": [{"api-key": secret}], "base-url": url});
    let outcome = data::replace(&state, &path, &expected, json!([]), |v| {
        let mut list = v.as_array().cloned().unwrap_or_default();
        list.push(group.clone());
        Ok(Value::Array(list))
    })
    .await;
    if let Some(why) = outcome.failure() {
        return ctx.done(
            &format!("add-account?provider={p}&method=key"),
            format!("Could not confirm the key was added: {why}"),
            true,
        );
    }
    let list = data::accounts(&state).await.list;
    let opened = list
        .iter()
        .find(|a| s(a, "account") == secret && model::provider(a) == p)
        .map(model::key);
    let text = format!("{} API key {name} · {} added.", model::label(&p), fmt::mask(&secret));
    match opened {
        Some(k) => ctx.done(&format!("accounts/{}", url_component(&k)), text, false),
        None => ctx.done("accounts", text, false),
    }
}

/// Uploads credential files through the Management API's upload handler.
pub(crate) async fn upload(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, content_type, body) = match super::auth::begin_multipart(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let r = data::call(
        &state,
        management::auth_files::upload,
        Method::POST,
        "/v8/management/credentials",
        Some(&content_type),
        body,
    )
    .await;
    let v = r.json();
    if !r.ok() {
        return ctx.done("add-account", format!("Upload failed: {}", r.message()), true);
    }
    if let Some(failed) = v.get("failed").and_then(Value::as_array).filter(|f| !f.is_empty()) {
        let names: Vec<String> = failed
            .iter()
            .map(|f| format!("{} ({})", s(f, "name"), s(f, "error")))
            .collect();
        return ctx.done(
            "accounts",
            format!(
                "{} uploaded. Failed: {}",
                v.get("uploaded").and_then(Value::as_i64).unwrap_or(0),
                names.join(", ")
            ),
            true,
        );
    }
    let n = v.get("uploaded").and_then(Value::as_i64).unwrap_or(1);
    ctx.done(
        "accounts",
        if n > 1 {
            format!("{n} files uploaded.")
        } else {
            "Credential file uploaded.".into()
        },
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::failure;

    /// Q17: a sign-in the server no longer knows ended elsewhere, in plain words.
    #[test]
    fn a_forgotten_sign_in_reads_as_cancelled_or_expired() {
        assert_eq!(
            failure("unknown or expired state"),
            "This sign-in was cancelled or expired."
        );
        assert_eq!(failure(""), "The sign-in did not finish.");
        assert_eq!(failure("access denied"), "access denied");
    }
}
