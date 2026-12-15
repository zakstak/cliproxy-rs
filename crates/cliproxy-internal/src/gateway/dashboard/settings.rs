//! Settings: the switches the screens depend on, guided editors for provider keys,
//! models and payload rules, every config section and the whole file as reviewed text
//! drafts, and what the server reports about itself.
//!
//! Every write is compare-and-swap: a form carries a digest of the value it showed, the
//! server value is read again with its ETag, and the write is sent with `If-Match` only
//! if the value is still the one shown ([`data::replace`], [`data::save_text`]). Drafts
//! live in the session until written or discarded; a stale draft gets a 412 conflict page
//! that shows what changed and lets the user continue from the newer copy.

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use maud::{Html, html};
use serde_json::{Value, json};

use super::auth::{Ctx, Form, begin};
use super::data;
use super::diff::{self, Draft, Line};
use super::fmt::{self, mask, num, plural_s};
use super::model::{self, s, url_component};
use super::session::{Editor, Phase};
use super::{Nav, csrf, dot, html_response, notice};
use crate::gateway::management::{self, Management};

const SECTIONS: [(&str, &str); 6] = [
    ("", "General"),
    ("keys", "Provider keys"),
    ("models", "Models"),
    ("payload", "Payload rules"),
    ("config", "Configuration"),
    ("system", "System"),
];

const ABOUT: [(&str, &str); 10] = [
    ("server", "Listener and TLS. Some changes need a restart."),
    ("management", "Remote access and the management key."),
    ("access", "Client keys. Easier on Use with tools."),
    ("routing", "Strategy, retries and cooldowns."),
    ("requests", "Outbound proxy, streaming and payload rules."),
    ("api-keys", "Provider API keys. Easier under Provider keys."),
    ("oauth", "Auth directory, aliases and exclusions."),
    ("client", "Per-client tweaks."),
    ("multimedia", "Image and video generation."),
    ("observability", "Logs and usage statistics."),
];

const SWITCHES: [(&str, &str, &str); 2] = [
    (
        "observability/logs/request-log",
        "Save every request and response",
        "Lets Activity open the full request log for any request. Files hold prompts and grow quickly. Off still saves failed requests.",
    ),
    (
        "observability/logs/debug",
        "Debug logging",
        "Adds detail lines, such as which account a request was given.",
    ),
];

pub(crate) async fn page(
    State(state): State<Arc<Management>>,
    section: Option<Path<String>>,
    req: Request,
) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let section = section.map(|Path(s)| s).unwrap_or_default();
    render(&ctx, &section, StatusCode::OK).await
}

async fn render(ctx: &Ctx, section: &str, status: StatusCode) -> Response {
    let state = &ctx.state;
    // `general` names the first section too, as action paths and return paths spell it.
    let section = if section == "general" { "" } else { section };
    let Some((id, name)) = SECTIONS.iter().copied().find(|(id, _)| *id == section) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let config = data::config_value(state).await;
    let drafts: Vec<String> = ctx
        .session()
        .state()
        .editors
        .iter()
        .filter(|(_, e)| e.draft.unsaved())
        .map(|(p, _)| p.clone())
        .collect();
    let body = match &config {
        Err(e) => notice("bad", html! { "Could not read the configuration: " (e) }),
        Ok(config) => match id {
            "keys" => keys(ctx, config).await,
            "models" => models(ctx, config).await,
            "payload" => payload(ctx, config),
            "config" => config_section(ctx, config),
            "system" => system(ctx, config),
            _ => general(ctx, config).await,
        },
    };
    let main = html! {
        div.page {
            div.head { h1 { "Settings" } }
            div.settings-layout {
                nav.subnav aria-label="Settings sections" {
                    @for (sid, label) in SECTIONS {
                        a href={ (ctx.root) "settings" @if !sid.is_empty() { "/" (sid) } } aria-current=[(sid == id).then_some("page")] {
                            (label)
                            @if sid == "config" && !drafts.is_empty() { span.dot.warn aria-hidden="true" {} span.sr { ", " (drafts.len()) " unsaved" } }
                        }
                    }
                }
                div.settings-body {
                    h2.section-title { (name) }
                    @if !drafts.is_empty() && id != "config" {
                        (notice("warn", html! { "Unsaved: " (drafts.join(", ")) ". " a href={ (ctx.root) "settings/config" } { "Review or discard in Configuration" } }))
                    }
                    (body)
                }
            }
        }
    };
    let badge = super::activity::badge(ctx).await;
    html_response(status, super::document(ctx, "Settings", Nav::Settings, badge, main))
}

/// A setting's value as shown, with what an unset one stands for.
fn shown(config: &Value, path: &str, absent: Value) -> Value {
    data::setting(config, path).cloned().unwrap_or(absent)
}

fn version(config: &Value, path: &str, absent: Value) -> String {
    data::version_of(path, &shown(config, path, absent))
}

async fn general(ctx: &Ctx, config: &Value) -> Html {
    let history = data::history_status(&ctx.state).await;
    let retention = data::setting(config, "storage/retention-days")
        .and_then(Value::as_i64)
        .unwrap_or(30);
    let current = model::strategy(data::setting_str(config, "routing/strategy"));
    html! {
        section.group {
            h3 { "History" }
            p.small.muted.prose { "Activity, Usage and the server log read the server's history store: every upstream request and every log line, kept across restarts. It never holds keys or prompts." }
            @match &history {
                None => (notice("bad", html! { "Could not read the history store's state." })),
                Some(h) if !model::b(h, "enabled") => (notice("warn", html! { "Not recording: " span.mono { "storage.backend" } " is " span.mono { "none" } ", or the store failed to open (the server log says which). Changing the backend needs a restart." })),
                Some(h) => p.small { "Recording to " span.mono { (s(h, "backend")) } ". " (num(h.get("written").and_then(Value::as_i64).unwrap_or(0))) " entries written since the server started"
                    @if let Some(d) = h.get("dropped").and_then(Value::as_i64).filter(|d| *d > 0) { ", " (num(d)) " dropped because the store fell behind" } "." },
            }
            form.row.items-end method="post" action={ (ctx.root) "settings/general/retention" } {
                (csrf(ctx))
                input type="hidden" name="version" value=(version(config, "storage/retention-days", Value::Null));
                label.field { "Keep history for (days)" input.narrow type="number" name="days" min="0" step="1" inputmode="numeric" value=(retention); }
                button.btn type="submit" { "Save" }
            }
            p.small.muted { "0 keeps everything. Older entries are deleted hourly. Applies without a restart." }
        }
        section.group {
            h3 { "Logging" }
            @for (path, name, help) in SWITCHES {
                @let on = data::setting(config, path).and_then(Value::as_bool).unwrap_or(false);
                form.setting-row method="post" action={ (ctx.root) "settings/general/switch" } {
                    (csrf(ctx))
                    input type="hidden" name="path" value=(path);
                    input type="hidden" name="version" value=(version(config, path, Value::Null));
                    input type="hidden" name="value" value=(if on { "false" } else { "true" });
                    div.setting {
                        span.state-line { (dot(if on { "ok" } else { "off" })) span { (name) ": " strong { (if on { "on" } else { "off" }) } } }
                        small { (help) }
                    }
                    button.btn.small type="submit" { (if on { "Turn off" } else { "Turn on" }) }
                }
            }
        }
        section.group {
            h3 { label for="strategy" { "Which account takes the next request" } }
            form.row method="post" action={ (ctx.root) "settings/general/strategy" } {
                (csrf(ctx))
                input type="hidden" name="version" value=(version(config, "routing/strategy", Value::Null));
                select #strategy name="strategy" { @for (v, n, _) in model::STRATEGIES { option value=(v) selected[v == current.0] { (n) } } }
                button.btn type="submit" { "Save" }
            }
            p.small.muted.prose { (current.2) }
        }
        section.group {
            h3 #theme-label { "Appearance" }
            form.row method="post" action={ (ctx.root) "theme" } data-theme-form {
                (csrf(ctx))
                div.seg role="radiogroup" aria-labelledby="theme-label" {
                    @for (v, n) in [("dark", "Dark"), ("light", "Light"), ("system", "Match system")] {
                        label.seg-choice { input type="radio" name="theme" value=(v) checked[ctx.theme.name() == v]; span { (n) } }
                    }
                }
                button.btn.small type="submit" data-js-hide { "Apply" }
            }
            p.small.muted { "Kept for this browser. Dark is the default; Match system follows your computer's light or dark setting." }
        }
    }
}

async fn keys(ctx: &Ctx, config: &Value) -> Html {
    let family = Some(ctx.q("provider"))
        .filter(|p| model::SIGN_INS.contains(p))
        .unwrap_or("claude")
        .to_owned();
    let path = format!("api-keys/{family}");
    let groups = data::setting_list(config, &path);
    let ver = data::version_of(&path, &json!(groups));
    let reveal = ctx.q("reveal") == "1";
    let confirm = ctx.q("confirm");
    let target = ctx.q("key");
    let usage = data::get(
        &ctx.state,
        management::observability::api_key_usage,
        "/v8/management/observability/usage/api-keys",
    )
    .await;
    let usage = usage.ok().then(|| usage.json());
    let traffic = |g: &Value, k: &Value| -> Option<i64> {
        let base = k
            .get("base-url")
            .or_else(|| g.get("base-url"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let hit = usage
            .as_ref()?
            .get(&family)?
            .get(format!("{base}|{}", s(k, "api-key").trim()))?;
        Some(
            hit.get("recent_requests")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|b| {
                    b.get("success").and_then(Value::as_i64).unwrap_or(0)
                        + b.get("failed").and_then(Value::as_i64).unwrap_or(0)
                })
                .sum(),
        )
    };
    let link = |extra: &str| format!("{}settings/keys?provider={family}{extra}", ctx.root);
    let group_name = |g: &Value, gi: usize| {
        Some(s(g, "name"))
            .filter(|n| !n.is_empty())
            .map_or(format!("Group {}", gi + 1), str::to_owned)
    };
    let post = |action: &str, fields: &[(&str, String)], label: Html, class: &str| {
        html! {
            form.inline method="post" action={ (ctx.root) "settings/keys/" (action) } {
                (csrf(ctx))
                input type="hidden" name="provider" value=(family);
                input type="hidden" name="version" value=(ver);
                @for (k, v) in fields { input type="hidden" name=(k) value=(v); }
                button type="submit" class={ "btn " (class) } { (label) }
            }
        }
    };
    html! {
        p.small.muted { "API keys from a provider's developer platform, billed per request. Each key is also an account on Accounts, named by its group and shortened key." }
        div.row {
            div.seg role="group" aria-label="Provider" {
                @for f in model::SIGN_INS {
                    @let n = data::setting_list(config, &format!("api-keys/{f}")).len();
                    a href={ (ctx.root) "settings/keys?provider=" (f) } aria-current=[(f == family).then_some("page")] { (model::label(f)) @if n > 0 { " " span.small { (n) } } }
                }
            }
            span.grow {}
            @if !groups.is_empty() { a.btn.small.quiet href=(link(if reveal { "" } else { "&reveal=1" })) { (if reveal { "Hide full keys" } else { "Show full keys" }) } }
        }
        @if usage.is_none() { p.small.muted { "Per-key traffic could not be read." } }
        @if groups.is_empty() { p.muted { "No " (model::label(&family)) " API keys. Add a group below." } } @else {
            ul.cards {
                @for (gi, g) in groups.iter().enumerate() {
                    @let keys = g.get("keys").and_then(Value::as_array).cloned().unwrap_or_default();
                    li.card.pad.stack.tight #{ "group-" (gi) } {
                        div.row {
                            h4.grow.wrap-anywhere { (group_name(g, gi)) }
                            a.btn.small.quiet.danger href={ (link(&format!("&confirm=g:{gi}"))) "#keep" } { "Delete group…" span.sr { " " (group_name(g, gi)) } }
                        }
                        p.small.muted.mono.break-all { (Some(s(g, "base-url")).filter(|u| !u.is_empty()).unwrap_or("Provider default endpoint")) }
                        @if confirm == format!("g:{gi}") {
                            div.notice.warn.small role="group" aria-label={ "Confirm deleting group " (group_name(g, gi)) } {
                                (dot("warn"))
                                div.stack.tight {
                                    span { "Delete " strong { (group_name(g, gi)) } " and its " (plural_s(keys.len() as i64, "key")) " (" (keys.iter().map(|k| mask(s(k, "api-key"))).collect::<Vec<_>>().join(", ")) ")? Requests stop using them at once." }
                                    div.row { a.btn.small.keep #keep href={ (link("")) "#group-" (gi) } autofocus { "Keep it" } (post("remove-group", &[("group", gi.to_string())], html! { "Delete group" }, "small danger")) }
                                }
                            }
                        }
                        ul.pk-keys {
                            @for (ki, k) in keys.iter().enumerate() {
                                @let index = s(k, "auth_index");
                                li class=(if !index.is_empty() && index == target { "target" } else { "" }) #{ "key-" (gi) "-" (ki) } {
                                    span.grow.key-text {
                                        span.mono.break-all { (if reveal { s(k, "api-key").to_owned() } else { mask(s(k, "api-key")) }) }
                                        span.small.muted.block {
                                            @if !index.is_empty() { "ID " (index.chars().take(8).collect::<String>()) " · " }
                                            "weight " (k.get("weight").map(Value::to_string).unwrap_or_else(|| "1".into()))
                                            @if let Some(t) = traffic(g, k) { " · " (plural_s(t, "request")) " in 200 min" }
                                        }
                                    }
                                    @if confirm == format!("k:{gi}:{ki}") {
                                        div.stack.tight.basis-full role="group" aria-label={ "Remove " (mask(s(k, "api-key"))) } {
                                            p.small.wrap-anywhere { "Remove " span.mono { (mask(s(k, "api-key"))) } " from " (group_name(g, gi)) "?" @if keys.len() == 1 { " It is the group's only key." } }
                                            div.row { a.btn.small.keep #keep href={ (link("")) "#key-" (gi) "-" (ki) } autofocus { "Keep it" } (post("remove-key", &[("group", gi.to_string()), ("key", ki.to_string())], html! { "Remove " (mask(s(k, "api-key"))) }, "small danger")) }
                                        }
                                    } @else {
                                        @if !index.is_empty() { a.btn.small.quiet href={ (ctx.root) "accounts/" (url_component(index)) } { "Account" } }
                                        a.btn.small.quiet.danger href={ (link(&format!("&confirm=k:{gi}:{ki}"))) "#keep" } { "Remove…" span.sr { " " (mask(s(k, "api-key"))) } }
                                    }
                                }
                            }
                        }
                        form.form-row method="post" action={ (ctx.root) "settings/keys/add-key" } {
                            (csrf(ctx))
                            input type="hidden" name="provider" value=(family);
                            input type="hidden" name="version" value=(ver);
                            input type="hidden" name="group" value=(gi);
                            label.field { "API key" input type="password" name="key" autocomplete="off" required; }
                            label.field.narrow { "Weight" input type="text" name="weight" inputmode="numeric" placeholder="1"; }
                            button.btn.small type="submit" { "Add a key to this group" }
                        }
                    }
                }
            }
        }
        form.card.pad.stack.tight method="post" action={ (ctx.root) "settings/keys/add-group" } {
            (csrf(ctx))
            input type="hidden" name="provider" value=(family);
            input type="hidden" name="version" value=(ver);
            h4 { "Add a " (model::label(&family)) " group" }
            div.three {
                label.field { "Group name" input type="text" name="name" required placeholder="For example, Console key"; }
                label.field { "Base URL" input type="url" name="url" placeholder="Provider default"; }
                label.field { "API key" input type="password" name="key" autocomplete="off" required; }
            }
            div { button.btn.small.primary type="submit" { "Add group" } }
        }
    }
}

async fn models(ctx: &Ctx, config: &Value) -> Html {
    let channel = Some(ctx.q("channel"))
        .filter(|p| model::SIGN_INS.contains(p))
        .unwrap_or("claude")
        .to_owned();
    let alias_path = format!("oauth/model-alias/{channel}");
    let excluded_path = format!("oauth/excluded-models/{channel}");
    let aliases = data::setting_list(config, &alias_path);
    let excluded = data::setting_list(config, &excluded_path);
    let alias_ver = data::version_of(&alias_path, &json!(aliases));
    let excluded_ver = data::version_of(&excluded_path, &json!(excluded));
    let removing = ctx.q("remove");
    let uri = format!("/v8/management/routing/model-definitions/{}", url_component(&channel));
    let catalog = data::routed(
        &ctx.state,
        "/v8/management/routing/model-definitions/{channel}",
        axum::routing::get(management::auth_files::model_definitions),
        &uri,
    )
    .await;
    let catalog: Result<Vec<Value>, String> = if catalog.ok() {
        Ok(catalog
            .json()
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    } else {
        Err(catalog.message())
    };
    let k = |n: i64| {
        if n >= 1_000_000 {
            format!("{}M", n as f64 / 1e6)
        } else if n >= 1000 {
            format!("{}k", (n as f64 / 1000.0).round())
        } else if n > 0 {
            n.to_string()
        } else {
            "—".into()
        }
    };
    let hidden = |ver: &str| html! { (csrf(ctx)) input type="hidden" name="channel" value=(channel); input type="hidden" name="version" value=(ver); };
    html! {
        div.seg role="group" aria-label="Channel" {
            @for c in model::SIGN_INS { a href={ (ctx.root) "settings/models?channel=" (c) } aria-current=[(c == channel).then_some("page")] { (model::label(c)) } }
        }
        section.group {
            h3 { "Aliases" }
            p.small.muted { "Tools ask for the alias; the provider receives the model." }
            @if aliases.is_empty() { p.small.muted { "No aliases for " (model::label(&channel)) ". Tools use the provider's model names." } } @else {
                ul.lines {
                    @for (i, a) in aliases.iter().enumerate() {
                        li {
                            span.mono.grow { (s(a, "alias")) " → " (s(a, "name")) }
                            @if model::b(a, "fork") { span.small.muted { "keeps the original name too" } }
                            @if removing == i.to_string() {
                                div.stack.tight.basis-full role="group" {
                                    p.small { "Remove the alias " span.mono { (s(a, "alias")) } "? Tools that ask for " (s(a, "alias")) " stop getting " (s(a, "name")) "." }
                                    form.row method="post" action={ (ctx.root) "settings/models/remove-alias" } {
                                        (hidden(&alias_ver)) input type="hidden" name="index" value=(i);
                                        a.btn.small.keep #keep href={ (ctx.root) "settings/models?channel=" (channel) } autofocus { "Keep it" }
                                        button.btn.small.danger type="submit" { "Remove " (s(a, "alias")) }
                                    }
                                }
                            } @else {
                                a.btn.small.quiet.danger href={ (ctx.root) "settings/models?channel=" (channel) "&remove=" (i) "#keep" } { "Remove…" span.sr { " alias " (s(a, "alias")) } }
                            }
                        }
                    }
                }
            }
            form.form-row method="post" action={ (ctx.root) "settings/models/add-alias" } {
                (hidden(&alias_ver))
                label.field { "Model" input type="text" name="name" list="defs" required; }
                label.field { "Alias" input type="text" name="alias" required; }
                label.check.small { input type="checkbox" name="fork" value="1"; "Keep the original name too" }
                button.btn.small type="submit" { "Add alias" }
            }
        }
        section.group {
            h3 { "Excluded models" }
            p.small.muted { "Hidden from model lists and refused. Wildcards such as *-preview work." }
            @if excluded.is_empty() { p.small.muted { "Every " (model::label(&channel)) " model is available." } } @else {
                ul.lines {
                    @for (i, m) in excluded.iter().enumerate() {
                        li {
                            span.mono.grow { (m.as_str().unwrap_or_default()) }
                            form.inline method="post" action={ (ctx.root) "settings/models/allow" } {
                                (hidden(&excluded_ver)) input type="hidden" name="index" value=(i);
                                button.btn.small.quiet type="submit" { "Allow again" span.sr { " " (m.as_str().unwrap_or_default()) } }
                            }
                        }
                    }
                }
            }
            form.form-row method="post" action={ (ctx.root) "settings/models/exclude" } {
                (hidden(&excluded_ver))
                label.field { "Model or pattern" input type="text" name="pattern" required placeholder="*-preview"; }
                button.btn.small type="submit" { "Exclude" }
            }
        }
        section.group {
            h3 { "Catalog" @if let Ok(c) = &catalog { " " span.small.muted { (c.len()) " models" } } }
            @match &catalog {
                Err(e) => (notice("bad", html! { "Could not read the catalog: " (e) })),
                Ok(c) if c.is_empty() => p.small.muted { "The server has no static model definitions for " (model::label(&channel)) "." },
                Ok(c) => {
                    div.table-wrap.card { table {
                        thead { tr { th scope="col" { "Model" } th scope="col" { "Name" } th.num scope="col" { "Context" } th.num scope="col" { "Output" } } }
                        tbody { @for m in c { tr {
                            td.mono { (s(m, "id")) } td { (s(m, "display_name")) }
                            td.num { (k(m.get("context_length").and_then(Value::as_i64).unwrap_or(0))) }
                            td.num { (k(m.get("max_completion_tokens").and_then(Value::as_i64).unwrap_or(0))) }
                        } } }
                    } }
                    datalist #defs { @for m in c { option value=(s(m, "id")) {} } }
                }
            }
        }
    }
}

const RULE_KINDS: [(&str, &str); 5] = [
    ("default", "Set a value the request lacks."),
    ("default-raw", "Default, with raw JSON values."),
    ("override", "Always set the value."),
    ("override-raw", "Override, with raw JSON values."),
    ("filter", "Remove paths from the request."),
];

fn rule_name(rule: &Value) -> String {
    let names: Vec<String> = rule
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| {
            let p = s(m, "protocol");
            if p.is_empty() {
                s(m, "name").to_owned()
            } else {
                format!("{} ({p})", s(m, "name"))
            }
        })
        .collect();
    if names.is_empty() {
        "every model".into()
    } else {
        names.join(", ")
    }
}

fn payload(ctx: &Ctx, config: &Value) -> Html {
    let kind = Some(ctx.q("kind"))
        .filter(|k| RULE_KINDS.iter().any(|r| r.0 == *k))
        .unwrap_or("default")
        .to_owned();
    let path = format!("requests/payload/{kind}");
    let rules = data::setting_list(config, &path);
    let ver = data::version_of(&path, &json!(rules));
    let removing = ctx.q("remove");
    let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    html! {
        div.seg.wrap role="group" aria-label="Rule type" {
            @for (k, _) in RULE_KINDS {
                @let n = data::setting_list(config, &format!("requests/payload/{k}")).len();
                a href={ (ctx.root) "settings/payload?kind=" (k) } aria-current=[(k == kind).then_some("page")] { (k) @if n > 0 { " " span.small { (n) } } }
            }
        }
        p.small.muted { (RULE_KINDS.iter().find(|r| r.0 == kind).map(|r| r.1).unwrap_or_default()) " Rules match on model and protocol. Codex requests are never rewritten." }
        @if rules.is_empty() { p.small.muted { "No " (kind) " rules." } } @else {
            ul.lines {
                @for (i, rule) in rules.iter().enumerate() {
                    li.rule {
                        div.grow.stack.tight {
                            span.small { (rule_name(rule)) }
                            pre.code { (serde_json::to_string_pretty(rule.get("params").unwrap_or(&Value::Null)).unwrap_or_default()) }
                        }
                        @if removing == i.to_string() {
                            div.stack.tight.basis-full role="group" {
                                p.small { "Remove the " (kind) " rule for " (rule_name(rule)) "? Matching requests are sent without it from the next request." }
                                form.row method="post" action={ (ctx.root) "settings/payload/remove-rule" } {
                                    (csrf(ctx)) input type="hidden" name="kind" value=(kind); input type="hidden" name="version" value=(ver); input type="hidden" name="index" value=(i);
                                    a.btn.small.keep #keep href={ (ctx.root) "settings/payload?kind=" (kind) } autofocus { "Keep it" }
                                    button.btn.small.danger type="submit" { "Remove rule" }
                                }
                            }
                        } @else {
                            a.btn.small.quiet.danger href={ (ctx.root) "settings/payload?kind=" (kind) "&remove=" (i) "#keep" } { "Remove…" span.sr { " the " (kind) " rule for " (rule_name(rule)) } }
                        }
                    }
                }
            }
        }
        form.group method="post" action={ (ctx.root) "settings/payload/add-rule" } novalidate {
            (csrf(ctx)) input type="hidden" name="kind" value=(kind); input type="hidden" name="version" value=(ver);
            h3 { "Add " (article) " " (kind) " rule" }
            div.form-row {
                label.field { "Model pattern" input type="text" name="model" required value="*"; }
                label.field { "Protocol" select name="protocol" { option value="" { "Any" } option { "openai" } option { "claude" } } }
            }
            label.field {
                (if kind == "filter" { "Paths, as a JSON list" } else { "Values, as a JSON object of path → value" })
                textarea name="params" rows="5" spellcheck="false" { (if kind == "filter" { "[\n  \"metadata\"\n]" } else { "{\n  \"temperature\": 0.7\n}" }) }
            }
            div.row { button.btn.small.primary type="submit" { "Add rule" } }
        }
    }
}

fn system(ctx: &Ctx, config: &Value) -> Html {
    let running = crate::gateway::management::VERSION;
    let update = ctx.session().state().update.take();
    let v = data::setting(config, "config-version")
        .map(|v| format!("v{v}"))
        .unwrap_or_else(|| "Legacy (migrated on save)".into());
    let facts = [
        ("Server", running.to_owned()),
        ("Management API", "/v8/management".to_owned()),
        ("Config layout", v),
        (
            "Routing strategy",
            Some(data::setting_str(config, "routing/strategy"))
                .filter(|s| !s.is_empty())
                .unwrap_or("Server default")
                .to_owned(),
        ),
        (
            "Auth directory",
            Some(data::setting_str(config, "oauth/auth-dir"))
                .filter(|s| !s.is_empty())
                .unwrap_or("Server default")
                .to_owned(),
        ),
        (
            "Remote management",
            if data::setting(config, "management/allow-remote")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "Allowed".into()
            } else {
                "Local only, unless MANAGEMENT_PASSWORD is set".into()
            },
        ),
        ("Dashboard", "Built into the server; no browser build".to_owned()),
    ];
    let plain = running.trim_start_matches("cliproxy-rs-");
    html! {
        section.group {
            dl.facts { @for (k, v) in &facts { dt { (k) } dd class=[(matches!(*k, "Management API" | "Auth directory")).then_some("mono")] { (v) } } }
            p.small.muted { "The management API does not report process uptime, CPU or memory, so they are not shown." }
        }
        section.group {
            h3 { "Updates" }
            div.row {
                form.inline method="post" action={ (ctx.root) "settings/system/check-update" } { (csrf(ctx)) button.btn.small type="submit" { (if matches!(update, Some(Err(_))) { "Check again" } else { "Check for a newer version" }) } }
                span.small role="status" {
                    @match &update {
                        Some(Ok(latest)) => { @if latest.trim_start_matches('v') == plain { "This is the latest version." } @else { (latest) " is available. This server runs " (plain) "." } }
                        Some(Err(why)) => span.code-status.bad { "Could not check: " (why) },
                        None => span.muted { "Nothing is checked automatically. The server asks GitHub, without credentials, when you click." },
                    }
                }
            }
        }
    }
}

fn editor_id(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Lines of a diff with numbers, in hunks with context.
fn diff_markup(before: &str, after: &str, label: &str) -> Html {
    let d = diff::diff_lines(&diff::lines(before), &diff::lines(after));
    let hunks = diff::hunks(&d, 3);
    html! {
        div.code.diff role="group" aria-label=(label) {
            @if hunks.is_empty() { div.hunk-head { "No lines changed" } }
            @for h in &hunks {
                div.hunk-head { "Line " (h.from_line) " → " (h.to_line) }
                @for l in &h.lines {
                    @match l {
                        Line::Same { a, .. } => div { span.ln aria-hidden="true" { (a + 1) } span.mark aria-hidden="true" { " " } (if l.text().is_empty() { " " } else { l.text() }) },
                        Line::Removed { a, .. } => div.removed { span.ln aria-hidden="true" { (a + 1) } span.mark aria-hidden="true" { "−" } span.sr { "Removed: " } (if l.text().is_empty() { " " } else { l.text() }) },
                        Line::Added { b, .. } => div.added { span.ln aria-hidden="true" { (b + 1) } span.mark aria-hidden="true" { "+" } span.sr { "Added: " } (if l.text().is_empty() { " " } else { l.text() }) },
                    }
                }
            }
        }
    }
}

fn version_word(n: usize) -> String {
    if n == 1 {
        "earlier version".into()
    } else {
        format!("{n} earlier versions")
    }
}

fn editor(ctx: &Ctx, path: &str, title: &str, help: &str, yaml: bool, ed: Option<&Editor>) -> Html {
    let id = editor_id(path);
    let action = |a: &str| format!("{}settings/config/{a}", ctx.root);
    let hidden = html! { (csrf(ctx)) input type="hidden" name="path" value=(path); };
    let discard = ctx.q("discard") == path;
    // `<section>:<n>`: one section's version, not every section's version n.
    let removing = ctx
        .q("remove-version")
        .strip_prefix(&format!("{path}:"))
        .unwrap_or_default();
    html! {
        div.editor.stack.tight #{ "ed-" (id) } role="group" aria-labelledby={ (id) "-title" } {
            div.row {
                h3.grow #{ (id) "-title" } { span.mono { (title) }
                    @if let Some(e) = ed.filter(|e| e.draft.unsaved()) { span.draft-tag.small { " unsaved draft" @if !e.draft.versions.is_empty() { ", " (version_word(e.draft.versions.len())) } } } }
                @if ed.is_none() {
                    @if yaml { a.btn.small.quiet href={ (ctx.root) "settings/config.yaml" } download="config.yaml" { "Download" } }
                    form.inline method="post" action=(action("open")) { (hidden) button.btn.small type="submit" { "Edit" span.sr { " " (title) } } }
                }
            }
            @if !help.is_empty() { p.small.muted { (help) } }
            @if let Some(e) = ed {
                @let d = &e.draft;
                @match &e.phase {
                    Phase::Conflict { latest, at } => {
                        div.notice.warn.small role="alert" #{ (id) "-conflict" } {
                            (dot("warn"))
                            div.stack.tight.min-w-0 {
                                span { strong { (title) " changed on the server since you started editing." } " Nothing was written, and your draft is kept." }
                                span { "What changed on the server, read at " (fmt::time(*at, true)) ":" }
                                (diff_markup(&d.shown(&d.base), &d.shown(latest), &format!("Changes on the server to {title}")))
                                span { "Continuing keeps your current text as version " (d.applied_version + 1) " and starts again from the server's copy, with each of your changes that does not touch the server's already applied. Changes that do touch them are listed for you to redo." }
                                // Not while the discard is being confirmed: the editor form,
                                // which owns Continue, is not shown then.
                                @if !discard {
                                    div.row {
                                        // The editor form's own button, so text typed since the
                                        // conflict appeared goes with it.
                                        button.btn.small.primary type="submit" form={ (id) "-form" } formaction=(action("continue")) autofocus { "Continue from the server's copy" }
                                        a.btn.small.quiet.danger href={ (ctx.root) "settings/config?discard=" (url_component(path)) "#keep" } { "Discard my draft…" }
                                    }
                                }
                            }
                        }
                    }
                    Phase::Failed(why) => {
                        (notice("bad", html! { (title) " was not saved: " (why) " Your draft is kept." }))
                    }
                    _ => {}
                }
                @if let Some(text) = &e.recovered {
                    div.notice.warn.small role="alert" #{ (id) "-stale" } {
                        (dot("warn"))
                        div.stack.tight.min-w-0 {
                            span { strong { "Your draft of " (title) " changed in another tab after this page was shown." } " Nothing from this page was saved. Below it is the draft as it is now (the server's copy if that tab wrote, closed or discarded it); the text you sent is here, to copy what you need into it." }
                            label.field for={ (id) "-recovered" } { "The text you sent" }
                            textarea #{ (id) "-recovered" } readonly rows="8" spellcheck="false" autofocus { "\n" (text) }
                            div.row {
                                (super::activity::copy_button(&format!("#{id}-recovered"), "Copy the text you sent"))
                                form.inline method="post" action=(action("dismiss")) { (hidden) button.btn.small.quiet type="submit" { "Done with it" } }
                            }
                        }
                    }
                }
                @if discard {
                    div.notice.warn.small role="group" aria-label="Discard changes" {
                        (dot("warn"))
                        div.stack.tight {
                            span { "Discard your draft of " span.mono { (title) } @if !d.versions.is_empty() { ", including your " (version_word(d.versions.len())) } "? None of it was written to the server." }
                            div.row {
                                a.btn.small.primary #keep href={ (ctx.root) "settings/config#ed-" (id) } autofocus { "Keep editing" }
                                form.inline method="post" action=(action("discard")) { (hidden) input type="hidden" name="revision" value=(d.revision()); button.btn.small.danger type="submit" { "Discard" @if !d.versions.is_empty() { " all" } } }
                            }
                        }
                    }
                } @else if matches!(e.phase, Phase::Review) {
                    @if !e.invalid.is_empty() { (notice("warn", html! { (e.invalid) })) }
                    @let text = diff::diff_lines(&diff::lines(&d.shown(&d.base)), &diff::lines(&d.shown(&d.text)));
                    p.small #{ (id) "-review" } { strong { "Your changes to " (title) ":" } " " (diff::describe(&text).to_lowercase()) "."
                        (if yaml { " The server checks the YAML before saving and may tidy its layout." } else { " Shown as indented JSON; the value written is the JSON you typed." }) }
                    (diff_markup(&d.shown(&d.base), &d.shown(&d.text), &format!("Your changes to {title}")))
                    @if !d.versions.is_empty() {
                        (notice("warn", html! { "Writing also discards your " (version_word(d.versions.len())) " of this draft." @if !d.unapplied.is_empty() { " " (plural_s(d.unapplied.len() as i64, "change")) " from them were never applied." } }))
                    }
                    div.row {
                        form.inline method="post" action=(action("write")) { (hidden) input type="hidden" name="reviewed" value=(d.revision()); button.btn.small.primary type="submit" { (if d.versions.is_empty() { "Write these changes".to_owned() } else { format!("Write, and discard {}", version_word(d.versions.len())) }) } }
                        form.inline method="post" action=(action("back")) { (hidden) button.btn.small type="submit" { "Keep editing" } }
                    }
                } @else {
                    @if !d.versions.is_empty() {
                        div.notice.live.small role="status" {
                            (dot("live"))
                            div.stack.tight.min-w-0 {
                                span { "When you last continued from the server's copy, " (d.applied) " " (if d.applied == 1 { "change" } else { "changes" }) " from version " (d.applied_version) " " (if d.applied == 1 { "was" } else { "were" }) " applied automatically. "
                                    @if d.unapplied.is_empty() { "No changes remain marked as needing attention." } @else { (plural_s(d.unapplied.len() as i64, "change")) " could not be applied. Each stays listed until you mark it as handled or remove its version." }
                                    " Marking a change as handled or removing its version does not add it to the text. Check the text before writing." }
                                @for (i, u) in d.unapplied.iter().enumerate() {
                                    div.stack.tight {
                                        span.small { strong { "Not applied, from version " (u.version) ":" } " near line " (u.conflict.line) " of the text as it was then, where the server also changed lines, you had:" }
                                        div.code.diff {
                                            @for t in &u.conflict.mine.removed { div.removed { span.ln {} span.mark aria-hidden="true" { "−" } span.sr { "Your change removes: " } (t) } }
                                            @for t in &u.conflict.mine.lines { div.added { span.ln {} span.mark aria-hidden="true" { "+" } span.sr { "Your change adds: " } (t) } }
                                        }
                                        form.inline method="post" action=(action("handled")) { (hidden) input type="hidden" name="index" value=(i); button.btn.small.quiet type="submit" { "Mark as handled" } }
                                    }
                                }
                            }
                        }
                        section.stack.tight aria-label="Earlier versions" {
                            h4.small { "Your earlier versions, kept until you remove them or write" }
                            @for v in &d.versions {
                                details.version open[removing == v.n.to_string()] {
                                    @let vd = diff::diff_lines(&diff::lines(&d.shown(&v.base)), &diff::lines(&d.shown(&v.text)));
                                    summary.small { "Version " (v.n) ", kept at " (fmt::time(v.kept_at, false)) ": " (diff::describe(&vd).to_lowercase()) }
                                    div.stack.tight {
                                        (diff_markup(&d.shown(&v.base), &d.shown(&v.text), &format!("Your changes in version {}", v.n)))
                                        details.draft-text {
                                            summary.small { "Full text of version " (v.n) }
                                            pre.code #{ (id) "-v" (v.n) } { (v.text) }
                                        }
                                        @if removing == v.n.to_string() {
                                            div.row role="group" {
                                                span.small { "Remove version " (v.n) "? It was never written to the server." }
                                                a.btn.small.keep-target #{ "keep-" (id) } href={ (ctx.root) "settings/config#ed-" (id) } autofocus { "Keep it" }
                                                form.inline method="post" action=(action("drop-version")) { (hidden) input type="hidden" name="n" value=(v.n); button.btn.small.danger type="submit" { "Remove version " (v.n) } }
                                            }
                                        } @else {
                                            div.row {
                                                (super::activity::copy_button(&format!("#{id}-v{}", v.n), &format!("Copy version {}", v.n)))
                                                a.btn.small.quiet.danger href={ (ctx.root) "settings/config?remove-version=" (url_component(&format!("{path}:{}", v.n))) "#keep-" (id) } { "Remove…" span.sr { " version " (v.n) } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    form.stack.tight #{ (id) "-form" } method="post" action=(action("review")) data-draft {
                        (hidden)
                        input type="hidden" name="revision" value=(d.revision());
                        label.field for={ (id) "-text" } { (if d.versions.is_empty() { format!("{title}, {}", if yaml { "YAML" } else { "JSON" }) } else { "Text to write".into() }) }
                        textarea #{ (id) "-text" } name="text" rows=(if yaml { "18" } else { "10" }) spellcheck="false" aria-invalid=[(!e.invalid.is_empty()).then_some("true")] {
                            // A browser drops one newline right after the tag: this one, so a
                            // leading blank line in the text survives.
                            "\n" (d.text)
                        }
                        @if !e.invalid.is_empty() { p.small.code-status.bad role="alert" { (e.invalid) } }
                        p.small.muted { (if yaml { "This file holds client keys and provider API keys in full." } else { "The section as JSON. Leave out a key to use the server's default." }) }
                        @if matches!(e.phase, Phase::Conflict { .. }) {
                            p.small.muted { "To review and write this text, first continue from the server's copy, above." }
                            div.row { button.btn.small type="submit" formaction=(action("stash")) { "Keep this text in the draft" } }
                        } @else {
                            div.row {
                                button.btn.small.primary type="submit" { "Review changes" }
                                button.btn.small type="submit" formaction=(action("stash")) { "Keep as draft" }
                                @if d.unsaved() { a.btn.small.quiet href={ (ctx.root) "settings/config?discard=" (url_component(path)) "#keep" } { "Discard draft…" } }
                                @else { button.btn.small.quiet type="submit" formaction=(action("close")) data-close-draft { "Close" } }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn config_section(ctx: &Ctx, config: &Value) -> Html {
    let editors = ctx.session().state().editors.clone();
    let mut sections: Vec<String> = ABOUT.iter().map(|(k, _)| (*k).to_owned()).collect();
    for k in config.as_object().into_iter().flat_map(|m| m.keys()) {
        if !sections.contains(k) && k != "config-version" && k != "port" {
            sections.push(k.clone());
        }
    }
    let unsaved: Vec<&String> = editors
        .iter()
        .filter(|(_, e)| e.draft.unsaved())
        .map(|(p, _)| p)
        .collect();
    html! {
        @if !unsaved.is_empty() {
            p.notice.warn.small role="status" { (dot("warn")) span { (plural_s(unsaved.len() as i64, "unsaved draft")) ": " (unsaved.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")) ". Nothing is written until you review and write it." } }
        }
        p.small.muted { "A write goes through only if the server copy is still the one you started from: the server checks the file's version as it saves, so another person's change is never overwritten." }
        section.group { (editor(ctx, "config.yaml", "config.yaml", "The whole file. Everything below is a part of it.", true, editors.get("config.yaml"))) }
        section.group {
            h3 { "Sections" }
            p.small.muted { "Shows what is saved in the file, not the server's defaults for what is left out." }
            ul.grid {
                @for k in &sections {
                    @let v = config.get(k.as_str());
                    @let about = ABOUT.iter().find(|a| a.0 == k).map(|a| a.1).unwrap_or("Saved section.");
                    @let set = match v { None | Some(Value::Null) => "Not set: server defaults.".to_owned(), Some(Value::Object(m)) => format!("{} set.", m.len()), _ => String::new() };
                    li.border-top { (editor(ctx, k, k, &format!("{about} {set}"), false, editors.get(k.as_str()))) }
                }
            }
        }
    }
}

/// `GET /settings/config.yaml`: the file as the Management API reads it.
pub(crate) async fn download_yaml(State(state): State<Arc<Management>>, req: Request) -> Response {
    if let Err(r) = begin(&state, req).await {
        return *r;
    }
    let a = data::config_get(&state, "config.yaml").await;
    if !a.ok() {
        return (a.status, a.message()).into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/yaml; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"config.yaml\""),
        ],
        a.body,
    )
        .into_response()
}

/// Every settings form.
pub(crate) async fn act(
    State(state): State<Arc<Management>>,
    Path((section, action)): Path<(String, String)>,
    req: Request,
) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match section.as_str() {
        "general" => general_act(&ctx, &action, &form).await,
        "keys" => keys_act(&ctx, &action, &form).await,
        "models" => models_act(&ctx, &action, &form).await,
        "payload" => payload_act(&ctx, &action, &form).await,
        "config" => config_act(&ctx, &action, &form).await,
        "system" if action == "check-update" => {
            let r = data::get(
                &state,
                management::observability::latest_version,
                "/v8/management/server/latest-version",
            )
            .await;
            ctx.session().state().update = Some(if r.ok() {
                Ok(s(&r.json(), "latest-version").to_owned())
            } else {
                Err(r.message())
            });
            super::see_other(&ctx.to("settings/system"))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn written(ctx: &Ctx, back: &str, outcome: data::Outcome, done: &str, what: &str) -> Response {
    match outcome {
        data::Outcome::Already => ctx.done(
            back,
            format!("{done} The server already had it, so nothing more was written."),
            false,
        ),
        data::Outcome::Written => ctx.done(back, done, false),
        failed => ctx.done(
            back,
            format!("{what} failed: {}", failed.failure().unwrap_or_default()),
            true,
        ),
    }
}

async fn general_act(ctx: &Ctx, action: &str, form: &Form) -> Response {
    let state = &ctx.state;
    let version = form.get("version");
    match action {
        "retention" => {
            let Ok(days) = form
                .get("days")
                .trim()
                .parse::<i64>()
                .map_err(drop)
                .and_then(|d| if d >= 0 { Ok(d) } else { Err(()) })
            else {
                return ctx.done(
                    "settings",
                    "History retention is a whole number of days, 0 or more.",
                    true,
                );
            };
            let o = data::replace(state, "storage/retention-days", version, Value::Null, |_| {
                Ok(json!(days))
            })
            .await;
            written(
                ctx,
                "settings",
                o,
                "History retention: saved.",
                "Changing history retention",
            )
        }
        "switch" => {
            let path = form.get("path");
            let Some((_, name, _)) = SWITCHES.iter().find(|s| s.0 == path) else {
                return ctx.done("settings", "Unknown setting.", true);
            };
            let on = form.get("value") == "true";
            let o = data::replace(state, path, version, Value::Null, |_| Ok(json!(on))).await;
            written(
                ctx,
                "settings",
                o,
                &format!("{name}: {}.", if on { "turned on" } else { "turned off" }),
                &format!("{name}: turning {}", if on { "on" } else { "off" }),
            )
        }
        "strategy" => {
            let v = form.get("strategy");
            if !model::STRATEGIES.iter().any(|s| s.0 == v) {
                return ctx.done("settings", "Unknown strategy.", true);
            }
            let v = v.to_owned();
            let o = data::replace(state, "routing/strategy", version, Value::Null, |_| Ok(json!(v))).await;
            written(
                ctx,
                "settings",
                o,
                "Routing strategy: saved.",
                "Changing the routing strategy",
            )
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn index(form: &Form, name: &str) -> Option<usize> {
    form.get(name).parse().ok()
}

async fn keys_act(ctx: &Ctx, action: &str, form: &Form) -> Response {
    let family = form.get("provider").to_owned();
    if !model::SIGN_INS.contains(&family.as_str()) {
        return ctx.done("settings/keys", "Unknown provider.", true);
    }
    let path = format!("api-keys/{family}");
    let back = format!("settings/keys?provider={family}");
    let label = model::label(&family);
    let version = form.get("version");
    let groups = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let (outcome, done, what) = match action {
        "add-group" => {
            let name = form.get("name").trim().to_owned();
            let key = form.get("key").trim().to_owned();
            if name.is_empty() || key.is_empty() {
                return ctx.done(&back, "A group needs a name and a key.", true);
            }
            let url = Some(form.get("url").trim())
                .filter(|u| !u.is_empty())
                .unwrap_or(model::provider_endpoint(&family))
                .to_owned();
            let group = json!({"name": name, "keys": [{"api-key": key}], "base-url": url});
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut g = groups(&v);
                g.push(group.clone());
                Ok(Value::Array(g))
            })
            .await;
            (
                o,
                format!("Group {name} added."),
                format!("Adding group {name} ({label})"),
            )
        }
        "add-key" => {
            let (Some(gi), key) = (index(form, "group"), form.get("key").trim().to_owned()) else {
                return ctx.done(&back, "Unknown group.", true);
            };
            if key.is_empty() {
                return ctx.done(&back, "Paste the key to add.", true);
            }
            let weight = form.get("weight").trim();
            let weight = if weight.is_empty() {
                None
            } else {
                match weight.parse::<i64>() {
                    Ok(w) => Some(w),
                    Err(_) => return ctx.done(&back, "Weight is a whole number, such as 2.", true),
                }
            };
            let mut entry = json!({"api-key": key});
            if let Some(w) = weight {
                entry["weight"] = w.into();
            }
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut g = groups(&v);
                let group = g.get_mut(gi).ok_or("That group is gone.")?;
                let mut keys = group.get("keys").and_then(Value::as_array).cloned().unwrap_or_default();
                keys.push(entry.clone());
                group["keys"] = Value::Array(keys);
                Ok(Value::Array(g))
            })
            .await;
            (
                o,
                format!("Key {} added.", mask(&key)),
                format!("Adding a key ({label})"),
            )
        }
        "remove-key" => {
            let (Some(gi), Some(ki)) = (index(form, "group"), index(form, "key")) else {
                return ctx.done(&back, "Unknown key.", true);
            };
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut g = groups(&v);
                let group = g.get_mut(gi).ok_or("That group is gone.")?;
                let mut keys = group.get("keys").and_then(Value::as_array).cloned().unwrap_or_default();
                if ki >= keys.len() {
                    return Err("That key is gone.".into());
                }
                keys.remove(ki);
                group["keys"] = Value::Array(keys);
                Ok(Value::Array(g))
            })
            .await;
            (o, "Key removed.".to_owned(), format!("Removing a key ({label})"))
        }
        "remove-group" => {
            let Some(gi) = index(form, "group") else {
                return ctx.done(&back, "Unknown group.", true);
            };
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut g = groups(&v);
                if gi >= g.len() {
                    return Err("That group is gone.".into());
                }
                g.remove(gi);
                Ok(Value::Array(g))
            })
            .await;
            (o, "Group deleted.".to_owned(), format!("Deleting a group ({label})"))
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    written(ctx, &back, outcome, &done, &what)
}

async fn models_act(ctx: &Ctx, action: &str, form: &Form) -> Response {
    let channel = form.get("channel").to_owned();
    if !model::SIGN_INS.contains(&channel.as_str()) {
        return ctx.done("settings/models", "Unknown channel.", true);
    }
    let back = format!("settings/models?channel={channel}");
    let version = form.get("version");
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let (path, outcome, done, what) = match action {
        "add-alias" => {
            let (name, alias) = (form.get("name").trim().to_owned(), form.get("alias").trim().to_owned());
            if name.is_empty() || alias.is_empty() {
                return ctx.done(&back, "An alias needs a model and a name.", true);
            }
            let mut entry = json!({"name": name, "alias": alias});
            if form.get("fork") == "1" {
                entry["fork"] = true.into();
            }
            let path = format!("oauth/model-alias/{channel}");
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                if l.iter().any(|a| s(a, "alias") == alias) {
                    return Err(format!(
                        "The alias {alias} already exists for {}.",
                        model::label(&channel)
                    ));
                }
                l.push(entry.clone());
                Ok(Value::Array(l))
            })
            .await;
            (
                path,
                o,
                format!("Alias {alias} added."),
                format!("Adding alias {alias}"),
            )
        }
        "remove-alias" => {
            let Some(i) = index(form, "index") else {
                return ctx.done(&back, "Unknown alias.", true);
            };
            let path = format!("oauth/model-alias/{channel}");
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                if i >= l.len() {
                    return Err("That alias is gone.".into());
                }
                l.remove(i);
                Ok(Value::Array(l))
            })
            .await;
            (
                path,
                o,
                "Alias removed. Tools asking for it now get an unknown-model error.".into(),
                "Removing an alias".into(),
            )
        }
        "exclude" => {
            let p = form.get("pattern").trim().to_owned();
            if p.is_empty() {
                return ctx.done(&back, "Name a model or pattern.", true);
            }
            let path = format!("oauth/excluded-models/{channel}");
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                if !l.iter().any(|x| x.as_str() == Some(&p)) {
                    l.push(Value::String(p.clone()));
                }
                Ok(Value::Array(l))
            })
            .await;
            (path, o, format!("{p} excluded."), format!("Excluding {p}"))
        }
        "allow" => {
            let Some(i) = index(form, "index") else {
                return ctx.done(&back, "Unknown model.", true);
            };
            let path = format!("oauth/excluded-models/{channel}");
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                if i >= l.len() {
                    return Err("That entry is gone.".into());
                }
                l.remove(i);
                Ok(Value::Array(l))
            })
            .await;
            (path, o, "Allowed again.".into(), "Allowing a model".into())
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let _ = path;
    written(ctx, &back, outcome, &done, &what)
}

async fn payload_act(ctx: &Ctx, action: &str, form: &Form) -> Response {
    let kind = form.get("kind").to_owned();
    if !RULE_KINDS.iter().any(|r| r.0 == kind) {
        return ctx.done("settings/payload", "Unknown rule type.", true);
    }
    let path = format!("requests/payload/{kind}");
    let back = format!("settings/payload?kind={kind}");
    let version = form.get("version");
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    match action {
        "add-rule" => {
            let params: Value = match serde_json::from_str(form.get("params")) {
                Ok(v) => v,
                Err(_) => return ctx.done(&back, "The values are not valid JSON.", true),
            };
            if kind == "filter" && !params.is_array() {
                return ctx.done(
                    &back,
                    "Filter values are a JSON list of paths, such as [\"metadata\"].",
                    true,
                );
            }
            if kind != "filter" && !params.is_object() {
                return ctx.done(&back, "Values are a JSON object of path → value.", true);
            }
            let mut m = json!({"name": form.get("model").trim()});
            if !form.get("protocol").is_empty() {
                m["protocol"] = form.get("protocol").into();
            }
            let rule = json!({"models": [m], "params": params});
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                l.push(rule.clone());
                Ok(Value::Array(l))
            })
            .await;
            written(ctx, &back, o, "Rule added.", &format!("Adding a {kind} rule"))
        }
        "remove-rule" => {
            let Some(i) = index(form, "index") else {
                return ctx.done(&back, "Unknown rule.", true);
            };
            let o = data::replace(&ctx.state, &path, version, json!([]), |v| {
                let mut l = list(&v);
                if i >= l.len() {
                    return Err("That rule is gone.".into());
                }
                l.remove(i);
                Ok(Value::Array(l))
            })
            .await;
            written(ctx, &back, o, "Rule removed.", &format!("Removing a {kind} rule"))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A change to a draft from its editor form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Keep the text in the draft.
    Stash,
    /// Keep it and, when it is valid and changes the server's copy, review it.
    Review,
    /// After a conflict: keep it as a version and continue from the server's copy.
    Continue,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Edited {
    Done,
    /// The draft changed since the page was shown (`revision`): it is kept as it is, and
    /// the text sent is held in `recovered` to be shown back.
    Stale,
    /// No draft of this section is open any more (another tab wrote, closed or discarded
    /// it): the text sent, to show back on a draft reopened from the server's copy.
    Gone(String),
}

/// Applies an editor form to the draft of `path`, under the caller's session lock, only
/// when the draft is still the revision the page showed: a stale tab never overwrites a
/// newer draft.
pub(crate) fn edit(
    editors: &mut std::collections::BTreeMap<String, Editor>,
    path: &str,
    revision: &str,
    text: String,
    step: Step,
    now: i64,
) -> Edited {
    let Some(e) = editors.get_mut(path) else {
        return Edited::Gone(text);
    };
    if e.draft.revision() != revision {
        e.recovered = Some(text);
        return Edited::Stale;
    }
    e.recovered = None;
    e.invalid.clear();
    e.draft.text = text;
    match step {
        Step::Stash => {}
        Step::Review => {
            if !e.draft.yaml
                && let Err(err) = serde_json::from_str::<Value>(&e.draft.text)
            {
                e.invalid = format!("This is not valid JSON, so it cannot be written: {err}");
            } else if !e.draft.changes_server() {
                e.invalid = "Only the layout differs from the server's copy, so there is nothing to write.".into();
            } else if !matches!(e.phase, Phase::Conflict { .. }) {
                e.phase = Phase::Review;
            }
        }
        Step::Continue => {
            if let Phase::Conflict { latest, .. } = &e.phase {
                let latest = latest.clone();
                e.draft.reconcile(latest, now);
            }
            e.phase = Phase::Edit;
        }
    }
    Edited::Done
}

/// Whether a draft may be closed or discarded.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Leave {
    /// Nothing is lost: the caller removes the editor.
    Left,
    /// The draft is not the one the page showed (`revision`); it stays as it is.
    Changed,
    /// Close was asked with text that was never written; the text is kept in the draft.
    Unsaved,
}

/// Decides a Close (`typed` holds the form's text) or a Discard (`typed` is `None`) of
/// the draft of `path`. Both are bound to the revision the page showed; a Close never
/// drops text that differs from the server's copy.
pub(crate) fn leave(
    editors: &mut std::collections::BTreeMap<String, Editor>,
    path: &str,
    revision: &str,
    typed: Option<String>,
) -> Leave {
    let Some(e) = editors.get_mut(path) else {
        return Leave::Left;
    };
    if e.draft.revision() != revision {
        return Leave::Changed;
    }
    match typed {
        Some(text) if e.draft.shown(&text) != e.draft.shown(&e.draft.base) || e.draft.unsaved() => {
            e.draft.text = text;
            e.phase = Phase::Edit;
            Leave::Unsaved
        }
        _ => Leave::Left,
    }
}

/// What a finished write did to the session's draft of `path`.
pub(crate) enum Settled {
    Saved {
        already: bool,
        newer_kept: bool,
    },
    Conflict,
    Failed,
    /// Not written, and the draft it was written from is gone or changed: why.
    Unmatched(String),
}

/// Applies a write's outcome to the session's editors, but only to the draft the write
/// was made from (`snapshot`, its revision): a draft saved meanwhile by another tab is
/// neither removed by a success nor replaced by this write's older copy on a conflict
/// or failure.
pub(crate) fn settle(
    editors: &mut std::collections::BTreeMap<String, Editor>,
    path: &str,
    snapshot: &str,
    saved: data::Saved,
) -> Settled {
    let current = editors.get_mut(path).filter(|e| e.draft.revision() == snapshot);
    match (saved, current) {
        (saved @ (data::Saved::Written | data::Saved::Already), Some(_)) => {
            editors.remove(path);
            Settled::Saved {
                already: matches!(saved, data::Saved::Already),
                newer_kept: false,
            }
        }
        (data::Saved::Written, None) => Settled::Saved {
            already: false,
            newer_kept: editors.contains_key(path),
        },
        (data::Saved::Already, None) => Settled::Saved {
            already: true,
            newer_kept: editors.contains_key(path),
        },
        (data::Saved::Changed(latest), Some(e)) => {
            e.invalid.clear();
            e.phase = Phase::Conflict {
                latest,
                at: fmt::now_ms(),
            };
            Settled::Conflict
        }
        (data::Saved::Refused(why), Some(e)) => {
            e.invalid.clear();
            e.phase = Phase::Failed(why);
            Settled::Failed
        }
        // The draft that was written is gone or changed: its outcome has no draft to mark.
        (data::Saved::Changed(_), None) => {
            Settled::Unmatched("it changed on the server since you started editing".into())
        }
        (data::Saved::Refused(why), None) => Settled::Unmatched(why.trim_end_matches('.').to_owned()),
    }
}

fn known_path(config: &Value, path: &str) -> bool {
    path == "config.yaml"
        || ABOUT.iter().any(|a| a.0 == path)
        || config.as_object().is_some_and(|m| m.contains_key(path))
}

async fn config_act(ctx: &Ctx, action: &str, form: &Form) -> Response {
    let state = &ctx.state;
    let path = form.get("path").to_owned();
    let config = data::config_value(state).await.unwrap_or(Value::Null);
    if !known_path(&config, &path) || path.contains('/') {
        return ctx.done("settings/config", "Unknown configuration path.", true);
    }
    let yaml = path == "config.yaml";
    let anchor = format!("settings/config#ed-{}", editor_id(&path));
    let session = ctx.session().clone();
    let get = |s: &super::session::Session| s.state().editors.get(&path).cloned();
    let set = |e: Editor| {
        session.state().editors.insert(path.clone(), e);
    };
    match action {
        "open" => {
            if get(&session).is_none() {
                match data::copy_of(state, &path).await {
                    Ok((text, _)) => set(Editor {
                        draft: Draft::start(yaml, text),
                        phase: Phase::Edit,
                        invalid: String::new(),
                        recovered: None,
                    }),
                    Err(e) => return ctx.done("settings/config", format!("Could not read {path}: {e}"), true),
                }
            }
            super::see_other(&ctx.to(&anchor))
        }
        "stash" | "review" | "continue" => {
            let step = match action {
                "stash" => Step::Stash,
                "review" => Step::Review,
                _ => Step::Continue,
            };
            let text = form.get("text").replace("\r\n", "\n");
            let edited = edit(
                &mut session.state().editors,
                &path,
                form.get("revision"),
                text,
                step,
                fmt::now_ms(),
            );
            match edited {
                Edited::Stale => render(ctx, "config", StatusCode::CONFLICT).await,
                Edited::Gone(text) => match data::copy_of(state, &path).await {
                    Ok((server, _)) => {
                        session
                            .state()
                            .editors
                            .entry(path.clone())
                            .or_insert_with(|| Editor {
                                draft: Draft::start(yaml, server),
                                phase: Phase::Edit,
                                invalid: String::new(),
                                recovered: None,
                            })
                            .recovered = Some(text);
                        render(ctx, "config", StatusCode::CONFLICT).await
                    }
                    Err(e) => ctx.done(
                        "settings/config",
                        format!("Your draft of {path} was closed in another tab, and the server's copy could not be read: {e}. Nothing from this page was saved."),
                        true,
                    ),
                },
                Edited::Done => super::see_other(&ctx.to(&anchor)),
            }
        }
        "dismiss" => {
            if let Some(e) = session.state().editors.get_mut(&path) {
                e.recovered = None;
            }
            super::see_other(&ctx.to(&anchor))
        }
        "back" => {
            if let Some(mut e) = get(&session) {
                e.phase = Phase::Edit;
                set(e);
            }
            super::see_other(&ctx.to(&anchor))
        }
        "write" => {
            let Some(mut e) = get(&session) else {
                return super::see_other(&ctx.to(&anchor));
            };
            // Only the exact text that was reviewed is written: another tab may have changed
            // the draft since.
            if !matches!(e.phase, Phase::Review) || form.get("reviewed") != e.draft.revision() {
                e.phase = Phase::Review;
                e.invalid = "This draft changed after you reviewed it, for example in another tab. Nothing was written. Review the changes below again.".into();
                set(e);
                return render(ctx, "config", StatusCode::CONFLICT).await;
            }
            e.invalid.clear();
            let snapshot = e.draft.revision();
            let saved = data::save_text(state, &path, &e.draft.base, &e.draft.text).await;
            // Another tab may have saved a newer draft of this section while the write was
            // on its way: the outcome applies only to the draft that was written.
            let applied = settle(&mut session.state().editors, &path, &snapshot, saved);
            match applied {
                Settled::Saved { already, newer_kept } => {
                    let mut text = format!("{path} saved.");
                    if already {
                        text.push_str(" The server already had it, so nothing more was written.");
                    }
                    if newer_kept {
                        text.push_str(" A newer draft of it, from another tab, is kept.");
                    }
                    ctx.done("settings/config", text, false)
                }
                // The conflict page itself, with 412: the write's precondition failed.
                Settled::Conflict => render(ctx, "config", StatusCode::PRECONDITION_FAILED).await,
                Settled::Failed => super::see_other(&ctx.to(&anchor)),
                Settled::Unmatched(why) => {
                    let kept = session.state().editors.contains_key(&path);
                    ctx.done(
                        &anchor,
                        format!(
                            "{path} was not written: {why}.{}",
                            if kept { " Your newer draft is kept." } else { "" }
                        ),
                        true,
                    )
                }
            }
        }
        "discard" | "close" => {
            let typed = (action == "close").then(|| form.get("text").replace("\r\n", "\n"));
            let leave = {
                let mut st = session.state();
                let out = leave(&mut st.editors, &path, form.get("revision"), typed);
                if matches!(out, Leave::Left) {
                    st.editors.remove(&path);
                }
                out
            };
            match leave {
                Leave::Left if action == "discard" => ctx.done("settings/config", format!("Draft of {path} discarded."), false),
                Leave::Left => ctx.done("settings/config", "", false),
                Leave::Changed => ctx.done(
                    &anchor,
                    format!("Your draft of {path} changed since this page was shown, for example in another tab. Nothing was discarded."),
                    true,
                ),
                // The script's "Discard…" (Close on a changed form): the text is kept in
                // the draft, then the discard is confirmed.
                Leave::Unsaved if form.get("intent") == "discard" => super::see_other(&ctx.to(&format!(
                    "settings/config?discard={}#keep",
                    url_component(&path)
                ))),
                Leave::Unsaved => ctx.done(
                    &anchor,
                    format!("Not closed: your draft of {path} holds text that was not written. Review it, keep it as a draft or discard it."),
                    true,
                ),
            }
        }
        "drop-version" => {
            if let (Some(mut e), Some(n)) = (get(&session), index(form, "n")) {
                e.draft.drop_version(n);
                set(e);
                return ctx.done(&anchor, format!("Version {n} of your {path} draft removed."), false);
            }
            super::see_other(&ctx.to(&anchor))
        }
        "handled" => {
            if let (Some(mut e), Some(i)) = (get(&session), index(form, "index"))
                && i < e.draft.unapplied.len()
            {
                e.draft.unapplied.remove(i);
                set(e);
            }
            super::see_other(&ctx.to(&anchor))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editors(text: &str) -> std::collections::BTreeMap<String, Editor> {
        let mut draft = Draft::start(false, "{}".into());
        draft.text = text.into();
        [(
            "routing".to_owned(),
            Editor {
                draft,
                phase: Phase::Review,
                invalid: String::new(),
                recovered: None,
            },
        )]
        .into()
    }

    /// Tab A writes the reviewed draft; tab B saves a newer draft of the same section
    /// while A's write is on its way. Whatever A's write answers, B's draft survives.
    #[test]
    fn a_finished_write_never_touches_a_newer_draft() {
        let a = editors("{\"a\":1}");
        let snapshot = a["routing"].draft.revision();
        let newer = || editors("{\"b\":2}");
        for saved in [
            data::Saved::Written,
            data::Saved::Already,
            data::Saved::Changed("{\"c\":3}".into()),
            data::Saved::Refused("no".into()),
        ] {
            let mut map = newer();
            let before = map["routing"].draft.text.clone();
            let settled = settle(&mut map, "routing", &snapshot, saved);
            assert_eq!(map["routing"].draft.text, before, "B's draft kept");
            assert!(matches!(map["routing"].phase, Phase::Review), "and not marked");
            match settled {
                Settled::Saved { newer_kept, .. } => assert!(newer_kept),
                Settled::Unmatched(why) => assert!(!why.is_empty()),
                _ => panic!("an outcome without its draft is not marked on another"),
            }
        }
        // Without a newer draft, A's own outcome applies.
        let mut map = editors("{\"a\":1}");
        assert!(matches!(
            settle(&mut map, "routing", &snapshot, data::Saved::Written),
            Settled::Saved { newer_kept: false, .. }
        ));
        assert!(map.is_empty());
        let mut map = editors("{\"a\":1}");
        map.get_mut("routing").unwrap().invalid = "stale warning".into();
        settle(&mut map, "routing", &snapshot, data::Saved::Changed("{}".into()));
        assert!(matches!(map["routing"].phase, Phase::Conflict { .. }));
        assert!(
            map["routing"].invalid.is_empty(),
            "Q3: an old warning goes with the outcome"
        );
        let mut map = editors("{\"a\":1}");
        map.get_mut("routing").unwrap().invalid = "stale warning".into();
        settle(&mut map, "routing", &snapshot, data::Saved::Refused("no".into()));
        assert!(map["routing"].invalid.is_empty());
    }

    /// Q1: Close and Discard act only on the draft the page showed, and Close never
    /// drops text that was not written.
    #[test]
    fn close_and_discard_are_bound_to_the_shown_draft() {
        // A saved draft equal to the server copy closes.
        let mut map = editors("{}");
        let shown = map["routing"].draft.revision();
        assert_eq!(leave(&mut map, "routing", &shown, Some("{}".into())), Leave::Left);
        // Close with typed text keeps the text in the draft.
        assert_eq!(
            leave(&mut map, "routing", &shown, Some("{\"x\":1}".into())),
            Leave::Unsaved
        );
        assert_eq!(map["routing"].draft.text, "{\"x\":1}");
        assert!(matches!(map["routing"].phase, Phase::Edit));
        // Now the draft holds unsaved text: Close refuses even with that same text.
        let now = map["routing"].draft.revision();
        assert_eq!(
            leave(&mut map, "routing", &now, Some("{\"x\":1}".into())),
            Leave::Unsaved
        );
        // Another tab changed the draft: neither Close nor Discard acts on it.
        let mut map = editors("{\"a\":1}");
        let stale = map["routing"].draft.revision();
        map.get_mut("routing").unwrap().draft.text = "{\"b\":2}".into();
        assert_eq!(leave(&mut map, "routing", &stale, None), Leave::Changed);
        assert_eq!(leave(&mut map, "routing", &stale, Some("{}".into())), Leave::Changed);
        assert_eq!(map["routing"].draft.text, "{\"b\":2}");
        // Discard of the shown revision goes ahead, versions included in the revision.
        let current = map["routing"].draft.revision();
        assert_eq!(leave(&mut map, "routing", &current, None), Leave::Left);
        map.get_mut("routing").unwrap().draft.reconcile("{\"c\":3}".into(), 1);
        assert_eq!(
            leave(&mut map, "routing", &current, None),
            Leave::Changed,
            "a new version changes the revision"
        );
    }
}
