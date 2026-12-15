//! Who may use the dashboard. Every request first passes the Management API's
//! availability, remote and secret rules; signing in also passes its key check and
//! lockout ([`Management::authenticate_key`]). Afterwards a session cookie stands for the
//! key. Every request other than GET needs the session's CSRF token and a same-origin
//! `Sec-Fetch-Site` or `Origin`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use maud::html;

use super::session::{self, Session};
use super::{Nav, document, html_response, notice, see_other};
use crate::gateway::management::Management;

/// Form bodies past this size are refused; config.yaml edits are the largest.
const MAX_FORM: usize = 32 << 20;
/// The sign-in form holds a key; nothing more is read before authentication.
const MAX_SIGN_IN: usize = 64 << 10;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Dark,
    Light,
    System,
}

impl Theme {
    fn parse(v: &str) -> Option<Self> {
        Some(match v {
            "dark" => Theme::Dark,
            "light" => Theme::Light,
            "system" => Theme::System,
            _ => return None,
        })
    }
    pub(crate) fn attribute(self) -> Option<&'static str> {
        match self {
            Theme::Dark => None,
            Theme::Light => Some("light"),
            Theme::System => Some("system"),
        }
    }
    pub(crate) fn name(self) -> &'static str {
        self.attribute().unwrap_or("dark")
    }
}

/// A parsed `application/x-www-form-urlencoded` body.
#[derive(Default)]
pub(crate) struct Form(Vec<(String, String)>);

impl Form {
    pub(crate) fn parse(body: &[u8]) -> Self {
        Self(url::form_urlencoded::parse(body).into_owned().collect())
    }
    pub(crate) fn get(&self, name: &str) -> &str {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or_default()
    }
    pub(crate) fn all(&self, name: &str) -> Vec<String> {
        self.0
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

/// One dashboard request: its session, where it sits, and how it wants to be answered.
pub(crate) struct Ctx {
    pub state: Arc<Management>,
    pub session: Option<Arc<Session>>,
    /// The way back to `/dashboard/` from this page, as a relative path (`""`, `"../"`).
    pub root: String,
    pub query: Form,
    pub theme: Theme,
    /// Only the page's live region (`fragment=1`), for the refresh script.
    pub fragment: bool,
}

impl Ctx {
    pub(crate) fn session(&self) -> &Arc<Session> {
        self.session.as_ref().expect("an authenticated request has a session")
    }
    pub(crate) fn q(&self, name: &str) -> &str {
        self.query.get(name)
    }
    /// A relative URL to a dashboard path.
    pub(crate) fn to(&self, path: &str) -> String {
        format!("{}{path}", self.root)
    }
    /// Redirects to a dashboard path after a form, with a message for the next page.
    pub(crate) fn done(&self, path: &str, text: impl Into<String>, bad: bool) -> Response {
        let text = text.into();
        if !text.is_empty() {
            self.session().flash(text, bad);
        }
        see_other(&self.to(path))
    }
}

/// `""` for `/dashboard/x`, `"../"` for `/dashboard/x/y`.
fn root_of(uri: &Uri) -> String {
    let rest = uri.path().strip_prefix("/dashboard/").unwrap_or_default();
    "../".repeat(rest.matches('/').count())
}

fn theme_of(headers: &HeaderMap) -> Theme {
    session::cookie(headers, session::THEME_COOKIE)
        .and_then(Theme::parse)
        .unwrap_or(Theme::Dark)
}

fn client(state: &Management, req: &Request) -> (String, bool) {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = state.client_ip(peer, req.headers());
    let local = ip == "127.0.0.1" || ip == "::1";
    (ip, local)
}

/// The sign-in help for a refusal of the management key checks.
fn help(status: StatusCode, message: &str) -> String {
    if status == StatusCode::NOT_FOUND || message.contains("key not set") {
        "The management API is off on this server. Set management.secret-key in config.yaml (or start it with MANAGEMENT_PASSWORD), then restart it.".into()
    } else if message.contains("remote management disabled") {
        "This server accepts the dashboard only from its own machine. Open it there, or set management.allow-remote: true in config.yaml with a strong key.".into()
    } else if message.to_lowercase().contains("banned") {
        format!(
            "Too many wrong keys came from this address. Try again in {}.",
            human_wait(message.rsplit(' ').next().unwrap_or_default())
        )
    } else if message.contains("missing management key") {
        "Enter the management key.".into()
    } else if status == StatusCode::UNAUTHORIZED {
        "That key is not right. Use the plain text you set as management.secret-key: the server replaces it in config.yaml with a hash on first start.".into()
    } else {
        message.into()
    }
}

/// A Go duration such as `29m59s` or `1h0m0s`, rounded up to whole minutes, in words.
fn human_wait(go: &str) -> String {
    let (mut secs, mut n) = (0u64, 0u64);
    for c in go.chars() {
        match c {
            '0'..='9' => n = n * 10 + u64::from(c as u8 - b'0'),
            'h' => (secs, n) = (secs + n * 3600, 0),
            'm' => (secs, n) = (secs + n * 60, 0),
            's' => (secs, n) = (secs + n, 0),
            _ => {}
        }
    }
    let minutes = secs.div_ceil(60).max(1);
    if minutes == 1 {
        "1 minute".into()
    } else {
        format!("{minutes} minutes")
    }
}

/// A dashboard path to return to after signing in: relative to `/dashboard/`, naming a
/// screen, with an optional query. Anything else (absolute, protocol-relative, a
/// scheme, `..`, an action path) is refused, so the value can only ever lead back into
/// the dashboard.
pub(crate) fn safe_next(raw: &str) -> Option<String> {
    const SCREENS: [&str; 6] = ["activity", "usage", "accounts", "tools", "settings", "add-account"];
    const ACTIONS: [(&str, &str); 8] = [
        ("activity", "watch"),
        ("activity", "setup"),
        ("activity", "error-logs"),
        ("accounts", "batch"),
        ("accounts", "check-all"),
        ("tools", "keys"),
        ("tools", "address"),
        ("settings", "config.yaml"),
    ];
    let (path, query) = raw.split_once('?').map_or((raw, None), |(p, q)| (p, Some(q)));
    let ok_char = |c: char| c.is_ascii_alphanumeric() || "-._~%".contains(c);
    let segments: Vec<&str> = path.split('/').collect();
    let valid = !raw.is_empty()
        && raw.len() <= 512
        && !raw.contains(['\\', '#', ':'])
        && !raw.contains("..")
        && (1..=2).contains(&segments.len())
        && SCREENS.contains(&segments[0])
        && segments.iter().skip(1).all(|s| !s.is_empty() && s.chars().all(ok_char))
        && !ACTIONS
            .iter()
            .any(|(screen, action)| segments[0] == *screen && segments.get(1) == Some(action))
        && query.is_none_or(|q| q.chars().all(|c| ok_char(c) || "=&+".contains(c)))
        && !(segments[0] == "add-account" && segments.len() > 1);
    if !valid {
        return None;
    }
    // Details are numbered per session (`open`, and `log` that reads one's request log):
    // after signing in again the same number names another record, so they are dropped.
    // Filters and the screen stay.
    let kept: Vec<(String, String)> = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .filter(|(k, _)| !SESSION_LOCAL.contains(&k.as_str()))
        .collect();
    if kept.is_empty() {
        return Some(path.to_owned());
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(kept)
        .finish();
    Some(format!("{path}?{query}"))
}

/// Query parameters that name records by this session's own numbering.
const SESSION_LOCAL: [&str; 3] = ["open", "log", "fragment"];

/// Where a request came from, as a return path: its screen and query, with the refresh
/// flag dropped, trimmed to the screen an action path belongs to.
fn return_path(uri: &Uri) -> Option<String> {
    let rest = uri.path().strip_prefix("/dashboard/")?;
    let mut segments: Vec<&str> = rest.split('/').take(2).collect();
    let query: Vec<(String, String)> = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .filter(|(k, _)| k != "fragment")
        .collect();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    loop {
        let path = segments.join("/");
        let candidate = if query.is_empty() {
            path
        } else {
            format!("{path}?{query}")
        };
        if let Some(ok) = safe_next(&candidate) {
            return Some(ok);
        }
        if segments.len() <= 1 {
            return None;
        }
        segments.pop();
    }
}

/// A browser marks a same-origin request; a request from another site, or one with
/// neither header, is refused.
fn same_origin(headers: &HeaderMap, uri: &Uri) -> bool {
    match headers.get("sec-fetch-site") {
        Some(v) => v.as_bytes().eq_ignore_ascii_case(b"same-origin"),
        None => headers
            .get(header::ORIGIN)
            .is_some_and(|o| crate::gateway::access::same_origin(o.as_bytes(), headers, uri)),
    }
}

fn bare_ctx(state: &Arc<Management>, req: &Request) -> Ctx {
    Ctx {
        state: state.clone(),
        session: None,
        root: root_of(req.uri()),
        query: Form::parse(req.uri().query().unwrap_or_default().as_bytes()),
        theme: theme_of(req.headers()),
        fragment: false,
    }
}

/// The gates before any session or key: the control panel setting, availability and the
/// remote and secret rules of the Management API.
fn gates(state: &Arc<Management>, req: &Request) -> Result<(), Box<Response>> {
    let cfg = state.rt.config();
    if cfg.management.disable_control_panel {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    if !state.routes_enabled() {
        return Err(refusal(
            state,
            req,
            StatusCode::NOT_FOUND,
            "remote management key not set",
        ));
    }
    let (_, local) = client(state, req);
    if let Err((status, message)) = state.admits(&cfg, local) {
        return Err(refusal(state, req, status, &message));
    }
    Ok(())
}

fn refusal(state: &Arc<Management>, req: &Request, status: StatusCode, message: &str) -> Box<Response> {
    let ctx = bare_ctx(state, req);
    let text = help(status, message);
    Box::new(html_response(
        status,
        document(
            &ctx,
            "Dashboard unavailable",
            Nav::None,
            None,
            html! { main.gate { div.gate-box { h1 { "cliproxy" } (notice("bad", html! { (text) })) } } },
        ),
    ))
}

/// Authenticates a dashboard request and, for a form, checks its origin and CSRF token.
pub(crate) async fn begin(state: &Arc<Management>, req: Request) -> Result<(Ctx, Form), Box<Response>> {
    gates(state, &req)?;
    let mut ctx = bare_ctx(state, &req);
    ctx.fragment = ctx.query.get("fragment") == "1";
    let get = super::is_get(req.method());
    let session = session_of(state, req.headers());
    let Some(session) = session else {
        let next = return_path(req.uri());
        let to = match &next {
            Some(next) => format!("{}?next={}", ctx.to("sign-in"), super::model::url_component(next)),
            None => ctx.to("sign-in"),
        };
        // The refresh script and fetches get a bare 401 and reload; a page asks to
        // sign in and comes back; signing out needs nothing more; a form says nothing
        // was sent.
        return Err(Box::new(
            if ctx.fragment || req.headers().contains_key("x-dashboard-fetch") {
                StatusCode::UNAUTHORIZED.into_response()
            } else if get {
                see_other(&to)
            } else if req.uri().path() == "/dashboard/sign-out" {
                see_other(&ctx.to("sign-in"))
            } else {
                ended(&ctx, next.as_deref())
            },
        ));
    };
    ctx.session = Some(session.clone());
    if get {
        return Ok((ctx, Form::default()));
    }
    if !same_origin(req.headers(), req.uri()) {
        return Err(forbidden(
            &ctx,
            "The dashboard refuses a form sent from another website.",
        ));
    }
    let body = match axum::body::to_bytes(req.into_body(), MAX_FORM).await {
        Ok(b) => b,
        Err(_) => return Err(Box::new(StatusCode::PAYLOAD_TOO_LARGE.into_response())),
    };
    let form = Form::parse(&body);
    if !session.csrf_ok(form.get("_csrf")) {
        return Err(forbidden(
            &ctx,
            "This form is out of date. Reload the page and try again.",
        ));
    }
    Ok((ctx, form))
}

/// The sign-in page for a form sent after its session ended.
fn ended(ctx: &Ctx, next: Option<&str>) -> Response {
    html_response(
        StatusCode::UNAUTHORIZED,
        document(
            ctx,
            "Sign in",
            Nav::None,
            None,
            sign_in_form(
                ctx,
                "",
                Some("Your session ended. Nothing was submitted. Sign in and try again."),
                next,
            ),
        ),
    )
}

/// [`begin`] for a multipart form: the token travels in the form, so the body is read
/// whole and the caller gets its bytes.
pub(crate) async fn begin_multipart(
    state: &Arc<Management>,
    req: Request,
) -> Result<(Ctx, String, Bytes), Box<Response>> {
    gates(state, &req)?;
    let ctx = bare_ctx(state, &req);
    let Some(session) = session_of(state, req.headers()) else {
        return Err(Box::new(ended(&ctx, return_path(req.uri()).as_deref())));
    };
    let ctx = Ctx {
        session: Some(session.clone()),
        ..ctx
    };
    if !same_origin(req.headers(), req.uri()) {
        return Err(forbidden(
            &ctx,
            "The dashboard refuses a form sent from another website.",
        ));
    }
    let content_type = super::header_str(req.headers(), "content-type").to_owned();
    let body = axum::body::to_bytes(req.into_body(), MAX_FORM)
        .await
        .map_err(|_| Box::new(StatusCode::PAYLOAD_TOO_LARGE.into_response()))?;
    let token = crate::gateway::management::multipart::form(&content_type, &body)
        .ok()
        .and_then(|(_, fields)| fields.get("_csrf").and_then(|v| v.first()).cloned())
        .unwrap_or_default();
    if !session.csrf_ok(&token) {
        return Err(forbidden(
            &ctx,
            "This form is out of date. Reload the page and try again.",
        ));
    }
    Ok((ctx, content_type, body))
}

fn forbidden(ctx: &Ctx, text: &str) -> Box<Response> {
    Box::new(html_response(
        StatusCode::FORBIDDEN,
        document(
            &Ctx {
                session: None,
                state: ctx.state.clone(),
                root: ctx.root.clone(),
                query: Form::default(),
                theme: ctx.theme,
                fragment: false,
            },
            "Refused",
            Nav::None,
            None,
            html! { main.gate { div.gate-box { h1 { "cliproxy" } (notice("bad", html! { (text) })) p { a href={ (ctx.root) "activity" } { "Back to the dashboard" } } } } },
        ),
    ))
}

/// The live session the request's cookie names, under the runtime's current key.
fn session_of(state: &Management, headers: &HeaderMap) -> Option<Arc<Session>> {
    let id = session::cookie(headers, session::COOKIE)?;
    state.dashboard.sessions.get(id, || super::current_key(&state.rt))
}

/// `/dashboard/ping`: keeps a session alive while a long edit is typed (the script
/// calls it while a draft form holds unsubmitted text). 204, or 401 once it ended.
pub(crate) async fn ping(State(state): State<Arc<Management>>, req: Request) -> Response {
    match begin(&state, req).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        // Not a page: no sign-in redirect for the script to follow.
        Err(r) if r.status() == StatusCode::SEE_OTHER => StatusCode::UNAUTHORIZED.into_response(),
        Err(r) => *r,
    }
}

/// `/dashboard/`: the first screen, or sign-in.
pub(crate) async fn home(State(state): State<Arc<Management>>, req: Request) -> Response {
    match begin(&state, req).await {
        Ok(_) => see_other("activity"),
        Err(r) => *r,
    }
}

fn sign_in_form(ctx: &Ctx, error: &str, note: Option<&str>, next: Option<&str>) -> maud::Html {
    html! {
        main.gate {
            form.gate-box method="post" action={ (ctx.root) "sign-in" } {
                h1 { "cliproxy" }
                // Every message in one place: below the heading, above the field.
                @if let Some(note) = note { (notice("warn", html! { (note) })) }
                @if !error.is_empty() {
                    p.notice.bad.small role="alert" #signin-error { span.dot.bad {} span { (error) } }
                }
                @if let Some(next) = next { input type="hidden" name="next" value=(next); }
                // A hidden user name keeps password managers from guessing one.
                input type="text" name="username" value="management" autocomplete="username" hidden;
                label.field {
                    "Management key"
                    input type="password" name="key" autocomplete="current-password" required autofocus
                        aria-invalid=[(!error.is_empty()).then_some("true")]
                        aria-describedby=[(!error.is_empty()).then_some("signin-error")];
                }
                button.btn.primary type="submit" { "Sign in" }
                p.small.muted { "The server keeps your session in memory. Signing out, a restart or a new management key ends it." }
            }
        }
    }
}

pub(crate) async fn sign_in_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    if let Err(r) = gates(&state, &req) {
        return *r;
    }
    let ctx = bare_ctx(&state, &req);
    let next = safe_next(ctx.q("next"));
    if session_of(&state, req.headers()).is_some() {
        return see_other(next.as_deref().unwrap_or("activity"));
    }
    let mut response = html_response(
        StatusCode::OK,
        document(
            &ctx,
            "Sign in",
            Nav::None,
            None,
            sign_in_form(&ctx, "", None, next.as_deref()),
        ),
    );
    // A stale cookie from an ended session goes, under the same default scope.
    if session::cookie(req.headers(), session::COOKIE).is_some() {
        response
            .headers_mut()
            .insert(header::SET_COOKIE, session::expired_cookie(super::secure(&state, &req)));
    }
    response
}

pub(crate) async fn sign_in(State(state): State<Arc<Management>>, req: Request) -> Response {
    let cfg = state.rt.config();
    if cfg.management.disable_control_panel {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !state.routes_enabled() {
        return *refusal(&state, &req, StatusCode::NOT_FOUND, "remote management key not set");
    }
    let ctx = bare_ctx(&state, &req);
    // Refused before the key is read, so a website cannot spend this address's attempts.
    if crate::gateway::management::from_another_website(&req) || !same_origin(req.headers(), req.uri()) {
        return *forbidden(&ctx, "The dashboard refuses a sign-in sent from another website.");
    }
    let (ip, local) = client(&state, &req);
    let secure = super::secure(&state, &req);
    let body = match axum::body::to_bytes(req.into_body(), MAX_SIGN_IN).await {
        Ok(b) => b,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let form = Form::parse(&body);
    let key = form.get("key");
    let next = safe_next(form.get("next"));
    match state.authenticate_key_against(&ip, local, key.as_bytes()).await {
        Ok(checked) => {
            // Bound to the key that was checked; refused if the runtime holds another.
            let authenticated = session::key_fingerprint(&checked.management.secret_key);
            let created = state
                .dashboard
                .sessions
                .create(authenticated, || super::current_key(&state.rt));
            let Some((id, _)) = created else {
                return html_response(
                    StatusCode::CONFLICT,
                    document(
                        &ctx,
                        "Sign in",
                        Nav::None,
                        None,
                        sign_in_form(
                            &ctx,
                            "The management key changed while you signed in. Sign in with the current key.",
                            None,
                            next.as_deref(),
                        ),
                    ),
                );
            };
            let mut response = see_other(next.as_deref().unwrap_or("activity"));
            response
                .headers_mut()
                .insert(header::SET_COOKIE, session::session_cookie(&id, secure));
            response
        }
        Err((status, message)) => html_response(
            status,
            document(
                &ctx,
                "Sign in",
                Nav::None,
                None,
                sign_in_form(&ctx, &help(status, &message), None, next.as_deref()),
            ),
        ),
    }
}

/// Asks before signing out would discard unsaved drafts.
pub(crate) async fn sign_out_page(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (ctx, _) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let drafts: Vec<String> = ctx
        .session()
        .state()
        .editors
        .iter()
        .filter(|(_, e)| e.draft.unsaved())
        .map(|(path, e)| {
            let n = e.draft.versions.len();
            format!(
                "{path}{}",
                match n {
                    0 => String::new(),
                    1 => ", with an earlier version".into(),
                    n => format!(", with {n} earlier versions"),
                }
            )
        })
        .collect();
    let main = html! {
        div.page.narrow {
            div.head { h1 { "Sign out and discard unsaved changes?" } }
            div.stack {
                p { "Signing out ends this session, including " (if drafts.len() == 1 { "an unsaved draft".to_owned() } else { format!("{} unsaved drafts", drafts.len()) }) ":" }
                ul.bullets { @for d in &drafts { li.mono { (d) } } }
                p.small.muted { "Nothing has been written to the server." }
                div.row {
                    a.btn.primary href={ (ctx.root) "settings/config" } autofocus { "Keep editing" }
                    (super::action_button(&ctx, &ctx.to("sign-out"), html! { "Discard and sign out" }, "danger", &[("confirm", "1")]))
                }
            }
        }
    };
    let badge = super::activity::badge(&ctx).await;
    html_response(StatusCode::OK, document(&ctx, "Sign out", Nav::None, badge, main))
}

pub(crate) async fn sign_out(State(state): State<Arc<Management>>, req: Request) -> Response {
    let secure = super::secure(&state, &req);
    let id = session::cookie(req.headers(), session::COOKIE).map(str::to_owned);
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let unsaved = ctx.session().state().editors.values().any(|e| e.draft.unsaved());
    if unsaved && form.get("confirm") != "1" {
        return see_other(&ctx.to("sign-out"));
    }
    // Sign-ins this session left waiting are cancelled with it.
    let logins: Vec<String> = ctx.session().state().logins.values().map(|l| l.state.clone()).collect();
    for login in logins {
        let uri = format!(
            "/v8/management/oauth/session?state={}",
            super::model::url_component(&login)
        );
        super::data::call(
            &state,
            crate::gateway::management::oauth::cancel,
            Method::DELETE,
            &uri,
            None,
            axum::body::Body::empty(),
        )
        .await;
    }
    if let Some(id) = id {
        state.dashboard.sessions.remove(&id);
    }
    let mut response = see_other(&ctx.to("sign-in"));
    response
        .headers_mut()
        .insert(header::SET_COOKIE, session::expired_cookie(secure));
    response
}

/// Appearance: dark (default), light or the system's choice, kept in a cookie.
pub(crate) async fn theme(State(state): State<Arc<Management>>, req: Request) -> Response {
    let secure = super::secure(&state, &req);
    let (ctx, form) = match begin(&state, req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(theme) = Theme::parse(form.get("theme")) else {
        return ctx.done("settings", "Unknown theme.", true);
    };
    let mut response = ctx.done("settings", "", false);
    let secure = if secure { "; Secure" } else { "" };
    if let Ok(v) = HeaderValue::try_from(format!(
        "{}={}; Max-Age=31536000; HttpOnly; SameSite=Strict{secure}",
        session::THEME_COOKIE,
        theme.name()
    )) {
        response.headers_mut().insert(header::SET_COOKIE, v);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_climb_to_the_dashboard() {
        let root = |p: &str| root_of(&p.parse().unwrap());
        assert_eq!(root("/dashboard/activity"), "");
        assert_eq!(root("/dashboard/settings/keys"), "../");
        assert_eq!(root("/dashboard/add-account/x/cancel"), "../../");
        assert_eq!(root("/dashboard/"), "");
    }

    #[test]
    fn return_paths_stay_inside_the_dashboard() {
        for ok in [
            "activity",
            "activity/server?kind=problems",
            "accounts/abc%20d",
            "settings/keys?provider=xai",
            "usage?period=7d",
        ] {
            assert_eq!(safe_next(ok).as_deref(), Some(ok), "{ok}");
        }
        for bad in [
            "",
            "//evil.example",
            "/dashboard/activity",
            "https://evil.example",
            "javascript:alert(1)",
            "../v8/management/config",
            "activity/../../x",
            "accounts/a/b",
            "nowhere",
            "activity/watch",
            "tools/address",
            "add-account/0123",
            "activity\\evil",
            "activity#x",
        ] {
            assert_eq!(safe_next(bad), None, "{bad}");
        }
        let path = |p: &str| return_path(&p.parse().unwrap());
        assert_eq!(path("/dashboard/accounts/k/enable").as_deref(), Some("accounts/k"));
        assert_eq!(
            path("/dashboard/activity?fragment=1&span=60").as_deref(),
            Some("activity?span=60")
        );
        assert_eq!(
            path("/dashboard/activity?span=60&open=3&log=1").as_deref(),
            Some("activity?span=60")
        );
        assert_eq!(
            path("/dashboard/activity/server?open=7&kind=problems").as_deref(),
            Some("activity/server?kind=problems")
        );
        assert_eq!(safe_next("activity?open=2").as_deref(), Some("activity"));
        assert_eq!(path("/dashboard/add-account/upload").as_deref(), Some("add-account"));
        assert_eq!(path("/dashboard/activity/watch").as_deref(), Some("activity"));
        assert_eq!(
            path("/dashboard/settings/config/write").as_deref(),
            Some("settings/config")
        );
        assert_eq!(human_wait("29m59s"), "30 minutes");
        assert_eq!(human_wait("1h0m0s"), "60 minutes");
        assert_eq!(human_wait("12s"), "1 minute");
    }

    #[test]
    fn forms_parse_repeated_fields() {
        let f = Form::parse(b"k=a&k=b&_csrf=t&x=%2F");
        assert_eq!(f.all("k"), ["a", "b"]);
        assert_eq!(f.get("x"), "/");
        assert_eq!(f.get("missing"), "");
    }
}
