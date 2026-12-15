//! Management access control, ported from Go's `Handler.Middleware` and
//! `AuthenticateManagementKey` (internal/api/handlers/management/handler.go), the
//! availability gate (internal/api/server_management.go, server_reload.go) and the
//! global CORS middleware (internal/api/server_middleware.go).
//!
//! Order: availability (404, empty body) -> a browser request from another website
//! (403, never counted; cliproxy-rs only) -> version headers -> active ban (403) ->
//! remote policy (403) -> missing secret (403) -> missing key (401, not counted, where
//! Go counts it) -> local password -> MANAGEMENT_PASSWORD -> bcrypt (401, counted).
//! The fifth counted failure bans the client IP for 30 minutes, so only wrong keys can
//! ban an address (docs/DIFFERENCES-FROM-GO.md). "Local" means the client IP text is
//! exactly `127.0.0.1` or `::1`, after trusted-proxy resolution.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::config::{Config, TrustedProxies, go_trim_space};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use super::{Management, json_error};

const MAX_FAILURES: u32 = 5;
const BAN: Duration = Duration::from_secs(30 * 60);
/// Go `attemptCleanupInterval`.
pub(super) const PURGE_EVERY: Duration = Duration::from_secs(3600);
const MAX_IDLE: Duration = Duration::from_secs(2 * 3600);

pub const VERSION: &str = concat!("cliproxy-rs-", env!("CARGO_PKG_VERSION"));
const COMMIT: &str = match option_env!("CPA_COMMIT") {
    Some(v) => v,
    None => "none",
};
const BUILD_DATE: &str = match option_env!("CPA_BUILD_DATE") {
    Some(v) => v,
    None => "unknown",
};
/// Go `pluginhost.SupportPluginHeaderValue`: "1" only for cgo builds that can load
/// native plugins. Native plugins are removed, so this build reports "0", as Go's
/// non-cgo builds do, and dashboards hide their plugin controls.
const SUPPORT_PLUGIN: &str = "0";

const EXPOSED_HEADERS: &str = "X-CPA-TRACE-ID, X-CPA-VERSION, X-CPA-COMMIT, X-CPA-BUILD-DATE, \
X-CPA-SUPPORT-PLUGIN, X-CPA-HOME-VERSION, X-CPA-HOME-BUILD-DATE, X-SERVER-VERSION, \
X-SERVER-BUILD-DATE, Location, Retry-After, ETag, X-Request-Id, OpenAI-Request-Id";

struct Attempt {
    count: u32,
    blocked_until: Option<Instant>,
    last_activity: Instant,
}

struct Attempts {
    by_ip: HashMap<String, Attempt>,
}

pub(crate) struct Access {
    /// Raw bytes, as Go keeps arbitrary environment strings.
    env_secret: Vec<u8>,
    local_password: String,
    /// The standalone TUI's local password counts as a configured secret for loopback
    /// clients.
    local_secret: bool,
    /// Startup-only, as gin's `SetTrustedProxies` is called once in `NewServer`.
    trusted: TrustedProxies,
    enabled: AtomicBool,
    attempts: Mutex<Attempts>,
    warned_untrusted_forwarding: AtomicBool,
}

/// An environment value as Go reads it: raw bytes.
fn env_bytes(key: &str) -> Vec<u8> {
    let Some(value) = std::env::var_os(key) else {
        return Vec::new();
    };
    std::os::unix::ffi::OsStringExt::into_vec(value)
}

/// Go `startAttemptCleanup`: an hourly purge for as long as the management state
/// lives. Without a Tokio runtime (synchronous callers) there is no timer.
pub(super) fn start_purge(state: &std::sync::Arc<Management>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let state = std::sync::Arc::downgrade(state);
    runtime.spawn(async move {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + PURGE_EVERY, PURGE_EVERY);
        loop {
            ticks.tick().await;
            let Some(state) = state.upgrade() else { return };
            state.access.purge_stale(Instant::now());
        }
    });
}

impl Access {
    pub(crate) fn new(cfg: &Config, options: super::Options) -> Self {
        // Go: os.LookupEnv + TrimSpace; empty means unset.
        let raw: Vec<u8> = match options.management_password {
            Some(value) => value.into_bytes(),
            None => env_bytes("MANAGEMENT_PASSWORD"),
        };
        let env_secret = go_trim_space(&raw).to_vec();
        let local_password = options.local_password;
        let local_secret = options.standalone && !local_password.is_empty();
        let enabled = !cfg.management.secret_key.is_empty() || !env_secret.is_empty() || !local_password.is_empty();
        Self {
            env_secret,
            local_password,
            local_secret,
            trusted: TrustedProxies::new(&cfg.trusted_proxies),
            enabled: AtomicBool::new(enabled),
            attempts: Mutex::new(Attempts { by_ip: HashMap::new() }),
            warned_untrusted_forwarding: AtomicBool::new(false),
        }
    }

    /// Go's reload rule: MANAGEMENT_PASSWORD keeps routes on; otherwise availability
    /// follows the config secret alone. A `--password` that enabled routes at startup
    /// no longer counts after the first reload, exactly as in server_reload.go, except
    /// in the standalone TUI.
    pub(crate) fn config_published(&self, cfg: &Config) {
        let enabled = !self.env_secret.is_empty() || !cfg.management.secret_key.is_empty() || self.local_secret;
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    pub(crate) fn available(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub(crate) fn client_ip(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
        let ip = self
            .trusted
            .client_ip(peer, |name| headers.get(name).map(HeaderValue::as_bytes));
        // Go trusts no proxy by default, so a local reverse proxy or tunnel (for example
        // cloudflared on loopback) makes every client local. Keep Go's decision but say
        // so once; the fix is `server.trusted-proxies: [127.0.0.1, "::1"]` and a restart.
        if (ip == "127.0.0.1" || ip == "::1")
            && ["X-Forwarded-For", "X-Real-IP", "CF-Connecting-IP"]
                .iter()
                .any(|h| headers.contains_key(*h))
            && !self.warned_untrusted_forwarding.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                "management request from a loopback proxy carries forwarding headers; it is treated as \
                 local. Set server.trusted-proxies to the proxy address and restart to use the client address"
            );
        }
        ip
    }

    /// `X-Forwarded-Proto: https` (its first value, ASCII case-insensitive) from a peer
    /// in `server.trusted-proxies`. The header of any other peer is ignored: a client
    /// could send it to anyone.
    pub(crate) fn forwarded_https(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> bool {
        self.trusted_peer(peer)
            && headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
    }

    /// A peer in `server.trusted-proxies` (a zoned IPv6 peer never is).
    pub(crate) fn trusted_peer(&self, peer: Option<SocketAddr>) -> bool {
        peer.filter(|p| !matches!(p, SocketAddr::V6(v6) if v6.scope_id() != 0))
            .is_some_and(|p| self.trusted.contains(p.ip().to_canonical()))
    }

    fn attempts(&self) -> std::sync::MutexGuard<'_, Attempts> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Go `purgeStaleAttempts`: drops records idle longer than two hours unless still
    /// banned. Runs from the hourly timer [`start_purge`] installs.
    pub(super) fn purge_stale(&self, now: Instant) {
        self.attempts().by_ip.retain(|_, a| {
            a.blocked_until.is_some_and(|until| now < until) || now.duration_since(a.last_activity) <= MAX_IDLE
        });
    }

    fn fail(&self, ip: &str) {
        let now = Instant::now();
        let mut attempts = self.attempts();
        let entry = attempts.by_ip.entry(ip.to_owned()).or_insert(Attempt {
            count: 0,
            blocked_until: None,
            last_activity: now,
        });
        entry.count += 1;
        entry.last_activity = now;
        if entry.count >= MAX_FAILURES {
            entry.blocked_until = Some(now + BAN);
            entry.count = 0;
        }
    }

    fn reset(&self, ip: &str) {
        if let Some(entry) = self.attempts().by_ip.get_mut(ip) {
            entry.count = 0;
            entry.blocked_until = None;
        }
    }

    /// The remote policy, then a configured secret: the checks of [`Self::authenticate`]
    /// after the ban and before the key. The dashboard applies them to every signed-in
    /// request, so turning remote management off or removing the secret takes effect at
    /// once.
    pub(crate) fn admits(&self, cfg: &Config, local: bool) -> Result<(), (StatusCode, String)> {
        let allow_remote = cfg.management.allow_remote || !self.env_secret.is_empty();
        if !local && !allow_remote {
            return Err((StatusCode::FORBIDDEN, "remote management disabled".into()));
        }
        if cfg.management.secret_key.is_empty() && self.env_secret.is_empty() && !(local && self.local_secret) {
            return Err((StatusCode::FORBIDDEN, "remote management key not set".into()));
        }
        Ok(())
    }

    /// Go `AuthenticateManagementKey`. The error is the status and `error` text.
    pub(crate) async fn authenticate(
        &self,
        cfg: &Config,
        ip: &str,
        local: bool,
        provided: &[u8],
    ) -> Result<(), (StatusCode, String)> {
        {
            let now = Instant::now();
            let mut attempts = self.attempts();
            if let Some(entry) = attempts.by_ip.get_mut(ip)
                && let Some(until) = entry.blocked_until
            {
                if now < until {
                    let remaining = go_duration_seconds(until - now);
                    return Err((
                        StatusCode::FORBIDDEN,
                        format!("IP banned due to too many failed attempts. Try again in {remaining}"),
                    ));
                }
                entry.blocked_until = None;
                entry.count = 0;
            }
        }
        self.admits(cfg, local)?;
        let secret = cfg.management.secret_key.clone();
        // Go counts a missing key too; here only a wrong key does, so a request any page
        // or RESP client can send without a key cannot lock out the dashboard.
        if provided.is_empty() {
            return Err((StatusCode::UNAUTHORIZED, "missing management key".into()));
        }
        let matches = |want: &[u8]| !want.is_empty() && bool::from(want.ct_eq(provided));
        if (local && matches(self.local_password.as_bytes())) || matches(&self.env_secret) {
            self.reset(ip);
            return Ok(());
        }
        let candidate = provided.to_vec();
        let valid = !secret.is_empty()
            && tokio::task::spawn_blocking(move || bcrypt::verify(candidate, &secret).unwrap_or(false))
                .await
                .unwrap_or(false);
        if !valid {
            self.fail(ip);
            return Err((StatusCode::UNAUTHORIZED, "invalid management key".into()));
        }
        self.reset(ip);
        Ok(())
    }
}

/// `Duration.Round(time.Second).String()` for non-negative whole seconds.
fn go_duration_seconds(d: Duration) -> String {
    let secs = (d.as_nanos() + 500_000_000) / 1_000_000_000;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

/// `Authorization: Bearer <key>` (scheme case-insensitive, value untrimmed), any
/// other Authorization value verbatim, then `X-Management-Key`. First values only.
fn provided_key(headers: &HeaderMap) -> &[u8] {
    let auth = headers
        .get(header::AUTHORIZATION)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    let key = match auth.iter().position(|&b| b == b' ') {
        Some(i) if auth[..i].eq_ignore_ascii_case(b"bearer") => &auth[i + 1..],
        _ => auth,
    };
    if key.is_empty() {
        headers
            .get("X-Management-Key")
            .map(HeaderValue::as_bytes)
            .unwrap_or_default()
    } else {
        key
    }
}

fn version_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("X-CPA-VERSION", VERSION),
        ("X-CPA-COMMIT", COMMIT),
        ("X-CPA-BUILD-DATE", BUILD_DATE),
        ("X-CPA-SUPPORT-PLUGIN", SUPPORT_PLUGIN),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

pub(crate) fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// Go `managementAvailabilityMiddleware` alone (the OAuth callback routes).
pub(crate) async fn available(State(state): State<Arc<Management>>, req: Request, next: Next) -> Response {
    if !state.access.available() {
        return not_found();
    }
    next.run(req).await
}

/// Availability plus `Handler.Middleware`, applied per matched route and method.
pub(crate) async fn guard(State(state): State<Arc<Management>>, req: Request, next: Next) -> Response {
    if !state.access.available() {
        return not_found();
    }
    if from_another_website(&req) {
        let mut response = json_error(
            StatusCode::FORBIDDEN,
            "management requests from another website are refused",
        );
        version_headers(response.headers_mut());
        return response;
    }
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = state.access.client_ip(peer, req.headers());
    let local = ip == "127.0.0.1" || ip == "::1";
    let provided = provided_key(req.headers()).to_vec();
    let cfg = state.rt.config();
    let mut response = match state.access.authenticate(&cfg, &ip, local, &provided).await {
        Ok(()) => next.run(req).await,
        Err((status, message)) => json_error(status, &message),
    };
    version_headers(response.headers_mut());
    response
}

/// A browser request from another website, refused before authentication so it never
/// counts towards a ban. The browser's `Sec-Fetch-Site` decides when present, since a
/// reverse proxy may rewrite `Host`; without it, an `Origin` must name the request's
/// own host. A request with neither (curl, the TUI, a script) is not a website's.
pub(crate) fn from_another_website(req: &Request) -> bool {
    let headers = req.headers();
    match headers.get("sec-fetch-site") {
        Some(_) => crate::gateway::access::cross_site(headers),
        None => headers
            .get(header::ORIGIN)
            .is_some_and(|o| !crate::gateway::access::same_origin(o.as_bytes(), headers, req.uri())),
    }
}

/// The `Access-Control-Allow-Origin` a request's response carries, if any.
#[derive(Clone)]
pub(crate) struct Cors(Option<HeaderValue>);

impl Cors {
    /// Go grants every origin (`*`). cliproxy-rs grants none on management and dashboard
    /// routes, and
    /// in the keyless local-only mode only a loopback origin the access check admits,
    /// echoed back (docs/DIFFERENCES-FROM-GO.md "CORS").
    fn of(rt: &crate::runtime::Runtime, req: &Request) -> Self {
        let path = super::percent_decode(req.uri().path());
        let management = ["/v0/management", "/v8/management", "/dashboard", "/management.html"]
            .iter()
            .any(|base| {
                path.strip_prefix(base)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            });
        Self(if management {
            None
        } else if crate::gateway::access::local_only(rt, &rt.config()) {
            req.headers()
                .get(header::ORIGIN)
                .filter(|_| crate::gateway::access::refuse_request(req).is_none())
                .cloned()
        } else {
            Some(HeaderValue::from_static("*"))
        })
    }
}

/// Go's global CORS middleware: every OPTIONS request ends with 204 before routing or
/// authentication, and responses carry the CORS headers [`Cors::of`] allows.
pub async fn cors(State(rt): State<Arc<crate::runtime::Runtime>>, mut req: Request, next: Next) -> Response {
    let cors = Cors::of(&rt, &req);
    req.extensions_mut().insert(cors.clone());
    let mut preflight = None;
    let mut response = if req.method() == Method::OPTIONS {
        preflight = Some(preflight_allow_headers(req.headers()));
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    if response.status() == StatusCode::NOT_FOUND {
        // axum adds `Allow` to method fallbacks; gin's NoRoute 404 has none.
        response.headers_mut().remove(header::ALLOW);
    }
    cors_headers(&mut response, &cors);
    if let Some(allow) = preflight.filter(|_| cors.0.is_some()) {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allow);
    }
    response
}

/// Request headers that `Access-Control-Allow-Headers` names on every response, in
/// Go v8.0.67's order (`corsAllowedRequestHeaders`, upstream 058b803b). Fetch
/// classifies `Authorization` as a CORS non-wildcard request-header name, so a `*`
/// never covers it in a preflight
/// (<https://fetch.spec.whatwg.org/#cors-preflight-fetch>, steps 7.6 and 7.7).
const ALLOWED_REQUEST_HEADERS: &str =
    "Authorization, Content-Type, X-Api-Key, X-Goog-Api-Key, Anthropic-Version, Anthropic-Beta";

/// The inner request-log snapshot must see CORS headers before axum framing.
/// Only [`cors`] answers a preflight, so the request-independent list is right here.
/// A response [`Cors`] grants nothing carries no CORS headers at all, including those a
/// handler set (the SSE helper's `*`, as in Go's handlers).
pub(crate) fn cors_headers(response: &mut Response, cors: &Cors) {
    let headers = response.headers_mut();
    let Some(origin) = &cors.0 else {
        for name in [
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            header::ACCESS_CONTROL_ALLOW_METHODS,
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            header::ACCESS_CONTROL_MAX_AGE,
        ] {
            headers.remove(name);
        }
        return;
    };
    // An echoed origin varies by request, so caches must key on it.
    if origin != "*" && !headers.get_all(header::VARY).iter().any(|v| v == "Origin") {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    for (name, value) in [
        ("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        ("Access-Control-Allow-Headers", ALLOWED_REQUEST_HEADERS),
        ("Access-Control-Expose-Headers", EXPOSED_HEADERS),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

/// Go v8.0.67 `corsAllowHeadersValue` for an OPTIONS request: the fixed list, then
/// each name from `Access-Control-Request-Headers` the list lacks, in Go's canonical
/// case. Echoing keeps arbitrary client headers allowed now that `*` is gone, with
/// the same origin (`*`) and no credentials. Go echoes only the first header line
/// and passes malformed names through; this reads every line and drops a name
/// that is not an HTTP token, which a browser could not have sent and which would
/// make the whole list unparsable to it. One pass with a hash set keeps the work
/// linear in the header size, which an unauthenticated client controls.
fn preflight_allow_headers(request: &HeaderMap) -> HeaderValue {
    let mut seen: std::collections::HashSet<header::HeaderName> = ALLOWED_REQUEST_HEADERS
        .split(", ")
        .map(|name| header::HeaderName::from_bytes(name.as_bytes()).expect("fixed token"))
        .collect();
    let mut out = String::from(ALLOWED_REQUEST_HEADERS);
    for line in request.get_all(header::ACCESS_CONTROL_REQUEST_HEADERS) {
        for raw in line.as_bytes().split(|&b| b == b',') {
            let raw = raw.trim_ascii();
            // `HeaderName` accepts exactly the RFC 9110 token bytes, case-folded.
            let Ok(name) = header::HeaderName::from_bytes(raw) else {
                continue;
            };
            if seen.insert(name) {
                out.push_str(", ");
                push_canonical(&mut out, raw);
            }
        }
    }
    HeaderValue::try_from(out).expect("joined HTTP tokens are a valid header value")
}

/// Go `http.CanonicalHeaderKey` for a valid token: upper case at the start and after
/// each `-`, lower case elsewhere. ASCII by definition of a token.
fn push_canonical(out: &mut String, token: &[u8]) {
    let mut upper = true;
    for &b in token {
        out.push(char::from(if upper {
            b.to_ascii_uppercase()
        } else {
            b.to_ascii_lowercase()
        }));
        upper = b == b'-';
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_only_expire_through_the_hourly_purge() {
        let cfg = Config::parse(
            "management:\n  secret-key: '$2a$04$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n",
        )
        .unwrap();
        let access = Access::new(&cfg, super::super::Options::default());
        for _ in 0..4 {
            access.fail("203.0.113.9");
        }
        access.fail("203.0.113.10");
        for _ in 0..5 {
            access.fail("198.51.100.1");
        }
        let count = |ip: &str| access.attempts().by_ip.get(ip).map(|a| a.count);
        // A purge within two hours of the last failure keeps every record.
        access.purge_stale(Instant::now() + MAX_IDLE - Duration::from_secs(60));
        assert_eq!(count("203.0.113.9"), Some(4));
        // Past the idle limit, idle records go; a ban still running stays.
        access.attempts().by_ip.get_mut("198.51.100.1").unwrap().blocked_until =
            Some(Instant::now() + MAX_IDLE + Duration::from_secs(600));
        access.purge_stale(Instant::now() + MAX_IDLE + Duration::from_secs(1));
        assert_eq!(count("203.0.113.9"), None);
        assert_eq!(count("203.0.113.10"), None);
        assert!(
            access.attempts().by_ip.contains_key("198.51.100.1"),
            "banned until +30m"
        );
        // The forgiven client starts a fresh count: no ban on its next failure.
        access.fail("203.0.113.9");
        assert_eq!(count("203.0.113.9"), Some(1));
        assert!(access.attempts().by_ip["203.0.113.9"].blocked_until.is_none());
    }

    /// Without a configured secret, Go refuses even the local password. The standalone
    /// TUI's password is accepted from loopback only, and keeps routes on after reloads.
    #[tokio::test]
    async fn standalone_local_password_works_without_a_secret() {
        let cfg = Config::parse("management:\n  allow-remote: true\n").unwrap();
        let options = |standalone| super::super::Options {
            local_password: "fake-local".into(),
            management_password: Some(String::new()),
            standalone,
            ..Default::default()
        };
        let plain = Access::new(&cfg, options(false));
        let refused = plain.authenticate(&cfg, "127.0.0.1", true, b"fake-local").await;
        assert_eq!(refused.unwrap_err().1, "remote management key not set");
        plain.config_published(&cfg);
        assert!(!plain.available());

        let access = Access::new(&cfg, options(true));
        assert!(
            access
                .authenticate(&cfg, "127.0.0.1", true, b"fake-local")
                .await
                .is_ok()
        );
        let wrong = access.authenticate(&cfg, "127.0.0.1", true, b"wrong").await;
        assert_eq!(wrong.unwrap_err().1, "invalid management key");
        let remote = access.authenticate(&cfg, "203.0.113.9", false, b"fake-local").await;
        assert_eq!(remote.unwrap_err().1, "remote management key not set");
        access.config_published(&cfg);
        assert!(access.available());
    }

    #[test]
    // Product policy: Management access preserves operator timeout rounding and supported credential-header extraction; authorization policy is tested independently of framework wording.
    fn management_deadlines_round_half_up_to_seconds() {
        let cases = [
            (Duration::from_millis(1_799_400), "29m59s"),
            (Duration::from_millis(1_799_500), "30m0s"),
            (Duration::from_secs(1800), "30m0s"),
            (Duration::from_millis(400), "0s"),
            (Duration::from_secs(59), "59s"),
            (Duration::from_secs(3600), "1h0m0s"),
            (Duration::from_secs(3661), "1h1m1s"),
        ];
        for (d, want) in cases {
            assert_eq!(go_duration_seconds(d), want, "{d:?}");
        }
    }

    #[test]
    // Product policy: Management access preserves operator timeout rounding and supported credential-header extraction; authorization policy is tested independently of framework wording.
    fn management_keys_accept_supported_authorization_headers() {
        let get = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(*k, v.parse().unwrap());
            }
            String::from_utf8(provided_key(&h).to_vec()).unwrap()
        };
        assert_eq!(get(&[("authorization", "Bearer  k")]), " k");
        assert_eq!(get(&[("authorization", "bEaReR k")]), "k");
        assert_eq!(
            get(&[("authorization", "Basic k"), ("x-management-key", "m")]),
            "Basic k"
        );
        assert_eq!(get(&[("authorization", "Bearer "), ("x-management-key", "m")]), "m");
        assert_eq!(
            get(&[("authorization", "Bearer a"), ("authorization", "Bearer b")]),
            "a"
        );
        assert_eq!(get(&[("authorization", "raw")]), "raw");
    }

    fn preflight(lines: &[&str]) -> String {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                HeaderValue::from_str(line).unwrap(),
            );
        }
        preflight_allow_headers(&headers).to_str().unwrap().to_owned()
    }

    /// A grant replaces whatever a handler set; no grant removes it, so the SSE helper's
    /// `*` never survives on a response the policy grants nothing.
    #[test]
    fn cors_policy_overrides_handler_set_headers() {
        let sse = || {
            let mut response = crate::gateway::respond::sse(axum::body::Body::empty());
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
            response
        };
        let mut denied = sse();
        cors_headers(&mut denied, &Cors(None));
        assert!(
            !denied
                .headers()
                .keys()
                .any(|name| name.as_str().starts_with("access-control-")),
            "{:?}",
            denied.headers()
        );
        let mut echoed = sse();
        cors_headers(
            &mut echoed,
            &Cors(Some(HeaderValue::from_static("http://localhost:3000"))),
        );
        let headers = echoed.headers();
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "http://localhost:3000");
        assert_eq!(headers[header::VARY], "Origin");
        let mut open = sse();
        cors_headers(&mut open, &Cors(Some(HeaderValue::from_static("*"))));
        assert_eq!(open.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(open.headers().get(header::VARY).is_none());
    }

    #[test]
    fn preflight_names_fixed_headers_then_echoes_new_ones_once() {
        assert_eq!(preflight(&[]), ALLOWED_REQUEST_HEADERS);
        // Known names, in any case, are not repeated; new names keep request order.
        assert_eq!(
            preflight(&["AUTHORIZATION,content-type, x-stainless-os ,X-STAINLESS-OS,x-b"]),
            format!("{ALLOWED_REQUEST_HEADERS}, X-Stainless-Os, X-B")
        );
        // Every request line counts; empty items and non-token names are dropped.
        assert_eq!(
            preflight(&["x-a,, ,bad name,b@d,\"q\"", "x-a, x-c"]),
            format!("{ALLOWED_REQUEST_HEADERS}, X-A, X-C")
        );
        // Go `CanonicalHeaderKey` on a valid token, including leading and doubled `-`.
        assert_eq!(
            preflight(&["-x--Y_z.9"]),
            format!("{ALLOWED_REQUEST_HEADERS}, -X--Y_z.9")
        );
    }

    #[test]
    fn preflight_echo_stays_linear_on_a_hostile_header() {
        // 40k repeats of one name and 10k distinct names: one hash set pass.
        let repeated = vec!["x-same"; 40_000].join(",");
        assert_eq!(preflight(&[&repeated]), format!("{ALLOWED_REQUEST_HEADERS}, X-Same"));
        let distinct: Vec<String> = (0..10_000).map(|i| format!("x-h{i}")).collect();
        let out = preflight(&[&distinct.join(",")]);
        assert_eq!(out.matches(", X-H").count(), 10_000);
        assert!(out.ends_with(", X-H9999"));
    }
}
