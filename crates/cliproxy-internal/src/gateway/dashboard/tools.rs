//! Use with tools: pick a tool, get configuration with this server's address and a client
//! key. Client keys are created, chosen and removed here. The key check asks this proxy
//! for its model list with the chosen key, in process; nothing reaches a provider.
//! Keys never appear in URLs: a key is chosen by a short digest.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use maud::html;
use serde_json::{Value, json};

use super::activity::copy_button;
use super::auth::begin;
use super::data;
use super::fmt::{mask, plural_s};
use super::model::{self, b, s};
use super::{Nav, csrf, dot, notice, respond};
use crate::gateway::management::Management;

fn note(tool: &str) -> &'static str {
    match tool {
        "claude-code" => {
            "Run these in the shell you start Claude Code from. To keep them, put both variables in the env block of ~/.claude/settings.json."
        }
        "codex" => "Add the provider to ~/.codex/config.toml, then set the key in your shell.",
        "cursor" => "Enter both values under Cursor Settings, Models.",
        "openai-sdk" => "Python. The JavaScript SDK takes the same baseURL and apiKey.",
        "anthropic-sdk" => "Python. The address has no /v1 here: the SDK adds it.",
        _ => "Lists the models this key can reach. It is the same check this page runs.",
    }
}

/// A key's digest for links and forms.
fn id(key: &str) -> String {
    data::digest_hex(key)[..12].to_owned()
}

pub(crate) async fn page(State(state): State<Arc<Management>>, req: Request) -> Response {
    // This server as the browser reached it; forwarding headers count only from a
    // trusted proxy.
    let served = super::served_origin(&state, &req);
    let vantage = data::Vantage::of(&req);
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let snap = data::accounts(&state).await;
    let keys = data::client_keys(&snap.config);
    let tool = Some(ctx.q("tool"))
        .filter(|t| model::TOOLS.iter().any(|(id, _)| id == t))
        .unwrap_or("claude-code")
        .to_owned();
    let tool_name = model::TOOLS
        .iter()
        .find(|(id, _)| *id == tool)
        .map(|t| t.1)
        .unwrap_or("Claude Code");
    let key = keys
        .iter()
        .find(|k| id(k) == ctx.q("key"))
        .or(keys.first())
        .cloned()
        .unwrap_or_default();
    // Only the session's own form changes the address shown beside a key: a link can't.
    let address = ctx
        .session()
        .state()
        .tools_address
        .clone()
        .unwrap_or_else(|| served.clone());
    let local = ["://localhost", "://127.", "://[::1]"]
        .iter()
        .any(|p| address.contains(p));
    let check = if key.is_empty() {
        None
    } else {
        Some(data::client_models(&state, &key, &vantage).await)
    };
    let models: Vec<String> = check
        .as_ref()
        .and_then(|c| c.as_ref().ok())
        .cloned()
        .unwrap_or_default();
    let model_id = Some(ctx.q("model"))
        .filter(|m| models.iter().any(|x| x == m))
        .map(str::to_owned)
        .or_else(|| models.first().cloned())
        .unwrap_or_else(|| "MODEL_ID".into());
    let needs_model = tool == "openai-sdk" || tool == "anthropic-sdk";
    let can_serve = snap.list.iter().any(|a| !b(a, "disabled") && s(a, "status") != "error");
    let managing = ctx.q("manage") == "1";
    let reveal = ctx.q("reveal") == "1";
    let removing = ctx.q("remove");
    let link_for = |tool: &str, extra: &[(&str, &str)]| {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        q.append_pair("tool", tool);
        if !key.is_empty() {
            q.append_pair("key", &id(&key));
        }
        for (k, v) in extra {
            q.append_pair(k, v);
        }
        format!("{}?{}", ctx.to("tools"), q.finish())
    };
    let link = |extra: &[(&str, &str)]| link_for(&tool, extra);
    let version = data::version_of("access/api-keys", &json!(keys));
    let own_form = html! {
        form.own method="post" action={ (ctx.root) "tools/keys" } novalidate {
            (csrf(&ctx))
            input type="hidden" name="action" value="add";
            input type="hidden" name="version" value=(version);
            label.field for="own-key" { "Add a key of your own" }
            div.row {
                input #own-key.grow.mono type="password" name="key" autocomplete="off" spellcheck="false" aria-describedby="own-help";
                button.btn.small type="submit" { "Add key" }
            }
            p.small.muted #own-help { "For a key a tool already uses. Tools send it as a Bearer token or an x-api-key header." }
        }
    };
    let main = html! {
        div.page.narrow {
            div.head { h1 { "Use with tools" } }
            @if keys.is_empty() {
                div.empty {
                    h2 { "Create a client key first" }
                    p.muted { "A tool proves itself to this proxy with a client key. It is separate from your management key and from your provider accounts." }
                    form.row method="post" action={ (ctx.root) "tools/keys" } {
                        (csrf(&ctx))
                        input type="hidden" name="action" value="create";
                        input type="hidden" name="version" value=(version);
                        button.btn.primary type="submit" { "Create a client key" }
                    }
                    (own_form)
                }
            } @else {
                @if !can_serve {
                    (notice("warn", html! { "No account can serve requests right now, so a tool will connect and then get errors. " a href={ (ctx.root) "accounts" } { "Open Accounts" } }))
                }
                div.tool-layout {
                    nav.subnav aria-label="Tool" {
                        @for (tid, name) in model::TOOLS {
                            a href=(link_for(tid, &[])) aria-current=[(tid == tool).then_some("page")] { (name) }
                        }
                    }
                    div.steps {
                        div.step {
                            h2 { "Client key" }
                            form.row method="get" action={ (ctx.root) "tools" } data-autosubmit {
                                input type="hidden" name="tool" value=(tool);
                                label { span.sr { "Client key to use" }
                                    select #client-key name="key" { @for k in &keys { option value=(id(k)) selected[*k == key] { (mask(k)) } } }
                                }
                                button.btn type="submit" data-js-hide { "Use this key" }
                            }
                            div.row {
                                form.inline method="post" action={ (ctx.root) "tools/keys" } {
                                    (csrf(&ctx))
                                    input type="hidden" name="action" value="create";
                                    input type="hidden" name="version" value=(version);
                                    button.btn type="submit" { "Create another key" }
                                }
                                a.btn.quiet href=(link(&if managing { vec![] } else { vec![("manage", "1")] })) aria-expanded=(if managing { "true" } else { "false" }) {
                                    (if managing { "Close key list".to_owned() } else { format!("Manage {}", plural_s(keys.len() as i64, "key")) })
                                }
                            }
                            @if managing {
                                div.card.key-manager #key-list {
                                    div.row.key-head {
                                        h3.grow { "Client keys" }
                                        a.btn.small.quiet href=(link(&if reveal { vec![("manage", "1")] } else { vec![("manage", "1"), ("reveal", "1")] })) { (if reveal { "Hide full keys" } else { "Show full keys" }) }
                                    }
                                    ul.keys {
                                        @for k in &keys {
                                            li {
                                                span.mono.key-text.grow { (if reveal { k.clone() } else { mask(k) }) @if *k == key { span.faint.small { " (in the setup below)" } } }
                                                @if removing == id(k) {
                                                    div.remove-confirm role="group" aria-label={ "Remove " (mask(k)) } {
                                                        p.small { "Remove " span.mono { (mask(k)) } "? Tools using it lose access at once. This cannot be undone." }
                                                        form.row method="post" action={ (ctx.root) "tools/keys" } {
                                                            (csrf(&ctx))
                                                            input type="hidden" name="action" value="remove";
                                                            input type="hidden" name="version" value=(version);
                                                            input type="hidden" name="target" value=(id(k));
                                                            a.btn.small.keep #keep href=(link(&[("manage", "1")])) autofocus { "Keep it" }
                                                            button.btn.small.danger type="submit" { "Remove " (mask(k)) }
                                                        }
                                                    }
                                                } @else {
                                                    a.btn.small.quiet.danger href={ (link(&[("manage", "1"), ("remove", &id(k))])) "#keep" } { "Remove…" span.sr { " " (mask(k)) } }
                                                }
                                            }
                                        }
                                    }
                                    (own_form)
                                }
                            }
                            p.row.small role="status" {
                                @match &check {
                                    Some(Ok(m)) if !m.is_empty() => span.grow.state-line { (dot("ok")) span { "Checked inside the server: the proxy accepts this key and offers it " (plural_s(m.len() as i64, "model")) "." } },
                                    Some(Ok(_)) if snap.list.is_empty() => span.grow.state-line { (dot("warn")) span { "The proxy accepts this key, but there is no account to serve a model. " a href={ (ctx.root) "add-account" } { "Add an account" } } },
                                    Some(Ok(_)) => span.grow.state-line { (dot("warn")) span { "No model is available right now: accounts are cooling down or disabled. " a href={ (ctx.root) "accounts" } { "Open Accounts" } } },
                                    Some(Err(e)) => span.grow.state-line { (dot("bad")) span { "Check failed: " (e) } },
                                    None => {}
                                }
                                a.link href=(link(&[])) { "Check again" }
                            }
                            p.small.muted { "The check runs inside the server with the proxy's own client rules; it does not cross your network or reverse proxy, and it sends nothing to a provider." }
                        }
                        div.step {
                            h2 { label for="address" { "Proxy address" } }
                            form.row method="post" action={ (ctx.root) "tools/address" } {
                                (csrf(&ctx))
                                input type="hidden" name="tool" value=(tool);
                                input type="hidden" name="key" value=(id(&key));
                                input type="hidden" name="page_base" value="" data-page-base;
                                input #address.grow.mono type="url" name="address" value=(address) spellcheck="false" required data-base=[(address == served).then_some(served.as_str())];
                                button.btn.small type="submit" { "Use this address" }
                                @if address != served { button.link.small type="submit" name="reset" value="1" formnovalidate data-hide-at=(address) { "Use this page's address" } }
                            }
                            @if address != served { p.small.muted data-hide-at=(address) { "Set for this session only. This page's own address is " span.mono data-page-base-text { (served) } "." } }
                            @else {
                                noscript { p.small.muted { "This address assumes the dashboard is not behind a reverse-proxy path prefix. If it is, add the prefix here." } }
                            }
                            @if tool == "cursor" && local {
                                (notice("warn", html! { "Cursor sends requests from its own servers, so it cannot reach an address on this computer. Replace the address with the proxy's public HTTPS address, for example a tunnel." }))
                            } @else if local {
                                p.small.muted { "This address works for tools on this computer. For a tool on another machine, replace it with an address that machine can reach." }
                            }
                        }
                        @if needs_model {
                            div.step {
                                h2 { label for="model" { "Model" } }
                                @if models.is_empty() { p.small.muted { "No model is available right now, so the example below says MODEL_ID." } }
                                @else {
                                    form.row method="get" action={ (ctx.root) "tools" } data-autosubmit {
                                        input type="hidden" name="tool" value=(tool);
                                        input type="hidden" name="key" value=(id(&key));
                                        select #model name="model" { @for m in &models { option selected[*m == model_id] { (m) } } }
                                        button.btn type="submit" data-js-hide { "Use this model" }
                                    }
                                }
                            }
                        }
                        div.step {
                            h2 { (if tool == "curl" { "Command".to_owned() } else { format!("{tool_name} configuration") }) }
                            p.small.muted { (note(&tool)) }
                            pre.code.tall aria-label={ (tool_name) " configuration, with the key shortened" } { (snippet_html(&model::snippet(&tool, &mask(&key), &model_id), &address, address == served)) }
                            details {
                                summary.small { "Show it with the full key" }
                                pre.code.tall #full-snippet { (snippet_html(&model::snippet(&tool, &key, &model_id), &address, address == served)) }
                                div.row { (copy_button("#full-snippet", "Copy with the full key")) span.small.muted { "The copy holds the full key: paste it only where it belongs." } }
                            }
                        }
                    }
                }
            }
        }
    };
    let badge = super::activity::badge(&ctx).await;
    respond(&ctx, "Use with tools", Nav::Tools, badge, main, |m| m)
}

/// A tool's setup text. When the address is the one this page was served from, the
/// script may put a reverse-proxy path prefix into it: each address is marked with how
/// its language quotes it and the path after it.
fn snippet_html(parts: &[model::Part], address: &str, follow: bool) -> maud::Html {
    if !follow {
        return html! { (model::snippet_text(parts, address)) };
    }
    html! {
        @for p in parts {
            @match p {
                model::Part::Text(t) => (t),
                model::Part::Base { suffix, quote } => span data-base=(address) data-quote=(quote.name()) data-suffix=(suffix) {
                    (quote.apply(&format!("{address}{suffix}")))
                },
            }
        }
    }
}

/// A proxy address a tool can use: an absolute http(s) URL without credentials, query
/// or fragment, kept without its trailing slash. `None` for anything else.
pub(crate) fn valid_address(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    ok.then(|| url.as_str().trim_end_matches('/').to_owned())
}

/// Sets (or resets) the proxy address Tools shows, for this session.
pub(crate) async fn address(State(state): State<Arc<Management>>, req: Request) -> Response {
    let served = super::served_origin(&state, &req);
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let back = format!(
        "tools?tool={}&key={}",
        model::url_component(form.get("tool")),
        model::url_component(form.get("key"))
    );
    // The page's own address, as the browser saw it (prefix included), is the default:
    // choosing it resets rather than pins it.
    let chosen = valid_address(form.get("address"));
    let own = |a: &str| a == served || valid_address(form.get("page_base")).as_deref() == Some(a);
    if form.get("reset") == "1" || chosen.as_deref().is_some_and(own) {
        ctx.session().state().tools_address = None;
        return ctx.done(&back, "The setup uses this page's address again.", false);
    }
    match chosen {
        Some(a) => {
            ctx.session().state().tools_address = Some(a.clone());
            ctx.done(&back, format!("The setup now uses {a}."), false)
        }
        None => ctx.done(
            &back,
            "Use an absolute http:// or https:// address without a user name, password, query or fragment.",
            true,
        ),
    }
}

/// A random client key: `sk-` and 48 hex characters.
fn new_key() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    format!("sk-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Creates, adds or removes a client key (`access.api-keys`), compare-and-swap.
pub(crate) async fn keys(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let version = form.get("version").to_owned();
    let (fresh, done) = match form.get("action") {
        "create" => {
            let k = new_key();
            let done = format!("Client key {} created.", mask(&k));
            (Some(k), done)
        }
        "add" => {
            let k = form.get("key").trim().to_owned();
            if k.chars().count() < 8 {
                return ctx.done(
                    "tools?manage=1",
                    "Use at least 8 characters. Anyone who can reach the proxy can try to guess a short key.",
                    true,
                );
            }
            if k.chars().any(char::is_whitespace) {
                return ctx.done(
                    "tools?manage=1",
                    "A key cannot contain spaces: tools send it in a header.",
                    true,
                );
            }
            let done = format!("Client key {} added.", mask(&k));
            (Some(k), done)
        }
        "remove" => (None, String::new()),
        _ => return ctx.done("tools", "Unknown action.", true),
    };
    let target = form.get("target").to_owned();
    let outcome = data::replace(&state, "access/api-keys", &version, json!([]), |v| {
        let mut list: Vec<Value> = v.as_array().cloned().unwrap_or_default();
        match &fresh {
            Some(k) => {
                if list.iter().any(|x| x.as_str() == Some(k)) {
                    return Err(format!("That key is already in the list as {}.", mask(k)));
                }
                list.push(Value::String(k.clone()));
            }
            None => list.retain(|x| x.as_str().is_none_or(|k| id(k) != target)),
        }
        Ok(Value::Array(list))
    })
    .await;
    match outcome.failure() {
        Some(why) => ctx.done("tools?manage=1", format!("The key list was not changed: {why}"), true),
        None => match fresh {
            Some(k) => ctx.done(&format!("tools?key={}", id(&k)), done, false),
            None => ctx.done("tools?manage=1", "Client key removed.", false),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_absolute_http_urls_without_credentials() {
        assert_eq!(
            valid_address("https://proxy.example/").as_deref(),
            Some("https://proxy.example")
        );
        assert_eq!(
            valid_address(" http://10.0.0.2:8317/prefix/ ").as_deref(),
            Some("http://10.0.0.2:8317/prefix")
        );
        for bad in [
            "proxy.example",
            "/relative",
            "javascript:alert(1)",
            "ftp://x",
            "https://user:pw@x",
            "https://x?q=1",
            "https://x/#f",
            "https://",
        ] {
            assert_eq!(valid_address(bad), None, "{bad}");
        }
    }
}
