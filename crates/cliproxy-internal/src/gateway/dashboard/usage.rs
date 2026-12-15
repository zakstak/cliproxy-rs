//! Usage: consumption over a period from the history store (`/history/totals`), and the
//! server's twenty ten-minute request buckets per account (`recent_requests`), where an
//! account the server reports no buckets for reads as unknown, never as zero.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use maud::{Html, html};
use serde_json::Value;

use super::auth::begin;
use super::charts::{self, Step};
use super::data;
use super::fmt::{self, compact, num, percent, plural_s};
use super::model::{self, s};
use super::{Nav, notice, respond};
use crate::gateway::management::{self, Management};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

#[derive(Default, Clone)]
struct Totals {
    requests: i64,
    failed: i64,
    input: i64,
    cache_read: i64,
    output: i64,
}

fn totals_of(row: &Value) -> Totals {
    let n = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
    Totals {
        requests: n("requests"),
        failed: n("failed"),
        input: n("input_tokens"),
        cache_read: n("cache_read_tokens"),
        output: n("output_tokens"),
    }
}

fn add(a: &mut Totals, b: &Totals) {
    a.requests += b.requests;
    a.failed += b.failed;
    a.input += b.input;
    a.cache_read += b.cache_read;
    a.output += b.output;
}

async fn totals(state: &Arc<Management>, query: &str) -> Result<Vec<Value>, Box<data::Answer>> {
    let a = data::get(
        state,
        management::history::totals,
        &format!("/v8/management/history/totals?{query}"),
    )
    .await;
    if !a.ok() {
        return Err(Box::new(a));
    }
    Ok(a.json()
        .get("totals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// An account link's id, from the account rather than its row, so focus follows it
/// when the rows reorder.
fn acct_id(key: &str) -> String {
    data::digest_hex(key)[..12].to_owned()
}

/// `text` ending as a sentence.
fn sentence_end(text: &str) -> String {
    let t = text.trim_end();
    if t.ends_with(['.', '!', '?']) {
        t.to_owned()
    } else {
        format!("{t}.")
    }
}

/// The last period totals read for one choice of period, grouping and account.
#[derive(Clone, Debug)]
pub(crate) struct UsageRead {
    key: String,
    start: i64,
    series: Vec<Value>,
    groups: Vec<Value>,
    at: i64,
}

#[derive(Debug)]
enum Read {
    Fresh(UsageRead),
    /// This read failed; the last good one for the same choice, and why.
    Stale(UsageRead, String),
    /// The history store is off.
    Off,
    Failed(String),
}

/// Keeps the last good read per session: a refresh that hits a passing history error
/// shows the last figures for the same choice with the error, rather than none.
fn remember(last: &mut Option<UsageRead>, key: &str, fresh: Result<UsageRead, (bool, String)>) -> Read {
    match fresh {
        Ok(r) => {
            *last = Some(r.clone());
            Read::Fresh(r)
        }
        Err((true, _)) => {
            *last = None;
            Read::Off
        }
        Err((false, why)) => match last.as_ref().filter(|l| l.key == key) {
            Some(l) => Read::Stale(l.clone(), why),
            None => Read::Failed(why),
        },
    }
}

pub(crate) async fn page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let snap = data::accounts(&state).await;
    let (period, name, span, bucket, step) = match ctx.q("period") {
        "7d" => ("7d", "Last 7 days", 7 * DAY, DAY, "day"),
        "30d" => ("30d", "Last 30 days", 30 * DAY, DAY, "day"),
        _ => ("24h", "Last 24 hours", DAY, HOUR, "hour"),
    };
    let group = match ctx.q("group") {
        g @ ("provider" | "model") => g,
        _ => "account",
    };
    let scope = ctx.q("account").to_owned();
    let now = fmt::now_ms();
    let end = (now + bucket - 1) / bucket * bucket;
    let start = end - span;
    let mut q = format!("since={start}&until={end}");
    if !scope.is_empty() {
        q.push_str(&format!("&account={}", model::url_component(&scope)));
    }
    let series = totals(&state, &format!("{q}&bucket={bucket}")).await;
    let groups = totals(&state, &format!("{q}&bucket={span}&group={group}")).await;
    let link = |p: &str, g: &str, a: &str| {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        if p != "24h" {
            s.append_pair("period", p);
        }
        if g != "account" {
            s.append_pair("group", g);
        }
        if !a.is_empty() {
            s.append_pair("account", a);
        }
        let s = s.finish();
        if s.is_empty() {
            ctx.to("usage")
        } else {
            format!("{}?{s}", ctx.to("usage"))
        }
    };
    let key = format!("{period}\u{0}{group}\u{0}{scope}");
    let fresh = match (series, groups) {
        (Ok(series), Ok(groups)) => Ok(UsageRead {
            key: key.clone(),
            start,
            series,
            groups,
            at: now,
        }),
        (Err(a), _) | (_, Err(a)) => Err((a.status == StatusCode::SERVICE_UNAVAILABLE, a.message())),
    };
    let read = remember(&mut ctx.session().state().usage, &key, fresh);
    let figures = |r: &UsageRead, stale: Option<&str>| -> Html {
        let (series, groups, start) = (&r.series, &r.groups, r.start);
        let mut total = Totals::default();
        let mut by_start: BTreeMap<i64, Totals> = BTreeMap::new();
        for r in series {
            let t = totals_of(r);
            add(&mut total, &t);
            add(
                by_start
                    .entry(r.get("start").and_then(Value::as_i64).unwrap_or(0))
                    .or_default(),
                &t,
            );
        }
        let offset = chrono::Local::now().offset().local_minus_utc();
        let label = |t: i64| step_label(t, bucket, offset);
        let steps: Vec<Step> = (0..(span / bucket))
            .map(|i| {
                let t = start + i * bucket;
                let r = by_start.get(&t).cloned().unwrap_or_default();
                Step {
                    label: label(t),
                    value: Some((r.requests - r.failed, r.failed)),
                }
            })
            .collect();
        let mut keyed: BTreeMap<String, Totals> = BTreeMap::new();
        for r in groups {
            add(keyed.entry(s(r, "key").to_owned()).or_default(), &totals_of(r));
        }
        let mut rows: Vec<(String, Totals)> = keyed.into_iter().collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.1.requests));
        html! {
            @if let Some(why) = stale {
                (notice("warn", html! { "Could not read usage just now: " (sentence_end(why)) " The figures below were read at " (fmt::time(r.at, true)) "." }))
            }
            p.muted.small.scope { (name) ", per " (step) (step_note(bucket, chrono::Local::now().offset().local_minus_utc())) ", from the server's history. It survives restarts and is kept for as long as the server's retention allows." }
            div.figures {
                div.figure { span.k { "Requests" } span.v { (compact(total.requests)) } }
                div.figure { span.k { "Failed" } span.v { (compact(total.failed)) } @if total.requests > 0 { span.k { (percent(total.failed, total.requests)) " of requests" } } }
                div.figure { span.k { "Input tokens" } span.v { (compact(total.input)) } @if total.input > 0 { span.k { (percent(total.cache_read, total.input)) " read from cache" } } }
                div.figure { span.k { "Output tokens" } span.v { (compact(total.output)) } }
            }
            section.section {
                h2 { "Requests per " (step) }
                div.card.pad { (charts::bars(&steps, &format!("{} in the {}, {} failed.", plural_s(total.requests, "request"), name.to_lowercase(), num(total.failed)))) }
            }
            section.section {
                div.row.section-head {
                    h2.grow { "By " (group) }
                    div.seg role="group" aria-label="Group by" {
                        @for (g, label) in [("account", "Account"), ("provider", "Provider"), ("model", "Model")] {
                            a href=(link(period, g, &scope)) aria-current=[(group == g).then_some("page")] { (label) }
                        }
                    }
                }
                @if rows.is_empty() { p.empty.muted { "No requests in this period." } } @else {
                    div.card.table-wrap { table {
                        caption.sr { (name) ", by " (group) ", most requests first" }
                        thead { tr {
                            th scope="col" { (match group { "provider" => "Provider", "model" => "Model", _ => "Account" }) }
                            th.num scope="col" { "Requests" } th.num scope="col" { "Failed" } th.num.c-mid scope="col" { "Input" } th.num.c-wide scope="col" { "Cache read" } th.num.c-mid scope="col" { "Output" }
                        } }
                        tbody { @for (key, t) in &rows {
                            tr {
                                td.wrap-anywhere {
                                    @match group {
                                        "provider" => (model::label(key)),
                                        "model" => span.mono { (if key.is_empty() { "unknown" } else { key }) },
                                        _ => {
                                            @match snap.list.iter().find(|a| s(a, "auth_index") == key) {
                                                Some(a) => { a #{ "usage-acct-" (acct_id(key)) } href={ (ctx.root) "activity?account=" (model::url_component(key)) } { (model::account_name(a)) } " " span.faint { (model::label(&model::provider(a))) } },
                                                None => { (if key.is_empty() { "Unknown account".to_owned() } else { format!("Account {key}") }) " " span.faint { "removed or not loaded" } },
                                            }
                                        }
                                    }
                                }
                                td.num { (num(t.requests)) }
                                td.num { @if t.failed > 0 { span.code-status.bad { (num(t.failed)) } } @else { "0" } }
                                td.num.c-mid { (compact(t.input)) }
                                td.num.c-wide { (percent(t.cache_read, t.input)) }
                                td.num.c-mid { (compact(t.output)) }
                            }
                        } }
                    } }
                }
            }
        }
    };
    let history: Html = match read {
        Read::Off => html! {
            div.empty {
                h2 { "The server records no history" }
                p.muted { "Period totals come from the server's history store, which is off (" span.mono { "storage.backend: none" } ") or failed to open. The server log says which." }
            }
        },
        Read::Failed(why) => notice("bad", html! { "Could not read usage: " (why) }),
        Read::Fresh(r) => figures(&r, None),
        Read::Stale(r, why) => figures(&r, Some(&why)),
    };
    let here = link(period, group, &scope);
    let poll = format!("{here}{}fragment=1", if here.contains('?') { '&' } else { '?' });
    let recent = recent_section(&ctx, &snap.list, &scope, &here);
    let live = html! { div #live .live data-poll="60000" data-src=(poll) { (history) (recent) } };
    let badge = super::activity::badge(&ctx).await;
    respond(&ctx, "Usage", Nav::Usage, badge, live, |live| {
        html! {
            div.page {
                div.head {
                    h1 { "Usage" }
                    form.row method="get" action={ (ctx.root) "usage" } data-autosubmit {
                        label { span.sr { "Period" }
                            select name="period" { @for (id, label) in [("24h", "Last 24 hours"), ("7d", "Last 7 days"), ("30d", "Last 30 days")] { option value=(id) selected[period == id] { (label) } } }
                        }
                        label.min-w-0 { span.sr { "Accounts to count" }
                            select name="account" {
                                option value="" { "All accounts" }
                                @for a in &snap.list { @let k = s(a, "auth_index"); option value=(k) selected[k == scope] { (model::label(&model::provider(a))) ": " (model::account_name(a)) } }
                            }
                        }
                        @if group != "account" { input type="hidden" name="group" value=(group); }
                        button.btn type="submit" data-js-hide { "Apply" }
                    }
                }
                (live)
            }
        }
    })
}

/// The last 200 minutes per account, in the server's ten-minute buckets.
fn recent_section(ctx: &super::Ctx, accounts: &[Value], scope: &str, here: &str) -> Html {
    let now = fmt::now_ms();
    let shown: Vec<&Value> = accounts
        .iter()
        .filter(|a| scope.is_empty() || s(a, "auth_index") == scope)
        .collect();
    html! {
        section.section {
            h2 { "Last 200 minutes, per account" }
            p.small.muted.section-lead { "The server's own counters: twenty ten-minute buckets per account, oldest first. An account the server reports no buckets for is unknown, not idle." }
            @if shown.is_empty() { p.empty.muted { "No accounts." } } @else {
                ul.recent {
                    @for a in shown {
                        @let b = model::buckets(a);
                        li {
                            div.recent-name {
                                a #{ "usage-recent-" (acct_id(&model::key(a))) } href={ (ctx.root) "accounts/" (model::url_component(&model::key(a))) } { (model::account_name(a)) }
                                " " span.faint { (model::label(&model::provider(a))) }
                            }
                            @match &b {
                                None => p.small.muted { "Unknown: the server does not report recent requests for this account." },
                                Some(b) => {
                                    @let steps: Vec<Step> = b.total.iter().zip(&b.failed).enumerate().map(|(i, (t, f))| Step {
                                        label: match (b.total.len() - 1 - i) * 10 {
                                            0 => "now".to_owned(),
                                            m => format!("{m} min ago"),
                                        },
                                        value: Some((t - f, *f)),
                                    }).collect();
                                    @let sum: i64 = b.total.iter().sum();
                                    @let failed: i64 = b.failed.iter().sum();
                                    p.small.muted { (plural_s(sum, "request")) @if failed > 0 { ", " span.code-status.bad { (num(failed)) " failed" } } }
                                    (charts::bars(&steps, &format!("{} in 200 minutes, {} failed", plural_s(sum, "request"), num(failed))))
                                }
                            }
                        }
                    }
                }
            }
            p.small.muted.read-at data-status tabindex="-1" { "Read " (fmt::time(now, true)) ", server local time. " a href=(here) { "Refresh" } }
        }
    }
}

/// The store's buckets start on whole multiples of their length since the Unix epoch, so
/// a day is a UTC day and an hour a UTC hour. A day is labelled as the UTC date it is; an
/// hour in local time when the server's offset is whole hours, else in UTC.
fn step_label(t: i64, bucket: i64, offset_secs: i32) -> String {
    let utc = chrono::DateTime::from_timestamp_millis(t).unwrap_or_default();
    if bucket != HOUR {
        return utc.format("%b %-d").to_string();
    }
    if offset_secs % 3600 == 0 {
        (utc + chrono::Duration::seconds(i64::from(offset_secs)))
            .format("%H:%M")
            .to_string()
    } else {
        format!("{} UTC", utc.format("%H:%M"))
    }
}

/// Says when the steps are not the reader's local days or hours.
fn step_note(bucket: i64, offset_secs: i32) -> &'static str {
    match (bucket == HOUR, offset_secs == 0, offset_secs % 3600 == 0) {
        (_, true, _) => "",
        (false, false, _) => " (UTC days)",
        (true, false, false) => " (UTC hours)",
        (true, false, true) => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W9: a passing error keeps the last figures for the same choice, with the error.
    #[test]
    fn a_failed_refresh_keeps_the_last_figures() {
        let read = |key: &str, at| UsageRead {
            key: key.into(),
            start: 0,
            series: vec![serde_json::json!({"requests": 3})],
            groups: vec![],
            at,
        };
        let mut last = None;
        assert!(matches!(remember(&mut last, "24h", Ok(read("24h", 1))), Read::Fresh(_)));
        match remember(&mut last, "24h", Err((false, "database is locked".into()))) {
            Read::Stale(r, why) => {
                assert_eq!((r.at, r.series.len()), (1, 1));
                assert_eq!(why, "database is locked");
            }
            other => panic!("{other:?}"),
        }
        // Other filters have no figures of their own to keep.
        assert!(matches!(
            remember(&mut last, "7d", Err((false, "x".into()))),
            Read::Failed(_)
        ));
        // A store that is off is not a passing error.
        assert!(matches!(
            remember(&mut last, "24h", Err((true, "off".into()))),
            Read::Off
        ));
        assert!(last.is_none());
    }

    #[test]
    fn account_ids_and_messages_are_stable() {
        assert_eq!(acct_id("a1"), acct_id("a1"));
        assert_ne!(acct_id("a1"), acct_id("a2"));
        assert_eq!(sentence_end("database is locked"), "database is locked.");
        assert_eq!(sentence_end("Locked!"), "Locked!");
    }

    #[test]
    fn steps_are_labelled_as_the_store_buckets_them() {
        // 2026-12-15T00:00:00Z, the start of a UTC day bucket.
        let day = 1_797_292_800_000;
        for offset in [-5 * 3600, 0, 9 * 3600, 5 * 3600 + 1800] {
            assert_eq!(step_label(day, DAY, offset), "Dec 15", "{offset}");
        }
        assert_eq!(step_note(DAY, -5 * 3600), " (UTC days)");
        assert_eq!(step_note(DAY, 0), "");
        let hour = day + 8 * HOUR;
        assert_eq!(step_label(hour, HOUR, 3600), "09:00");
        assert_eq!(step_label(hour, HOUR, -5 * 3600), "03:00");
        assert_eq!(step_label(hour, HOUR, 5 * 3600 + 1800), "08:00 UTC");
        assert_eq!(step_note(HOUR, 5 * 3600 + 1800), " (UTC hours)");
        assert_eq!(step_note(HOUR, 3600), "");
    }
}
