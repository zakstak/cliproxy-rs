//! The management dashboard: server-rendered HTML under `/dashboard/`, served by the
//! gateway beside the v8 Management API, whose handlers it runs in process ([`data`]).
//!
//! Every screen works with ordinary links and forms. `static/dashboard.js` only enhances:
//! it refreshes live regions (`data-poll`) without overlapping reads, applies a theme at
//! once, copies text and asks before leaving typed, unsubmitted edits. Pages send a
//! strict CSP (`default-src 'self'`, no inline script), `frame-ancestors 'none'`,
//! `Referrer-Policy: no-referrer` and `Cache-Control: no-store`. Every link is relative,
//! so the dashboard works under a reverse-proxy prefix. `/management.html` keeps working:
//! it forwards to `dashboard/`, mapping the former hash routes in `static/legacy.js`.
//!
//! Sessions, sign-in and CSRF are in [`session`] and [`auth`].

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use maud::{DOCTYPE, Html, html};

use crate::gateway::management::Management;

mod accounts;
pub(crate) mod activity;
mod auth;
mod charts;
mod data;
mod diff;
mod fmt;
mod limits;
mod model;
mod session;
mod settings;
mod tools;
mod usage;

pub(crate) use auth::Ctx;

/// The dashboard's server-side state, owned by [`Management`].
#[derive(Default)]
pub(crate) struct Dashboard {
    pub(crate) sessions: session::Sessions,
    pub(crate) limits: limits::Checks,
}

impl Dashboard {
    /// After a config publication: drops the sessions of a key the runtime no longer
    /// holds. Sessions are checked against the runtime's key on every request anyway
    /// ([`session::Sessions::get`]), so a path that publishes without this (Home) is
    /// still safe.
    pub(crate) fn config_published(&self, rt: &crate::runtime::Runtime) {
        self.sessions.prune(|| current_key(rt));
    }
}

/// The fingerprint of the management key the runtime holds now.
pub(crate) fn current_key(rt: &crate::runtime::Runtime) -> [u8; 32] {
    session::key_fingerprint(&rt.config().management.secret_key)
}

/// The dashboard's routes, for the management router.
pub(crate) fn router() -> Router<Arc<Management>> {
    Router::new()
        .route("/dashboard", get(|| async { see_other("dashboard/") }))
        .route("/dashboard/", get(auth::home))
        .route("/dashboard/sign-in", get(auth::sign_in_page).post(auth::sign_in))
        .route("/dashboard/sign-out", get(auth::sign_out_page).post(auth::sign_out))
        .route("/dashboard/theme", post(auth::theme))
        .route("/dashboard/ping", get(auth::ping))
        .route("/dashboard/static/{file}", get(asset))
        .route("/dashboard/activity", get(activity::requests_page))
        .route("/dashboard/activity/server", get(activity::log_page))
        .route("/dashboard/activity/watch", post(activity::watch))
        .route("/dashboard/activity/setup", post(activity::setup_test))
        .route("/dashboard/activity/error-logs/{name}", get(activity::error_log))
        .route("/dashboard/usage", get(usage::page))
        .route("/dashboard/accounts", get(accounts::list_page))
        .route("/dashboard/accounts/batch", post(accounts::batch))
        .route("/dashboard/accounts/check-all", post(accounts::check_all))
        .route("/dashboard/accounts/{key}", get(accounts::detail_page))
        .route("/dashboard/accounts/{key}/download", get(accounts::download))
        .route("/dashboard/accounts/{key}/{action}", post(accounts::act))
        .route(
            "/dashboard/add-account",
            get(accounts::add_page).post(accounts::add_start),
        )
        .route("/dashboard/add-account/key", post(accounts::add_key))
        .route("/dashboard/add-account/upload", post(accounts::upload))
        .route("/dashboard/add-account/{login}", get(accounts::login_page))
        .route("/dashboard/add-account/{login}/{action}", post(accounts::login_act))
        .route("/dashboard/tools", get(tools::page))
        .route("/dashboard/tools/keys", post(tools::keys))
        .route("/dashboard/tools/address", post(tools::address))
        .route("/dashboard/settings", get(settings::page))
        .route("/dashboard/settings/config.yaml", get(settings::download_yaml))
        .route("/dashboard/settings/{section}", get(settings::page))
        .route("/dashboard/settings/{section}/{action}", post(settings::act))
        .route("/management.html", get(legacy_page))
        .layer(middleware::from_fn(security_headers))
}

/// Strict headers on every dashboard answer.
async fn security_headers(request: Request, next: Next) -> Response {
    let asset = request.uri().path().starts_with("/dashboard/static/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; \
             connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'",
        ),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("cache-control", if asset { "no-cache" } else { "no-store" }),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

const CSS: &str = include_str!("assets/dashboard.css");
const JS: &str = include_str!("assets/dashboard.js");
const LEGACY_JS: &str = include_str!("assets/legacy.js");
const FAVICON: &str = include_str!("assets/favicon.svg");
const FONT: &[u8] = include_bytes!("assets/host-grotesk.woff2");
const FONT_LICENSE: &str = include_str!("assets/OFL.txt");

async fn asset(
    State(state): State<Arc<Management>>,
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Response {
    if state.rt.config().management.disable_control_panel {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (body, mime): (Body, &str) = match file.as_str() {
        "dashboard.css" => (CSS.into(), "text/css; charset=utf-8"),
        "dashboard.js" => (JS.into(), "text/javascript; charset=utf-8"),
        "legacy.js" => (LEGACY_JS.into(), "text/javascript; charset=utf-8"),
        "favicon.svg" => (FAVICON.into(), "image/svg+xml"),
        "host-grotesk.woff2" => (FONT.into(), "font/woff2"),
        "OFL.txt" => (FONT_LICENSE.into(), "text/plain; charset=utf-8"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], body).into_response()
}

/// `/management.html`: the former dashboard's address. The server cannot see a URL's
/// hash, so `legacy.js` maps `#accounts`, `#settings/keys` and the rest to their new
/// paths; without script, the refresh opens the dashboard.
async fn legacy_page(State(state): State<Arc<Management>>) -> Response {
    if state.rt.config().management.disable_control_panel {
        return StatusCode::NOT_FOUND.into_response();
    }
    let markup = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "cliproxy" }
                link rel="icon" type="image/svg+xml" href="dashboard/static/favicon.svg";
                script src="dashboard/static/legacy.js" {}
                meta http-equiv="refresh" content="0; url=dashboard/";
            }
            body { p { a href="dashboard/" { "Open the dashboard" } } }
        }
    };
    html_response(StatusCode::OK, markup)
}

pub(crate) fn html_response(status: StatusCode, markup: Html) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        markup.into_string(),
    )
        .into_response()
}

/// A relative redirect after a form: the browser resolves it against the page it posted
/// from, so it keeps any reverse-proxy prefix.
pub(crate) fn see_other(location: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::try_from(location) {
        response.headers_mut().insert(header::LOCATION, v);
    }
    response
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nav {
    Activity,
    Usage,
    Accounts,
    Tools,
    Settings,
    None,
}

const TABS: [(Nav, &str, &str, &str, &str); 4] = [
    (
        Nav::Activity,
        "activity",
        "Activity",
        "Activity",
        "M5 7h14M5 12h14M5 17h9",
    ),
    (Nav::Usage, "usage", "Usage", "Usage", "M6 19V11M12 19V5M18 19v-6"),
    (
        Nav::Accounts,
        "accounts",
        "Accounts",
        "Accounts",
        "M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8M5 20a7 7 0 0 1 14 0",
    ),
    (Nav::Tools, "tools", "Use with tools", "Tools", "M5 8l4 4-4 4M12 16h7"),
];
/// Sliders: three tracks with a knob each.
const SETTINGS_ICON: &str = "M4 6h9M17 6h3M4 12h3M11 12h9M4 18h11M19 18h1M15 4v4M9 10v4M17 16v4";

pub(crate) fn icon(path: &str) -> Html {
    html! { svg.icon viewBox="0 0 24 24" aria-hidden="true" { path d=(path) {} } }
}

/// The document around a screen: head, top bar, toast and the screen's own markup.
pub(crate) fn document(ctx: &Ctx, title: &str, nav: Nav, issues: Option<(usize, bool)>, main: Html) -> Html {
    let root = &ctx.root;
    let flash = ctx.session.as_ref().and_then(|s| s.state().flash.take());
    let unsaved = ctx
        .session
        .as_ref()
        .map(|s| s.state().editors.values().filter(|e| e.draft.unsaved()).count())
        .unwrap_or(0);
    html! {
        (DOCTYPE)
        html lang="en" data-theme=[ctx.theme.attribute()] {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="dark light";
                meta name="referrer" content="no-referrer";
                title { (title) " · cliproxy" }
                link rel="icon" type="image/svg+xml" href={ (root) "static/favicon.svg" };
                link rel="preload" as="font" type="font/woff2" href={ (root) "static/host-grotesk.woff2" } crossorigin;
                link rel="stylesheet" href={ (root) "static/dashboard.css" };
                script src={ (root) "static/dashboard.js" } defer {}
            }
            body data-ping=[ctx.session.as_ref().map(|_| format!("{}ping", ctx.root))] {
                @if let Some(session) = &ctx.session {
                    a.skip href="#main" { "Skip to content" }
                    div.shell {
                        header.top {
                            a.brand href={ (root) "activity" } { "cliproxy" }
                            nav.tabs aria-label="Main" {
                                @for (id, path, long, short, d) in TABS {
                                    a.tab href={ (root) (path) } aria-current=[(nav == id).then_some("page")] {
                                        (icon(d))
                                        span.long { (long) } span.short { (short) }
                                    }
                                }
                            }
                            span.grow {}
                            @if let Some((n, bad)) = issues.filter(|i| i.0 > 0) {
                                a.issues-link href={ (root) "activity" } aria-label={ (fmt::plural_s(n as i64, "issue")) ". Open Activity to see them" } {
                                    span class={ "dot " (if bad { "bad" } else { "warn" }) } {}
                                    (n) span.wide-only { " " (if n == 1 { "issue" } else { "issues" }) }
                                }
                            }
                            a.btn.quiet.small href={ (root) "settings" } aria-current=[(nav == Nav::Settings).then_some("page")] {
                                (icon(SETTINGS_ICON)) span.label.sr-narrow { "Settings" }
                                @if unsaved > 0 {
                                    span.dot.warn aria-hidden="true" {}
                                    span.sr { ", " (fmt::plural_s(unsaved as i64, "unsaved draft")) }
                                }
                            }
                            form method="post" action={ (root) "sign-out" } {
                                input type="hidden" name="_csrf" value=(session.csrf);
                                button.btn.quiet.small type="submit" { "Sign out" }
                            }
                        }
                        main #main tabindex="-1" { (main) }
                    }
                } @else {
                    (main)
                }
                @if let Some(f) = flash {
                    div class={ "toast" (if f.bad { " bad" } else { "" }) } role=(if f.bad { "alert" } else { "status" }) data-toast=(if f.bad { "stay" } else { "fade" }) {
                        span.toast-message { (f.text) }
                        @if f.bad { div.toast-actions { button type="button" data-dismiss hidden { "Dismiss" } } }
                    }
                }
            }
        }
    }
}

/// A full page, or only its live region when the script asks for it (`fragment=1`).
pub(crate) fn respond(
    ctx: &Ctx,
    title: &str,
    nav: Nav,
    issues: Option<(usize, bool)>,
    live: Html,
    around: impl FnOnce(Html) -> Html,
) -> Response {
    if ctx.fragment {
        return html_response(StatusCode::OK, live);
    }
    html_response(StatusCode::OK, document(ctx, title, nav, issues, around(live)))
}

pub(crate) fn dot(class: &str) -> Html {
    html! { span class={ "dot " (class) } {} }
}

pub(crate) fn notice(kind: &str, text: Html) -> Html {
    html! { p class={ "notice small " (kind) } role=[(kind == "bad").then_some("alert")] { (dot(kind)) span.grow { (text) } } }
}

/// A usage meter: a labelled bar, or why there is none. Unknown is never 0%.
pub(crate) fn meter(name: &str, used: Option<f64>, note: &str, why: &str, stale: bool) -> Html {
    let class = match used {
        Some(u) if stale => format!("meter stale{}", if u >= 100.0 { " full" } else { "" }),
        Some(u) if u >= 100.0 => "meter full".into(),
        Some(u) if u >= 85.0 => "meter high".into(),
        _ => "meter".into(),
    };
    html! {
        div class=(class) {
            div.label {
                @if !name.is_empty() { span { (name) } }
                @match used {
                    Some(u) => span { (format!("{}% used", (u * 10.0).round() / 10.0)) @if !note.is_empty() { ", " (note) } },
                    None => span { (if why.is_empty() { "Unknown" } else { why }) },
                }
            }
            @if let Some(u) = used {
                svg.track viewBox="0 0 100 6" preserveAspectRatio="none" role="img" aria-label={ (name) " " (u.round()) "% used" } {
                    rect.fill x="0" y="0" height="6" width=(format!("{:.1}", u.clamp(0.0, 100.0))) {}
                }
            }
        }
    }
}

/// Hidden CSRF field for a session's forms.
pub(crate) fn csrf(ctx: &Ctx) -> Html {
    html! { @if let Some(s) = &ctx.session { input type="hidden" name="_csrf" value=(s.csrf); } }
}

/// A one-button POST form.
pub(crate) fn action_button(ctx: &Ctx, action: &str, label: Html, class: &str, fields: &[(&str, &str)]) -> Html {
    html! {
        form.inline method="post" action=(action) {
            (csrf(ctx))
            @for (k, v) in fields { input type="hidden" name=(k) value=(v); }
            button type="submit" class={ "btn " (class) } { (label) }
        }
    }
}

/// This server's origin as the browser reached it: the `Host` (or HTTP/2 authority), or
/// the first `X-Forwarded-Host` when the peer is a trusted proxy; `https` when
/// [`secure`]. A forwarding header from any other peer is ignored.
pub(crate) fn served_origin(state: &Management, req: &Request) -> String {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    let forwarded = state
        .is_trusted_proxy(peer)
        .then(|| {
            header_str(req.headers(), "x-forwarded-host")
                .split(',')
                .next()
                .unwrap_or_default()
                .trim()
        })
        .filter(|h| !h.is_empty());
    let host = forwarded
        .or_else(|| Some(header_str(req.headers(), "host")).filter(|h| !h.is_empty()))
        .map(str::to_owned)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))
        .filter(|h| h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]_".contains(&b)))
        .unwrap_or_else(|| "127.0.0.1:8317".into());
    format!("{}://{host}", if secure(state, req) { "https" } else { "http" })
}

/// Whether the browser reached this server over HTTPS: TLS on this listener, or a
/// trusted proxy (`server.trusted-proxies`) that says so in `X-Forwarded-Proto`. The
/// header of an untrusted peer is never believed.
pub(crate) fn secure(state: &Management, req: &Request) -> bool {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    req.extensions().get::<crate::gateway::listener::Tls>().is_some() || state.forwarded_https(peer, req.headers())
}

pub(crate) fn is_get(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}
