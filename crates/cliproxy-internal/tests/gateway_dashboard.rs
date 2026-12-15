//! The server-rendered dashboard over a served gateway with a private auth-dir, a local
//! history store and no provider traffic: sign-in and its management-key rules, session
//! lifetime, CSRF and origin checks, security headers, every screen and live fragment,
//! compare-and-swap config writes and their 412 conflict page, `/management.html` and
//! the static assets, and that the management key never reaches a page.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cliproxy_internal::config::Config;
use cliproxy_internal::gateway::management::{self, Management};
use cliproxy_internal::persistence::history::{EventEntry, HistoryStore, Level, RequestEntry, UnixMillis};
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use cliproxy_internal::runtime::Runtime;
use cliproxy_internal::runtime::history::Recorder;
use cliproxy_internal::storage::SqliteHistory;

const KEY: &str = "fake-management-only";

struct Dash {
    dir: PathBuf,
    base: String,
    rt: Arc<Runtime>,
    client: cliproxy_internal::net::Client,
    cookie: Mutex<String>,
    csrf: Mutex<String>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Dash {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Page {
    status: u16,
    headers: cliproxy_internal::net::header::HeaderMap,
    body: String,
}

impl Page {
    fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }
    fn location(&self) -> String {
        self.header("location")
    }
}

/// The value of the first hidden field `name` in a page.
fn field_value(body: &str, name: &str) -> Option<String> {
    let marker = format!("name=\"{name}\" value=\"");
    let at = body.find(&marker)? + marker.len();
    Some(body[at..at + body[at..].find('"')?].to_owned())
}

fn csrf_of(body: &str) -> Option<String> {
    let at = body.find("name=\"_csrf\" value=\"")? + "name=\"_csrf\" value=\"".len();
    Some(body[at..at + 64].to_owned())
}

/// A disposable server: `extra` is appended to the config, `secret` decides whether a
/// management key is set, `options` are the management options.
async fn serve(name: &str, extra: &str, secret: bool, options: management::Options) -> Dash {
    let dir = std::env::temp_dir().join(format!("dashboard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    // A disabled fake account, as the former dashboard's sandbox fixture.
    std::fs::write(
        dir.join("auth/claude-fixture.json"),
        r#"{"type":"claude","access_token":"fake-disabled-token","email":"operator@example.invalid","disabled":true}"#,
    )
    .unwrap();
    // An account whose file name needs percent-encoding in a path.
    std::fs::write(
        dir.join("auth/team a+b.json"),
        r#"{"type":"codex","access_token":"fake-team-token","email":"team@example.invalid","disabled":true}"#,
    )
    .unwrap();
    let path = dir.join("config.yaml");
    let secret = if secret {
        format!("management:\n  secret-key: '{}'\n", bcrypt::hash(KEY, 4).unwrap())
    } else {
        String::new()
    };
    std::fs::write(
        &path,
        format!(
            "config-version: 8\n{secret}oauth:\n  auth-dir: {}\naccess:\n  api-keys: [orb-client-test-only]\nrouting:\n  strategy: round-robin\n  retry:\n    request-retry: 3\napi-keys:\n  claude:\n    - name: Local test gateway\n      base-url: http://127.0.0.1:9\n      keys:\n        - api-key: sk-fake-provider-0001\n{extra}",
            dir.join("auth").display()
        ),
    )
    .unwrap();
    let cfg = Config::load(&path).unwrap();
    let credentials = cliproxy_internal::config::credentials::load(&cfg);
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        cfg,
        credentials,
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
            codex: Default::default(),
            meta: Default::default(),
            xai: Default::default(),
        },
    ));
    let options = management::Options {
        auth_dir: Some(dir.join("auth")),
        management_password: Some(String::new()),
        update_check_disabled: Some(true),
        ..options
    };
    let state = Management::with_options(rt.clone(), path, options);
    let app = cliproxy_internal::gateway::app(rt.clone(), management::router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Dash {
        dir,
        base,
        rt,
        // The net client never follows redirects.
        client: cliproxy_internal::net::Client::new(),
        cookie: Mutex::default(),
        csrf: Mutex::default(),
        server,
    }
}

impl Dash {
    async fn send(&self, req: cliproxy_internal::net::RequestBuilder) -> Page {
        let cookie = self.cookie.lock().unwrap().clone();
        let req = if cookie.is_empty() {
            req
        } else {
            req.header("cookie", cookie)
        };
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        let headers = r.headers().clone();
        let body = r.text().await.unwrap_or_default();
        if let Some(token) = csrf_of(&body) {
            *self.csrf.lock().unwrap() = token;
        }
        Page { status, headers, body }
    }

    async fn get(&self, path: &str) -> Page {
        self.send(self.client.get(format!("{}{path}", self.base))).await
    }

    /// A form post from this origin, with the session's CSRF token unless the form names one.
    /// Posts an editor form for `path` (stash, review, continue) as the page showed it:
    /// with the draft's current revision.
    async fn draft(&self, action: &str, path: &str, text: &str) -> Page {
        let page = self.get("/dashboard/settings/config").await.body;
        // The editor form's revision, or the review's (the same digest).
        let revision = field_value(&page, "revision")
            .or_else(|| field_value(&page, "reviewed"))
            .expect("an open editor");
        self.post(
            &format!("/dashboard/settings/config/{action}"),
            &[("path", path), ("text", text), ("revision", &revision)],
        )
        .await
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Page {
        self.post_with(path, form, &[("origin", self.base.as_str())]).await
    }

    async fn post_with(&self, path: &str, form: &[(&str, &str)], headers: &[(&str, &str)]) -> Page {
        let token = self.csrf.lock().unwrap().clone();
        let mut fields: Vec<(String, String)> = form.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        if !form.iter().any(|(k, _)| *k == "_csrf") && !token.is_empty() {
            fields.push(("_csrf".into(), token));
        }
        let body: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter())
            .finish();
        let mut req = self
            .client
            .post(format!("{}{path}", self.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        self.send(req).await
    }

    async fn sign_in(&self) -> Page {
        let p = self
            .post_with(
                "/dashboard/sign-in",
                &[("key", KEY), ("_csrf", "")],
                &[("origin", self.base.as_str())],
            )
            .await;
        let set = p.header("set-cookie");
        if let Some(pair) = set.split(';').next().filter(|_| p.status == 303) {
            *self.cookie.lock().unwrap() = pair.to_owned();
        }
        // The first page carries the session's CSRF token.
        self.get("/dashboard/activity").await;
        p
    }

    fn session_id(&self) -> String {
        self.cookie
            .lock()
            .unwrap()
            .trim_start_matches("cliproxy_dashboard=")
            .to_owned()
    }

    async fn management_put(&self, path: &str, body: &str) -> u16 {
        self.client
            .put(format!("{}/v8/management/{path}", self.base))
            .bearer_auth(KEY)
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
}

async fn with_history(d: &Dash) {
    let store = Arc::new(SqliteHistory::open_in_memory().unwrap());
    let now = chrono::Utc::now().timestamp_millis();
    let index =
        d.rt.store()
            .snapshot()
            .iter()
            .find(|c| c.provider == "claude" && c.attributes.contains_key("api_key"))
            .map(|c| cliproxy_internal::config::credentials::auth_index(c))
            .unwrap_or_default();
    let entry = |at: i64, failed: bool| RequestEntry {
        at: UnixMillis(at),
        request_id: format!("req-0000{at}"),
        provider: "claude".into(),
        model: "claude-sonnet-4-5".into(),
        endpoint: "POST /v1/messages".into(),
        auth_index: index.clone(),
        failed,
        status: if failed { 529 } else { 200 },
        fail_body: if failed {
            r#"{"error":{"message":"overloaded"}}"#.into()
        } else {
            String::new()
        },
        usage_reported: true,
        input_tokens: 8,
        cache_read_tokens: 2,
        output_tokens: 3,
        total_tokens: 11,
        latency_ms: 840,
        ttft_ms: 300,
        ..RequestEntry::default()
    };
    store
        .append_requests(vec![entry(now - 120_000, false), entry(now - 60_000, true)])
        .await
        .unwrap();
    store
        .append_events(vec![EventEntry {
            at: UnixMillis(now - 60_000),
            level: Level::Warn,
            request_id: format!("req-0000{}", now - 60_000),
            line: "[2026-11-15 14:02:11] [0000abcd] [warn ] upstream answered 529".into(),
        }])
        .await
        .unwrap();
    d.rt.usage_queue().set_history(Recorder::start(store, 0));
}

fn assert_strict_headers(p: &Page) {
    let csp = p.header("content-security-policy");
    for part in [
        "default-src 'self'",
        "script-src 'self'",
        "frame-ancestors 'none'",
        "form-action 'self'",
    ] {
        assert!(csp.contains(part), "{csp}");
    }
    assert!(!csp.contains("unsafe-inline"), "{csp}");
    assert_eq!(p.header("x-frame-options"), "DENY");
    assert_eq!(p.header("referrer-policy"), "no-referrer");
    assert_eq!(p.header("cache-control"), "no-store");
    assert_eq!(p.header("x-content-type-options"), "nosniff");
}

#[tokio::test]
async fn sign_in_sets_a_strict_session_cookie() {
    let d = serve("signin", "", true, Default::default()).await;
    let form = d.get("/dashboard/sign-in").await;
    assert_eq!(form.status, 200);
    assert!(form.body.contains("Management key"));
    let p = d.sign_in().await;
    assert_eq!(p.status, 303);
    assert_eq!(p.location(), "activity");
    let cookie = p.header("set-cookie");
    let id = d.session_id();
    assert_eq!(id.len(), 64, "{cookie}");
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(cookie.contains("; HttpOnly"), "{cookie}");
    assert!(cookie.contains("; SameSite=Strict"), "{cookie}");
    // Plain HTTP: no Secure. No Path: the browser scopes it to the sign-in URL's
    // directory, `/dashboard`, whatever prefix a reverse proxy adds.
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert!(!cookie.to_ascii_lowercase().contains("path="), "{cookie}");
    assert!(!cookie.contains("Max-Age"), "a session cookie: {cookie}");
    let page = d.get("/dashboard/activity").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Sign out"));
    assert!(!page.body.contains(&id), "the session id is never rendered");
    // Signed in, the sign-in page moves on.
    assert_eq!(d.get("/dashboard/sign-in").await.location(), "activity");
    assert_eq!(d.get("/dashboard/").await.location(), "activity");
}

#[tokio::test]
async fn a_wrong_key_fails_and_counts_toward_the_lockout() {
    let d = serve("lockout", "", true, Default::default()).await;
    for _ in 0..5 {
        let p = d
            .post_with(
                "/dashboard/sign-in",
                &[("key", "wrong-key"), ("_csrf", "")],
                &[("origin", &d.base)],
            )
            .await;
        assert_eq!(p.status, 401);
        assert!(p.body.contains("That key is not right"), "{}", p.body);
        assert!(p.header("set-cookie").is_empty());
        assert!(!p.body.contains("wrong-key"), "the typed key is not echoed");
    }
    // The fifth wrong key banned this address: even the right key is refused now.
    let p = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", KEY), ("_csrf", "")],
            &[("origin", &d.base)],
        )
        .await;
    assert_eq!(p.status, 403);
    assert!(
        p.body
            .contains("Too many wrong keys came from this address. Try again in 30 minutes."),
        "{}",
        p.body
    );
    // The Management API shares the same lockout.
    let api = d
        .client
        .get(format!("{}/v8/management/config", d.base))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(api.status().as_u16(), 403);
    // A cross-site sign-in is refused before it can count.
    let d = serve("lockout-site", "", true, Default::default()).await;
    for _ in 0..6 {
        let p = d
            .post_with(
                "/dashboard/sign-in",
                &[("key", "wrong-key"), ("_csrf", "")],
                &[("origin", "http://evil.example")],
            )
            .await;
        assert_eq!(p.status, 403);
    }
    assert_eq!(
        d.sign_in().await.status,
        303,
        "refused website posts never banned the address"
    );
}

#[tokio::test]
async fn remote_access_is_denied_while_allow_remote_is_off() {
    // The loopback test client is a trusted proxy, so X-Forwarded-For decides the address.
    let extra = "server:\n  trusted-proxies: ['127.0.0.1']\n";
    let d = serve("remote", extra, true, Default::default()).await;
    let remote = [("origin", d.base.as_str()), ("x-forwarded-for", "203.0.113.9")];
    let p = d
        .post_with("/dashboard/sign-in", &[("key", KEY), ("_csrf", "")], &remote)
        .await;
    assert_eq!(p.status, 403);
    assert!(p.body.contains("only from its own machine"), "{}", p.body);
    // A session from this machine does not carry over to a remote address.
    assert_eq!(d.sign_in().await.status, 303);
    let page = d
        .send(
            d.client
                .get(format!("{}/dashboard/accounts", d.base))
                .header("x-forwarded-for", "203.0.113.9"),
        )
        .await;
    assert_eq!(page.status, 403);
    assert_eq!(d.get("/dashboard/accounts").await.status, 200);
}

#[tokio::test]
async fn management_is_disabled_without_a_secret() {
    let d = serve("nosecret", "", false, Default::default()).await;
    let p = d.get("/dashboard/sign-in").await;
    assert_eq!(p.status, 404);
    assert!(
        p.body.contains("The management API is off on this server"),
        "{}",
        p.body
    );
    let p = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", KEY), ("_csrf", "")],
            &[("origin", &d.base)],
        )
        .await;
    assert_eq!(p.status, 404);
    assert!(p.header("set-cookie").is_empty());
}

#[tokio::test]
async fn sessions_end_on_sign_out_and_on_a_new_key() {
    let d = serve("signout", "", true, Default::default()).await;
    d.sign_in().await;
    let old = d.cookie.lock().unwrap().clone();
    let out = d.post("/dashboard/sign-out", &[]).await;
    assert_eq!(out.status, 303);
    assert_eq!(out.location(), "sign-in");
    let cleared = out.header("set-cookie");
    assert!(
        cleared.starts_with("cliproxy_dashboard=;") && cleared.contains("Max-Age=0"),
        "{cleared}"
    );
    *d.cookie.lock().unwrap() = old;
    assert_eq!(
        d.get("/dashboard/activity").await.location(),
        "sign-in?next=activity",
        "the old cookie is dead"
    );
    assert_eq!(d.get("/dashboard/activity?fragment=1").await.status, 401);

    // A new management key ends every session.
    d.sign_in().await;
    assert_eq!(d.get("/dashboard/activity").await.status, 200);
    assert_eq!(
        d.management_put("config/management/secret-key", "\"another-fake-key\"")
            .await,
        200
    );
    assert_eq!(d.get("/dashboard/activity").await.location(), "sign-in?next=activity");
}

#[tokio::test]
async fn writes_need_the_csrf_token_and_the_same_origin() {
    let d = serve("csrf", "", true, Default::default()).await;
    d.sign_in().await;
    let watch = [("action", "stop")];
    let p = d
        .post("/dashboard/activity/watch", &[("action", "stop"), ("_csrf", "")])
        .await;
    assert_eq!(p.status, 403, "no token");
    let p = d
        .post(
            "/dashboard/activity/watch",
            &[("action", "stop"), ("_csrf", &"0".repeat(64))],
        )
        .await;
    assert_eq!(p.status, 403, "another token");
    let p = d
        .post_with(
            "/dashboard/activity/watch",
            &watch,
            &[("origin", "http://evil.example")],
        )
        .await;
    assert_eq!(p.status, 403, "cross-site origin");
    let p = d
        .post_with(
            "/dashboard/activity/watch",
            &watch,
            &[("origin", &d.base), ("sec-fetch-site", "cross-site")],
        )
        .await;
    assert_eq!(p.status, 403, "Sec-Fetch-Site decides");
    let p = d.post_with("/dashboard/activity/watch", &watch, &[]).await;
    assert_eq!(p.status, 403, "neither header");
    let p = d
        .post_with(
            "/dashboard/activity/watch",
            &watch,
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
    assert_eq!(p.status, 303);
    let p = d.post("/dashboard/activity/watch", &watch).await;
    assert_eq!(p.status, 303);
}

#[tokio::test]
async fn pages_carry_strict_security_headers() {
    let d = serve("headers", "", true, Default::default()).await;
    assert_strict_headers(&d.get("/dashboard/sign-in").await);
    d.sign_in().await;
    for path in ["/dashboard/activity", "/dashboard/settings", "/management.html"] {
        let p = d.get(path).await;
        assert_strict_headers(&p);
        assert!(!p.headers.contains_key("access-control-allow-origin"), "{path}");
    }
    // A page never loads script or style from anywhere else, and carries no inline script.
    let page = d.get("/dashboard/accounts").await.body;
    assert!(!page.contains("<script>"), "no inline script");
    assert!(!page.contains("style=\""), "no inline style");
    assert!(
        !page.contains("http://") || !page.contains("<script src=\"http"),
        "no remote script"
    );
}

#[tokio::test]
async fn every_screen_and_fragment_renders_with_fixture_data() {
    let d = serve("screens", "", true, Default::default()).await;
    with_history(&d).await;
    d.sign_in().await;
    let account =
        d.rt.store()
            .snapshot()
            .iter()
            .find(|c| c.provider == "claude" && !c.attributes.contains_key("api_key"))
            .map(|c| cliproxy_internal::config::credentials::auth_index(c))
            .unwrap();
    let screens: Vec<(String, &str)> = vec![
        (
            "/dashboard/activity".into(),
            "Requests that finished in the last 15 minutes",
        ),
        ("/dashboard/activity?charts=full&span=60".into(), "Requests per account"),
        ("/dashboard/activity?failed=1".into(), "overloaded"),
        ("/dashboard/activity?open=1".into(), "Request ID"),
        ("/dashboard/activity?open=2&log=1".into(), "Full request log"),
        ("/dashboard/activity/server".into(), "upstream answered 529"),
        ("/dashboard/activity/server?open=1".into(), "server local time"),
        ("/dashboard/activity/server?files=1".into(), "Saved failed requests"),
        ("/dashboard/usage".into(), "Requests per hour"),
        ("/dashboard/usage?period=7d&group=model".into(), "claude-sonnet-4-5"),
        ("/dashboard/accounts".into(), "operator@example.invalid"),
        (format!("/dashboard/accounts/{account}"), "Routing, file and removal"),
        (
            format!("/dashboard/accounts/{account}?provider=claude"),
            "<h3>Models</h3>",
        ),
        (
            format!("/dashboard/accounts/{account}?confirm=delete"),
            "Delete operator@example.invalid",
        ),
        ("/dashboard/add-account".into(), "Upload credential files instead"),
        ("/dashboard/add-account?provider=xai&method=key".into(), "xAI API key"),
        ("/dashboard/tools".into(), "Claude Code configuration"),
        ("/dashboard/tools?tool=codex&manage=1".into(), "Client keys"),
        ("/dashboard/settings".into(), "Which account takes the next request"),
        ("/dashboard/settings/keys".into(), "Local test gateway"),
        ("/dashboard/settings/models?channel=codex".into(), "Excluded models"),
        ("/dashboard/settings/payload?kind=filter".into(), "Add a filter rule"),
        ("/dashboard/settings/config".into(), "config.yaml"),
        ("/dashboard/settings/system".into(), "Check for a newer version"),
        ("/dashboard/sign-out".into(), "Sign out and discard"),
    ];
    for (path, want) in &screens {
        let p = d.get(path).await;
        assert_eq!(p.status, 200, "{path}: {}", p.body);
        assert!(p.body.contains(want), "{path} lacks {want:?}");
        assert!(p.body.contains("data-theme") || !p.body.contains("<html lang=\"en\" data-theme=\"light\""));
        assert!(p.body.starts_with("<!DOCTYPE html>"), "{path}");
    }
    // Usage draws the server's twenty ten-minute buckets per account; an account the
    // server reports none for would read as unknown (model tests), never as zero.
    let usage = d.get("/dashboard/usage").await.body;
    assert!(usage.contains("Last 200 minutes, per account"));
    let buckets = usage.matches("min ago: ").count() + usage.matches("<title>now: ").count();
    assert_eq!(buckets % 20, 0, "twenty buckets per account");
    assert!(usage.contains(">now<"), "the last bucket is labelled now");
    assert!(
        usage.contains("No requests in this period"),
        "a reported zero is drawn as an empty chart, not as unknown"
    );
    assert!(
        usage.contains("most requests first</caption>"),
        "the table has a caption"
    );
    assert!(usage.contains("<th scope=\"col\">Account</th>"));
    // The live regions answer on their own for the refresh script.
    for (path, poll) in [
        ("/dashboard/activity?fragment=1", Some("3000")),
        ("/dashboard/activity/server?fragment=1", Some("3000")),
        ("/dashboard/accounts?fragment=1", Some("10000")),
        ("/dashboard/usage?fragment=1", None),
    ] {
        let p = d.get(path).await;
        assert_eq!(p.status, 200, "{path}");
        let head = &p.body[..p.body.find('>').unwrap()];
        assert!(
            head.starts_with("<div") && head.contains("id=\"live\""),
            "{path}: {head}"
        );
        assert!(!p.body.contains("<html"), "{path}");
        if let Some(every) = poll {
            assert!(p.body.contains(&format!("data-poll=\"{every}\"")), "{path}");
        }
    }
    // An open detail holds the list still: no refresh.
    assert!(
        !d.get("/dashboard/activity?open=1&fragment=1")
            .await
            .body
            .contains("data-poll")
    );
    // Dark is the default; a theme choice is a cookie the server renders.
    assert!(!d.get("/dashboard/settings").await.body.contains("data-theme=\"light\""));
    let p = d.post("/dashboard/theme", &[("theme", "light")]).await;
    assert_eq!(p.status, 303);
    let theme = p.header("set-cookie");
    assert!(
        theme.starts_with("cliproxy_theme=light;") && theme.contains("HttpOnly"),
        "{theme}"
    );
}

#[tokio::test]
async fn a_stale_config_save_shows_the_412_conflict_page() {
    let d = serve("conflict", "", true, Default::default()).await;
    d.sign_in().await;
    d.get("/dashboard/settings/config").await;
    assert_eq!(
        d.post("/dashboard/settings/config/open", &[("path", "routing")])
            .await
            .status,
        303
    );
    let page = d.get("/dashboard/settings/config").await.body;
    assert!(page.contains("routing-text"), "the editor is open");
    // Someone else changes the same section meanwhile.
    assert_eq!(d.management_put("config/routing/strategy", "\"fill-first\"").await, 200);
    let mine = "{\n  \"retry\": {\n    \"request-retry\": 5\n  },\n  \"strategy\": \"round-robin\"\n}";
    let review = d.draft("review", "routing", mine).await;
    assert_eq!(review.status, 303);
    let reviewed = d.get("/dashboard/settings/config").await.body;
    assert!(reviewed.contains("Your changes to routing"), "review shows the diff");
    let revision = field_value(&reviewed, "reviewed").unwrap();
    let write = d
        .post(
            "/dashboard/settings/config/write",
            &[("path", "routing"), ("reviewed", &revision)],
        )
        .await;
    assert_eq!(write.status, 412);
    assert!(
        write.body.contains("changed on the server since you started editing"),
        "{}",
        write.body
    );
    assert!(
        write.body.contains("Continue from the server&#39;s copy")
            || write.body.contains("Continue from the server's copy")
    );
    assert!(write.body.contains("fill-first"), "the server's change is shown");
    let file = std::fs::read_to_string(d.dir.join("config.yaml")).unwrap();
    assert!(
        file.contains("fill-first") && !file.contains("request-retry: 5"),
        "nothing was written"
    );
    // Continuing keeps the draft as version 1 and applies the change that does not touch
    // the server's; writing it then lands. W2: Continue belongs to the editor form, so
    // text typed after the conflict appeared goes with it.
    let conflict = d.get("/dashboard/settings/config").await.body;
    assert!(
        conflict.contains("form=\"routing-form\" formaction=\"")
            && conflict.contains("settings/config/continue\" autofocus>Continue from the server"),
        "{conflict}"
    );
    // P2, P3: Continue is focused on the conflict page, and not offered while the
    // discard is being confirmed (its editor form is not shown then).
    assert!(
        write.body.contains("formaction=\"settings/config/continue\" autofocus")
            || write.body.contains("config/continue\" autofocus"),
        "{}",
        write.body
    );
    let confirming = d.get("/dashboard/settings/config?discard=routing").await.body;
    assert!(!confirming.contains("config/continue"), "{confirming}");
    let typed = mine.replace("request-retry\": 5", "request-retry\": 7");
    assert_eq!(d.draft("continue", "routing", &typed).await.status, 303);
    let page = d.get("/dashboard/settings/config").await.body;
    assert!(page.contains("Version 1, kept at"), "{page}");
    // P4: a version's removal is confirmed in its own section only.
    let removing = d
        .get("/dashboard/settings/config?remove-version=routing%3A1")
        .await
        .body;
    assert!(
        removing.contains("id=\"keep-routing\"") && removing.contains("Remove version 1?"),
        "{removing}"
    );
    let other = d.get("/dashboard/settings/config?remove-version=access%3A1").await.body;
    assert!(!other.contains("Remove version 1?"), "{other}");
    let text = page
        .split("id=\"routing-text\"")
        .nth(1)
        .and_then(|t| t.split_once('>'))
        .and_then(|(_, t)| t.split_once("</textarea>"))
        .map(|(t, _)| t.replace("&quot;", "\""))
        .unwrap();
    assert!(
        text.contains("\"request-retry\": 7") && text.contains("fill-first"),
        "the text typed after the conflict is the one continued: {text}"
    );
    d.draft("review", "routing", &text).await;
    let revision = field_value(&d.get("/dashboard/settings/config").await.body, "reviewed").unwrap();
    let write = d
        .post(
            "/dashboard/settings/config/write",
            &[("path", "routing"), ("reviewed", &revision)],
        )
        .await;
    assert_eq!(write.status, 303, "{}", write.body);
    let file = std::fs::read_to_string(d.dir.join("config.yaml")).unwrap();
    assert!(
        file.contains("request-retry: 7") && file.contains("fill-first"),
        "{file}"
    );
}

#[tokio::test]
async fn guided_writes_compare_and_swap() {
    let d = serve("guided", "", true, Default::default()).await;
    d.sign_in().await;
    let page = d.get("/dashboard/tools").await.body;
    let version_at = page.find("name=\"version\" value=\"").unwrap() + "name=\"version\" value=\"".len();
    let version = page[version_at..version_at + 32].to_owned();
    let p = d
        .post(
            "/dashboard/tools/keys",
            &[("action", "add"), ("version", &version), ("key", "orb-second-test-key")],
        )
        .await;
    assert_eq!(p.status, 303);
    let file = std::fs::read_to_string(d.dir.join("config.yaml")).unwrap();
    assert!(file.contains("orb-second-test-key"), "{file}");
    // The same form again: the list it showed is gone, so nothing is written.
    let p = d
        .post(
            "/dashboard/tools/keys",
            &[("action", "add"), ("version", &version), ("key", "orb-third-test-key")],
        )
        .await;
    assert_eq!(p.status, 303);
    let after = d.get("/dashboard/tools").await.body;
    assert!(
        after.contains("changed on the server since this page showed it"),
        "{after}"
    );
    assert!(
        !std::fs::read_to_string(d.dir.join("config.yaml"))
            .unwrap()
            .contains("orb-third-test-key")
    );
    // Account actions run the Management API's handlers: enable the disabled fixture.
    let account =
        d.rt.store()
            .snapshot()
            .iter()
            .find(|c| c.provider == "claude" && !c.attributes.contains_key("api_key"))
            .map(|c| cliproxy_internal::config::credentials::auth_index(c))
            .unwrap();
    let p = d.post(&format!("/dashboard/accounts/{account}/enable"), &[]).await;
    assert_eq!(p.status, 303);
    let saved = std::fs::read_to_string(d.dir.join("auth/claude-fixture.json")).unwrap();
    assert!(
        saved.contains("\"disabled\":false") || saved.contains("\"disabled\": false"),
        "{saved}"
    );
}

#[tokio::test]
async fn management_html_and_the_static_assets_are_served() {
    let d = serve("assets", "", true, Default::default()).await;
    let legacy = d.get("/management.html").await;
    assert_eq!(legacy.status, 200);
    assert!(legacy.body.contains("<script src=\"dashboard/static/legacy.js\">"));
    assert!(legacy.body.contains("url=dashboard/"));
    assert_eq!(d.get("/dashboard").await.location(), "dashboard/");
    assert_eq!(d.get("/dashboard/").await.location(), "sign-in");
    for (file, mime) in [
        ("dashboard.css", "text/css; charset=utf-8"),
        ("dashboard.js", "text/javascript; charset=utf-8"),
        ("legacy.js", "text/javascript; charset=utf-8"),
        ("favicon.svg", "image/svg+xml"),
        ("host-grotesk.woff2", "font/woff2"),
        ("OFL.txt", "text/plain; charset=utf-8"),
    ] {
        let p = d.get(&format!("/dashboard/static/{file}")).await;
        assert_eq!(p.status, 200, "{file}");
        assert_eq!(p.header("content-type"), mime, "{file}");
    }
    assert_eq!(d.get("/dashboard/static/missing.js").await.status, 404);
    // The legacy script maps every former hash route to a path that cannot collide with
    // the Management API.
    let js = d.get("/dashboard/static/legacy.js").await.body;
    for route in ["activity/server", "settings/", "accounts/", "usage", "tools"] {
        assert!(js.contains(route), "{route}");
    }
    // `management.disable-control-panel` hides all of it.
    let d = serve("nopanel", "", true, Default::default()).await;
    assert_eq!(
        d.management_put("config/management/disable-control-panel", "true")
            .await,
        200
    );
    assert_eq!(d.get("/management.html").await.status, 404);
    assert_eq!(d.get("/dashboard/sign-in").await.status, 404);
    assert_eq!(d.get("/dashboard/static/dashboard.css").await.status, 404);
}

#[tokio::test]
async fn the_management_key_never_reaches_a_page() {
    let d = serve("nokey", "", true, Default::default()).await;
    with_history(&d).await;
    let failed = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", KEY), ("_csrf", "")],
            &[("origin", "http://evil.example")],
        )
        .await;
    assert!(!failed.body.contains(KEY));
    d.sign_in().await;
    let id = d.session_id();
    for path in [
        "/dashboard/activity",
        "/dashboard/activity?open=1",
        "/dashboard/activity/server",
        "/dashboard/usage",
        "/dashboard/accounts",
        "/dashboard/tools?manage=1&reveal=1",
        "/dashboard/settings",
        "/dashboard/settings/keys?reveal=1",
        "/dashboard/settings/config",
        "/dashboard/settings/system",
    ] {
        let p = d.get(path).await;
        assert_eq!(p.status, 200, "{path}");
        assert!(!p.body.contains(KEY), "{path} shows the management key");
        assert!(!p.body.contains(&id), "{path} shows the session id");
        assert!(!p.location().contains(&id));
    }
    // The YAML editor shows the stored hash, never the key.
    d.post("/dashboard/settings/config/open", &[("path", "config.yaml")])
        .await;
    let editor = d.get("/dashboard/settings/config").await.body;
    assert!(editor.contains("secret-key"));
    assert!(!editor.contains(KEY));
}

// ---- adding accounts through local fake providers ----------------------------------------
// Ported from the former ui/scripts/oauth-check.mjs and fake-logins.mjs: every provider
// endpoint a sign-in reaches is this local fake (`Options::login_base`), with fake tokens
// and @example.invalid accounts. Device flows answer `authorization_pending` once.

fn b64(v: &serde_json::Value) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
}

async fn fake_logins() -> (String, tokio::task::JoinHandle<()>) {
    use serde_json::json;
    let polls: Arc<Mutex<std::collections::HashMap<&'static str, u32>>> = Arc::default();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
        let polls = polls.clone();
        async move {
            let pending = |key: &'static str| {
                let mut p = polls.lock().unwrap();
                let n = p.entry(key).or_insert(0);
                *n += 1;
                *n < 2
            };
            let now = chrono::Utc::now();
            let id_token = format!(
                "{}.{}.sig",
                b64(&json!({"alg": "none"})),
                b64(&json!({"email": "codex-login@example.invalid",
                    "https://api.openai.com/auth": {"chatgpt_plan_type": "plus", "chatgpt_account_id": "acct-fake-login"}}))
            );
            let xai_id = format!(
                "{}.{}.sig",
                b64(&json!({"alg": "none"})),
                b64(&json!({"email": "xai-login@example.invalid", "sub": "xai-fake-user"}))
            );
            let (status, body) = match uri.path() {
                "/api/oauth/usage" => (200, json!({
                    "five_hour": {"utilization": 37, "resets_at": (now + chrono::Duration::hours(3)).to_rfc3339()},
                    "seven_day": {"utilization": 12.5, "resets_at": (now + chrono::Duration::days(4)).to_rfc3339()},
                    "echo_authorization": headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default(),
                })),
                "/oauth/token" => (200, json!({"id_token": id_token, "access_token": "fake-codex-at", "refresh_token": "fake-codex-rt", "expires_in": 3600})),
                "/v1/oauth/token" => (200, json!({"access_token": "sk-ant-oat-fake-login", "refresh_token": "fake-claude-rt", "expires_in": 3600,
                    "account": {"uuid": "acct-fake-claude", "email_address": "claude-login@example.invalid"},
                    "organization": {"uuid": "org-fake", "name": "Fake Org"}})),
                "/api/oauth/profile" => (200, json!({"account": {"uuid": "acct-fake-claude", "email": "claude-login@example.invalid"},
                    "organization": {"uuid": "org-fake", "name": "Fake Org"}})),
                "/api/oauth/claude_cli/roles" => (200, json!({"organization_role": "admin", "workspace_role": null})),
                "/oidc/device/authorization/" => (200, json!({"device_code": "fake-meta-dc", "user_code": "META-FAKE",
                    "verification_uri": "https://meta.example.invalid/device", "expires_in": 600, "interval": 1})),
                "/oidc/device/token/" if pending("meta") => (400, json!({"error": "authorization_pending"})),
                "/oidc/device/token/" => (200, json!({"access_token": "fake-meta-dca", "token_type": "Bearer", "expires_in": 3600})),
                "/muse-code/key" => (200, json!({"api_key": "fake-meta-minted-key", "base_url": "http://127.0.0.1:9/v1",
                    "user_email": "meta-login@example.invalid", "user_full_name": "Fake Meta User"})),
                "/.well-known/openid-configuration" => (200, json!({"device_authorization_endpoint": "https://auth.x.ai/oauth2/device/code",
                    "token_endpoint": "https://auth.x.ai/oauth2/token"})),
                "/oauth2/device/code" => (200, json!({"device_code": "fake-xai-dc", "user_code": "XAI-FAKE",
                    "verification_uri": "https://xai.example.invalid/device",
                    "verification_uri_complete": "https://xai.example.invalid/device?user_code=XAI-FAKE", "expires_in": 600, "interval": 1})),
                "/oauth2/token" if pending("xai") => (400, json!({"error": "authorization_pending"})),
                "/oauth2/token" => (200, json!({"access_token": "fake-xai-at", "refresh_token": "fake-xai-rt", "id_token": xai_id,
                    "token_type": "Bearer", "expires_in": 3600})),
                _ => (404, json!({"error": "not_found"})),
            };
            (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    (
        base,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

fn login_options(base: &str) -> management::Options {
    management::Options {
        login_base: Some(base.to_owned()),
        ..Default::default()
    }
}

/// A sign-in the dashboard started: its page id, and the OAuth state of a browser flow
/// (read from the provider link, the only place a page carries it).
struct Login {
    id: String,
    state: String,
}

/// Every dashboard URL in `body`: links, form actions and refresh sources.
fn dashboard_urls(body: &str) -> Vec<&str> {
    ["href=\"", "action=\"", "data-src=\""]
        .iter()
        .flat_map(|attr| body.match_indices(attr).map(move |(i, _)| &body[i + attr.len()..]))
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .filter(|url| !url.starts_with("http"))
        .collect()
}

/// Starts a sign-in from the add-account form.
async fn start_login(d: &Dash, fields: &[(&str, &str)]) -> Login {
    let p = d.post("/dashboard/add-account", fields).await;
    assert_eq!(p.status, 303, "{}", p.body);
    let location = p.location();
    let id = location
        .strip_prefix("add-account/")
        .unwrap_or_else(|| panic!("{location}"))
        .to_owned();
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
    let waiting = d.get(&format!("/dashboard/add-account/{id}")).await;
    assert!(waiting.body.contains("Waiting for you to approve"), "{}", waiting.body);
    let at = waiting.body.find("href=\"https://").expect("a real provider link") + "href=\"".len();
    let link = &waiting.body[at..];
    let link = link[..link.find('"').unwrap()].replace("&amp;", "&");
    let state = url::Url::parse(&link)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    if !state.is_empty() {
        // The state never reaches a dashboard URL, where access logs would keep it.
        assert!(!location.contains(&state));
        for url in dashboard_urls(&waiting.body) {
            assert!(!url.contains(&state), "{url}");
        }
    }
    Login { id, state }
}

/// Pastes the address the provider's page ended on.
async fn paste(d: &Dash, login: &Login, callback: &str) {
    let state = &login.state;
    let p = d
        .post(
            &format!("/dashboard/add-account/{}/callback", login.id),
            &[("redirect_url", &format!("{callback}?code=fake-code&state={state}"))],
        )
        .await;
    assert_eq!(p.status, 303, "{}", p.body);
    // The sign-in page says how it went; no message is stacked on top of it.
    let page = d.get(&format!("/dashboard/add-account/{}", login.id)).await;
    assert!(!page.body.contains("Address sent"), "{}", page.body);
}

/// Refreshes the sign-in page, as the page's script does, until it says `text`.
async fn until(d: &Dash, login: &Login, text: &str) -> String {
    for _ in 0..150 {
        let p = d.get(&format!("/dashboard/add-account/{}", login.id)).await;
        if p.body.contains(text) {
            return p.body;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the sign-in never said {text:?}");
}

fn auth_files(d: &Dash) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(d.dir.join("auth"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn add_account_signs_in_through_local_fake_providers() {
    let (fake, fake_server) = fake_logins().await;
    let d = serve("oauth", "", true, login_options(&fake)).await;
    d.sign_in().await;
    // Claude and Codex: the browser ends on a localhost page that does not load, whose
    // address is pasted; the server exchanges the code and saves the credential.
    for (provider, callback, connected) in [
        ("claude", "http://localhost:54545/callback", "Claude account connected"),
        (
            "codex",
            "http://localhost:1455/auth/callback",
            "Codex account connected",
        ),
    ] {
        let state = start_login(&d, &[("provider", provider), ("method", "signin")]).await;
        paste(&d, &state, callback).await;
        let done = until(&d, &state, connected).await;
        assert!(done.contains("-login@example.invalid"), "{done}");
        let close = d.post(&format!("/dashboard/add-account/{}/close", state.id), &[]).await;
        assert!(
            close.location().starts_with("../../accounts/"),
            "opens the new account: {}",
            close.location()
        );
    }
    // Meta and xAI: device flows show the code and finish on their own.
    for (provider, code, connected) in [
        ("meta", "META-FAKE", "Meta account connected"),
        ("xai", "XAI-FAKE", "xAI account connected"),
    ] {
        let state = start_login(&d, &[("provider", provider), ("method", "signin")]).await;
        let waiting = d.get(&format!("/dashboard/add-account/{}", state.id)).await;
        assert!(
            waiting.body.contains(code) || waiting.body.contains(connected),
            "{}",
            waiting.body
        );
        until(&d, &state, connected).await;
    }
    let files = auth_files(&d);
    for want in ["claude-", "codex-", "meta-", "xai-"] {
        assert!(
            files.iter().filter(|f| f.starts_with(want)).count() >= 1,
            "{want}: {files:?}"
        );
    }
    // A limit check asks the provider once through api-call, with the account's own
    // token, and keeps the reading; a second check within two minutes is refused.
    let claude =
        d.rt.store()
            .snapshot()
            .iter()
            .find(|c| c.str("email") == Some("claude-login@example.invalid"))
            .map(|c| cliproxy_internal::config::credentials::auth_index(c))
            .expect("the new Claude account is live");
    assert_eq!(
        d.post(&format!("/dashboard/accounts/{claude}/check"), &[]).await.status,
        303
    );
    let detail = d.get(&format!("/dashboard/accounts/{claude}")).await.body;
    assert!(
        detail.contains("Limits read for claude-login@example.invalid"),
        "{detail}"
    );
    assert!(
        detail.contains("Current session") && detail.contains("37% used"),
        "{detail}"
    );
    assert!(detail.contains("Read from the provider"), "{detail}");
    assert_eq!(
        d.post(&format!("/dashboard/accounts/{claude}/check"), &[]).await.status,
        303
    );
    let again = d.get(&format!("/dashboard/accounts/{claude}")).await.body;
    assert!(again.contains("One check per account every 2 minutes"), "{again}");
    assert!(again.contains("37% used"), "the reading stays");
    fake_server.abort();
}

#[tokio::test]
async fn signing_in_again_keeps_the_file_and_refuses_another_account() {
    let (fake, fake_server) = fake_logins().await;
    let d = serve("reauth", "", true, login_options(&fake)).await;
    d.sign_in().await;
    let state = start_login(&d, &[("provider", "claude"), ("method", "signin")]).await;
    paste(&d, &state, "http://localhost:54545/callback").await;
    until(&d, &state, "Claude account connected").await;
    let before = auth_files(&d);
    let snapshot = d.rt.store().snapshot();
    let target = |email: &str| {
        let c = snapshot.iter().find(|c| c.str("email") == Some(email)).unwrap();
        let name = match &c.source {
            cliproxy_internal::credential::Source::File(p) => p.file_name().unwrap().to_string_lossy().into_owned(),
            _ => panic!("a file credential"),
        };
        (name, cliproxy_internal::config::credentials::auth_index(c))
    };
    // The same account: its file holds the new sign-in, no second file appears.
    let (name, index) = target("claude-login@example.invalid");
    let state = start_login(&d, &[("target", &name), ("target_index", &index)]).await;
    paste(&d, &state, "http://localhost:54545/callback").await;
    until(&d, &state, "Signed in again").await;
    assert_eq!(auth_files(&d), before);
    // Another account than the one asked for: refused, nothing saved.
    let (name, index) = target("operator@example.invalid");
    let state = start_login(&d, &[("target", &name), ("target_index", &index)]).await;
    paste(&d, &state, "http://localhost:54545/callback").await;
    let failed = until(&d, &state, "Not signed in.").await;
    assert!(
        failed.contains("different account than the one being signed in again"),
        "{failed}"
    );
    assert_eq!(auth_files(&d), before);
    let operator = std::fs::read_to_string(d.dir.join("auth/claude-fixture.json")).unwrap();
    assert!(operator.contains("operator@example.invalid") && operator.contains("fake-disabled-token"));
    fake_server.abort();
}

#[tokio::test]
async fn a_failed_exchange_starts_again_and_cancels() {
    // Nothing listens on the deny port, so the code exchange fails.
    let d = serve("deadlogin", "", true, login_options("http://127.0.0.1:9")).await;
    d.sign_in().await;
    let before = auth_files(&d);
    let state = start_login(&d, &[("provider", "codex"), ("method", "signin")]).await;
    paste(&d, &state, "http://localhost:1455/auth/callback").await;
    let failed = until(&d, &state, "No account was added.").await;
    assert!(failed.to_lowercase().contains("exchange"), "{failed}");
    assert!(failed.contains("Start again"));
    let restart = d
        .post(&format!("/dashboard/add-account/{}/restart", state.id), &[])
        .await;
    assert_eq!(restart.status, 200);
    assert!(restart.body.contains("Start the sign-in again"));
    let fresh = start_login(&d, &[("provider", "codex"), ("method", "signin")]).await;
    assert_ne!(fresh.id, state.id, "a new sign-in");
    assert_ne!(fresh.state, state.state, "a new server session");
    let cancel = d
        .post(&format!("/dashboard/add-account/{}/cancel", fresh.id), &[])
        .await;
    assert_eq!(cancel.location(), "../../accounts");
    let accounts = d.get("/dashboard/accounts").await.body;
    assert!(accounts.contains("Sign-in cancelled."), "{accounts}");
    let gone = d.get(&format!("/dashboard/add-account/{}", fresh.id)).await;
    assert_eq!(gone.status, 303, "the sign-in is closed");
    assert_eq!(auth_files(&d), before);
}

// ---- review follow-ups -------------------------------------------------------------------

/// An account named by its file name (spaces, `+`) opens and acts through paths encoded
/// as path segments, not as form values.
#[tokio::test]
async fn accounts_named_by_unusual_file_names_open_and_act() {
    let d = serve("filenames", "", true, Default::default()).await;
    d.sign_in().await;
    let page = d.get("/dashboard/accounts/team%20a%2Bb.json").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<h2>team@example.invalid</h2>"), "{}", page.body);
    let p = d.post("/dashboard/accounts/team%20a%2Bb.json/enable", &[]).await;
    assert_eq!(p.status, 303);
    assert_eq!(p.location(), "../../accounts/team%20a%2Bb.json");
    let saved = std::fs::read_to_string(d.dir.join("auth/team a+b.json")).unwrap();
    assert!(saved.contains("\"disabled\":false"), "{saved}");
    // A form-encoded `+` is a literal plus in a path: no such account.
    let wrong = d.get("/dashboard/accounts/team+a%2Bb.json").await;
    assert!(!wrong.body.contains("<h2>team@example.invalid</h2>"));
}

async fn https_sign_in(d: &Dash) -> Page {
    let headers = [("origin", d.base.as_str()), ("x-forwarded-proto", "https")];
    d.post_with("/dashboard/sign-in", &[("key", KEY), ("_csrf", "")], &headers)
        .await
}

/// The session cookie is `Secure` when TLS ended at a trusted proxy that says so, and
/// never because an untrusted peer claims it.
#[tokio::test]
async fn the_cookie_is_secure_behind_a_trusted_https_proxy() {
    let trusted = serve(
        "secure-trusted",
        "server:\n  trusted-proxies: ['127.0.0.1']\n",
        true,
        Default::default(),
    )
    .await;
    let p = https_sign_in(&trusted).await;
    assert_eq!(p.status, 303);
    assert!(
        p.header("set-cookie").ends_with("; Secure"),
        "{}",
        p.header("set-cookie")
    );
    let untrusted = serve("secure-untrusted", "", true, Default::default()).await;
    let p = https_sign_in(&untrusted).await;
    assert_eq!(p.status, 303);
    assert!(!p.header("set-cookie").contains("Secure"), "{}", p.header("set-cookie"));
}

/// While template client keys are configured the proxy refuses clients, so the setup
/// test and the Tools check say so instead of reporting success.
#[tokio::test]
async fn template_client_keys_fail_the_setup_and_tools_checks() {
    let d = serve("template", "", true, Default::default()).await;
    d.sign_in().await;
    assert_eq!(
        d.management_put("config/access/api-keys", "[\"your-api-key-1\"]").await,
        200
    );
    let p = d.post("/dashboard/activity/setup", &[]).await;
    assert_eq!(p.status, 303);
    let page = d.get("/dashboard/activity").await.body;
    assert!(
        page.contains("refuses clients while access.api-keys holds template values"),
        "{page}"
    );
    assert!(!page.contains("Setup verified"));
    let tools = d.get("/dashboard/tools").await.body;
    assert!(tools.contains("Check failed: The proxy refuses clients"), "{tools}");
}

// ---- review round 1 -------------------------------------------------------------------------

/// S1: the setup command beside a client key always aims at this server, as the browser
/// reached it. A link can't change it, forwarding headers count only from a trusted
/// proxy, and a custom address arrives only through the session's own form.
#[tokio::test]
async fn tools_never_aims_a_key_at_an_address_from_a_link() {
    let d = serve("tools-address", "", true, Default::default()).await;
    d.sign_in().await;
    let page = d.get("/dashboard/tools?address=http://evil.example").await.body;
    assert!(
        !page.contains("evil.example"),
        "a GET parameter changed the destination"
    );
    assert!(page.contains(&followed(&d.base, "shell", "")), "{page}");
    let forged = d
        .send(
            d.client
                .get(format!("{}/dashboard/tools", d.base))
                .header("x-forwarded-host", "evil.example")
                .header("x-forwarded-proto", "https"),
        )
        .await
        .body;
    assert!(
        !forged.contains("evil.example") && !forged.contains("https://"),
        "untrusted forwarding headers"
    );
    // The address form: CSRF-protected, validated, kept in the session.
    let p = d
        .post(
            "/dashboard/tools/address",
            &[("address", "https://tunnel.example"), ("_csrf", "")],
        )
        .await;
    assert_eq!(p.status, 403, "no token");
    for bad in [
        "https://user:pw@evil.example",
        "javascript:alert(1)",
        "evil.example",
        "https://x.example/?k=1",
    ] {
        let p = d.post("/dashboard/tools/address", &[("address", bad)]).await;
        assert_eq!(p.status, 303);
        let page = d.get("/dashboard/tools").await.body;
        assert!(page.contains("Use an absolute http:// or https:// address"), "{bad}");
        assert!(
            !page.contains("evil.example") || !page.contains("BASE_URL=https://user"),
            "{bad}"
        );
    }
    d.post(
        "/dashboard/tools/address",
        &[("address", "https://tunnel.example/proxy/")],
    )
    .await;
    let page = d.get("/dashboard/tools").await.body;
    assert!(
        page.contains("ANTHROPIC_BASE_URL=https://tunnel.example/proxy"),
        "{page}"
    );
    d.post("/dashboard/tools/address", &[("reset", "1")]).await;
    assert!(!d.get("/dashboard/tools").await.body.contains("tunnel.example"));
    // Behind a trusted proxy, its forwarding headers decide.
    let t = serve(
        "tools-trusted",
        "server:\n  trusted-proxies: ['127.0.0.1']\n",
        true,
        Default::default(),
    )
    .await;
    t.sign_in().await;
    let page = t
        .send(
            t.client
                .get(format!("{}/dashboard/tools", t.base))
                .header("x-forwarded-host", "proxy.example")
                .header("x-forwarded-proto", "https"),
        )
        .await
        .body;
    assert!(page.contains(&followed("https://proxy.example", "shell", "")), "{page}");
}

/// The proxy address in a snippet the script may refill with a path prefix.
fn followed(base: &str, quote: &str, suffix: &str) -> String {
    format!("<span data-base=\"{base}\" data-quote=\"{quote}\" data-suffix=\"{suffix}\">")
}

/// Q2, Q18: each address in the setup text is marked with its quoting and the path
/// after it, so the script fills in a reverse-proxy prefix in the right syntax; the
/// address form resets rather than pins an address that is the page's own.
#[tokio::test]
async fn tools_marks_each_address_for_its_language() {
    let d = serve("tools-quote", "", true, Default::default()).await;
    d.sign_in().await;
    for (tool, quote, suffix) in [
        ("claude-code", "shell", ""),
        ("codex", "json", "/v1"),
        ("cursor", "plain", "/v1"),
        ("openai-sdk", "json", "/v1"),
        ("anthropic-sdk", "json", ""),
        ("curl", "shell", "/v1/models"),
    ] {
        let page = d.get(&format!("/dashboard/tools?tool={tool}")).await.body;
        assert!(page.contains(&followed(&d.base, quote, suffix)), "{tool}: {page}");
    }
    let page = d.get("/dashboard/tools").await.body;
    assert!(
        page.contains("name=\"page_base\""),
        "the script reports the page's base"
    );
    // The page's own address, prefix included, resets instead of pinning.
    let prefixed = format!("{}/a'b(c)/dashboard/x", d.base);
    d.post(
        "/dashboard/tools/address",
        &[("address", prefixed.as_str()), ("page_base", prefixed.as_str())],
    )
    .await;
    let page = d.get("/dashboard/tools").await.body;
    assert!(!page.contains("Set for this session only"), "{page}");
    assert!(page.contains(&followed(&d.base, "shell", "")), "{page}");
    // Another address is pinned and quoted by the server.
    let other = "https://tunnel.example/a'b";
    d.post(
        "/dashboard/tools/address",
        &[("address", other), ("page_base", prefixed.as_str())],
    )
    .await;
    let page = d.get("/dashboard/tools").await.body;
    assert!(page.contains("Set for this session only"), "{page}");
    assert!(
        page.contains("ANTHROPIC_BASE_URL=&#39;https://tunnel.example/a&#39;\\&#39;&#39;b&#39;")
            || page.contains("ANTHROPIC_BASE_URL='https://tunnel.example/a'\\''b'"),
        "{page}"
    );
    assert!(page.contains(&format!("data-hide-at=\"{other}\"")), "{page}");
}

/// S2: "Write these changes" writes only the text that was reviewed. A draft changed
/// since (in another tab) is refused with a page to review it again.
#[tokio::test]
async fn a_write_is_bound_to_the_reviewed_text() {
    let d = serve("reviewed", "", true, Default::default()).await;
    d.sign_in().await;
    d.post("/dashboard/settings/config/open", &[("path", "routing")]).await;
    let first = "{\n  \"retry\": {\n    \"request-retry\": 5\n  },\n  \"strategy\": \"round-robin\"\n}";
    d.draft("review", "routing", first).await;
    let reviewed = field_value(&d.get("/dashboard/settings/config").await.body, "reviewed").unwrap();
    // Another tab keeps different text in the same draft.
    let second = first.replace("round-robin", "fill-first");
    d.draft("stash", "routing", &second).await;
    let write = d
        .post(
            "/dashboard/settings/config/write",
            &[("path", "routing"), ("reviewed", &reviewed)],
        )
        .await;
    assert_eq!(write.status, 409);
    assert!(write.body.contains("changed after you reviewed it"), "{}", write.body);
    assert!(write.body.contains("fill-first"), "the new text is shown for review");
    let file = std::fs::read_to_string(d.dir.join("config.yaml")).unwrap();
    assert!(!file.contains("request-retry: 5"), "nothing was written");
    // A write without the reviewed revision is refused the same way.
    let p = d.post("/dashboard/settings/config/write", &[("path", "routing")]).await;
    assert_eq!(p.status, 409);
    let again = field_value(&p.body, "reviewed").unwrap();
    assert_ne!(again, reviewed);
    let ok = d
        .post(
            "/dashboard/settings/config/write",
            &[("path", "routing"), ("reviewed", &again)],
        )
        .await;
    assert_eq!(ok.status, 303, "{}", ok.body);
    let file = std::fs::read_to_string(d.dir.join("config.yaml")).unwrap();
    assert!(
        file.contains("request-retry: 5") && file.contains("fill-first"),
        "{file}"
    );
}

/// S4: a keyless proxy (no client keys) with accounts shows its requests; setup is for a
/// proxy without accounts, and the client key in it is optional.
#[tokio::test]
async fn a_keyless_proxy_with_accounts_shows_its_requests() {
    let d = serve("keyless", "", true, Default::default()).await;
    with_history(&d).await;
    d.sign_in().await;
    assert_eq!(d.management_put("config/access/api-keys", "[]").await, 200);
    let page = d.get("/dashboard/activity?span=60").await.body;
    assert!(page.contains("Requests that finished in the last hour"), "{page}");
    assert!(!page.contains("Set up the proxy"));
    assert!(page.contains("Last hour"), "the window is named");
}

/// S6 and S7: a form sent after the session ended says nothing was submitted and offers
/// to sign in again; signing in returns to the page asked for, and only to a dashboard
/// page.
#[tokio::test]
async fn an_ended_session_returns_to_the_page_after_signing_in() {
    let d = serve("return", "", true, Default::default()).await;
    d.sign_in().await;
    assert_eq!(d.get("/dashboard/ping").await.status, 204, "a live session");
    // The key changes; the browser still holds the old cookie and token.
    assert_eq!(
        d.management_put("config/management/secret-key", "\"another-fake-key\"")
            .await,
        200
    );
    let p = d
        .post(
            "/dashboard/settings/general/strategy",
            &[("strategy", "fill-first"), ("version", "x")],
        )
        .await;
    assert_eq!(p.status, 401);
    assert!(
        p.body.contains("Your session ended. Nothing was submitted."),
        "{}",
        p.body
    );
    assert_eq!(field_value(&p.body, "next").as_deref(), Some("settings/general"));
    assert_eq!(
        d.get("/dashboard/settings/general").await.status,
        303,
        "a real page (sign-in first)"
    );
    let fragment = d.get("/dashboard/accounts?fragment=1").await;
    assert_eq!(
        (fragment.status, fragment.body.as_str()),
        (401, ""),
        "the script gets a bare 401"
    );
    assert_eq!(d.get("/dashboard/ping").await.status, 401);
    // A page asks to sign in and comes back.
    let p = d.get("/dashboard/settings/keys?provider=xai").await;
    assert_eq!(p.location(), "../sign-in?next=settings%2Fkeys%3Fprovider%3Dxai");
    let form = d.get("/dashboard/sign-in?next=settings%2Fkeys%3Fprovider%3Dxai").await;
    assert_eq!(
        field_value(&form.body, "next").as_deref(),
        Some("settings/keys?provider=xai")
    );
    let key = "another-fake-key";
    let signed = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", key), ("next", "settings/keys?provider=xai"), ("_csrf", "")],
            &[("origin", d.base.as_str())],
        )
        .await;
    assert_eq!(signed.location(), "settings/keys?provider=xai");
    for bad in [
        "//evil.example",
        "https://evil.example/",
        "/dashboard/activity",
        "../v8/management/config",
    ] {
        let p = d
            .post_with(
                "/dashboard/sign-in",
                &[("key", key), ("next", bad), ("_csrf", "")],
                &[("origin", d.base.as_str())],
            )
            .await;
        assert_eq!(p.location(), "activity", "{bad}");
    }
}

/// U2, U9, U13, U14: a detail opens at #detail and closes to its row; the issue count is
/// the same on every page; the key field suits a password manager.
#[tokio::test]
async fn details_badges_and_the_key_field_follow_the_review() {
    let d = serve("polish", "", true, Default::default()).await;
    with_history(&d).await;
    assert!(
        d.get("/dashboard/sign-in")
            .await
            .body
            .contains("autocomplete=\"current-password\"")
    );
    d.sign_in().await;
    let list = d.get("/dashboard/activity?span=60").await.body;
    assert!(list.contains("#detail\""), "rows open the detail at #detail");
    let detail = d.get("/dashboard/activity?span=60&open=1").await.body;
    assert!(detail.contains("id=\"detail\" tabindex=\"-1\""), "{detail}");
    assert!(
        detail.contains("span=60#req-1\" data-close"),
        "Close returns to the row"
    );
    assert!(
        !detail.contains("aria-pressed=\"false\" href")
            && !list.contains("<a class=\"btn quiet\" href=\"activity?span=60&amp;charts=full\" aria-pressed")
    );
    let badge = |page: &str| {
        page.split("class=\"issues-link\"")
            .nth(1)
            .map(|s| s[..s.find("</a>").unwrap()].to_owned())
    };
    let expected = badge(&list).expect("the failed request is an issue");
    for path in [
        "/dashboard/usage",
        "/dashboard/settings",
        "/dashboard/tools",
        "/dashboard/accounts",
    ] {
        assert_eq!(
            badge(&d.get(path).await.body).as_deref(),
            Some(expected.as_str()),
            "{path}"
        );
    }
}

// ---- review round 2 -------------------------------------------------------------------------

/// R2: signing in again keeps the screen and its filters but drops the details, whose
/// numbers belong to the old session.
#[tokio::test]
async fn re_sign_in_drops_session_local_details() {
    let d = serve("relocal", "", true, Default::default()).await;
    let p = d.get("/dashboard/activity?span=60&open=3&log=1").await;
    assert_eq!(p.location(), "sign-in?next=activity%3Fspan%3D60");
    let p = d.get("/dashboard/activity/server?kind=problems&open=9").await;
    assert_eq!(p.location(), "../sign-in?next=activity%2Fserver%3Fkind%3Dproblems");
    let signed = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", KEY), ("next", "activity?span=60&open=3&log=1"), ("_csrf", "")],
            &[("origin", d.base.as_str())],
        )
        .await;
    assert_eq!(signed.location(), "activity?span=60");
}

/// R3: the keyless setup check applies the listener's keyless rule to where the
/// dashboard was opened from: a relayed (forwarded) request is refused, as a tool there
/// would be.
#[tokio::test]
async fn the_keyless_setup_check_follows_the_keyless_admission_rule() {
    let d = serve("keylesscheck", "", true, Default::default()).await;
    d.sign_in().await;
    assert_eq!(d.management_put("config/access/api-keys", "[]").await, 200);
    d.get("/dashboard/activity").await;
    let relayed = d
        .post_with(
            "/dashboard/activity/setup",
            &[],
            &[("origin", d.base.as_str()), ("x-forwarded-for", "203.0.113.9")],
        )
        .await;
    assert_eq!(relayed.status, 303);
    let page = d.get("/dashboard/activity").await.body;
    assert!(
        page.contains("A tool where you opened this dashboard would be refused"),
        "{page}"
    );
    assert!(page.contains("only clients on this machine"), "{page}");
    d.post("/dashboard/activity/setup", &[]).await;
    let page = d.get("/dashboard/activity").await.body;
    assert!(!page.contains("would be refused"), "a local tool is admitted: {page}");
}

/// R8: an upload after the session ended says nothing was submitted and returns to Add
/// account; signing out of an ended session simply goes to sign-in.
#[tokio::test]
async fn ended_sessions_answer_uploads_and_sign_out_plainly() {
    let d = serve("endedupload", "", true, Default::default()).await;
    d.sign_in().await;
    let token = d.csrf.lock().unwrap().clone();
    assert_eq!(
        d.management_put("config/management/secret-key", "\"another-fake-key\"")
            .await,
        200
    );
    let boundary = "XdashboardX";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{token}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.json\"\r\nContent-Type: application/json\r\n\r\n{{}}\r\n--{boundary}--\r\n"
    );
    let p = d
        .send(
            d.client
                .post(format!("{}/dashboard/add-account/upload", d.base))
                .header("content-type", format!("multipart/form-data; boundary={boundary}"))
                .header("origin", d.base.clone())
                .body(body),
        )
        .await;
    assert_eq!(p.status, 401);
    assert!(
        p.body.contains("Your session ended. Nothing was submitted."),
        "{}",
        p.body
    );
    assert_eq!(field_value(&p.body, "next").as_deref(), Some("add-account"));
    let out = d.post("/dashboard/sign-out", &[]).await;
    assert_eq!((out.status, out.location().as_str()), (303, "sign-in"));
}

/// R4, R9, V3, V7, V10, V11: the address follows the page, the issue count is current
/// on any page, the Live label tells the truth, and smaller review items.
#[tokio::test]
async fn round_two_details_hold() {
    let d = serve("round2", "", true, Default::default()).await;
    with_history(&d).await;
    // V10: the error sits above the field.
    let wrong = d
        .post_with(
            "/dashboard/sign-in",
            &[("key", "nope"), ("_csrf", "")],
            &[("origin", d.base.as_str())],
        )
        .await;
    assert!(wrong.body.find("signin-error\"").unwrap() < wrong.body.find("name=\"key\"").unwrap());
    d.sign_in().await;
    // R9: a fresh session's first page already counts the failed request.
    let usage = d.get("/dashboard/usage").await.body;
    assert!(usage.contains("class=\"issues-link\""), "{usage}");
    // R4: the snippet says which address it assumed, for the script to correct.
    let tools = d.get("/dashboard/tools").await.body;
    assert!(tools.contains(&format!("data-base=\"{}\"", d.base)), "{tools}");
    assert!(tools.contains("<noscript>") && tools.contains("reverse-proxy path prefix"));
    assert!(tools.contains("Checked inside the server"));
    // V3: the Live label.
    assert!(
        d.get("/dashboard/activity?span=60")
            .await
            .body
            .contains("data-live-state><span class=\"dot live pulse\"></span><span>Live</span>")
    );
    assert!(
        d.get("/dashboard/activity?span=60&open=1")
            .await
            .body
            .contains("<span>Paused: a request is open</span>")
    );
    d.post("/dashboard/activity/watch", &[("action", "stop")]).await;
    assert!(
        d.get("/dashboard/activity?span=60")
            .await
            .body
            .contains("<span>Stopped: not watching</span>")
    );
    // Q14: the issues line names its own window, whatever the list's window. Q6: a
    // stopped list has no Pause, and its fragment says so for the toolbar.
    let page = d.get("/dashboard/activity?span=60").await.body;
    assert!(page.contains("1 issue in the last 15 minutes"), "{page}");
    assert!(!page.contains("data-pause"), "{page}");
    assert!(page.contains("data-live-text=\"Stopped: not watching\""), "{page}");
    // V7: every OAuth account is disabled, so there is nothing to check.
    assert!(!d.get("/dashboard/accounts").await.body.contains("Check all limits"));
}

/// W1: a stale tab's "Keep as draft" or "Review changes" never overwrites a newer
/// draft; its text comes back on a conflict page to copy from.
#[tokio::test]
async fn a_stale_tab_never_overwrites_a_newer_draft() {
    let d = serve("stale-tab", "", true, Default::default()).await;
    d.sign_in().await;
    d.post("/dashboard/settings/config/open", &[("path", "routing")]).await;
    // Tab A loads the editor; tab B then keeps newer text.
    let shown = field_value(&d.get("/dashboard/settings/config").await.body, "revision").unwrap();
    let newer = "{\n  \"strategy\": \"fill-first\"\n}";
    assert_eq!(d.draft("stash", "routing", newer).await.status, 303);
    for action in ["stash", "review", "continue"] {
        let stale = d
            .post(
                &format!("/dashboard/settings/config/{action}"),
                &[
                    ("path", "routing"),
                    ("text", "{\"from-tab-a\": 1}"),
                    ("revision", &shown),
                ],
            )
            .await;
        assert_eq!(stale.status, 409, "{action}");
        assert!(stale.body.contains("changed in another tab"), "{}", stale.body);
        assert!(
            stale.body.contains("id=\"routing-recovered\""),
            "A's text is shown back"
        );
        assert!(stale.body.contains("from-tab-a"), "{action}");
        let text = stale
            .body
            .split("id=\"routing-text\"")
            .nth(1)
            .and_then(|t| t.split_once("</textarea>"))
            .map(|(t, _)| t.to_owned())
            .unwrap();
        assert!(
            text.contains("fill-first") && !text.contains("from-tab-a"),
            "B's draft kept: {text}"
        );
    }
    // Dismissing the recovered text leaves the draft as it is.
    d.post("/dashboard/settings/config/dismiss", &[("path", "routing")])
        .await;
    let page = d.get("/dashboard/settings/config").await.body;
    assert!(
        !page.contains("routing-recovered") && page.contains("fill-first"),
        "{page}"
    );
}

/// P1: a draft another tab wrote, closed or discarded is reopened from the server's copy,
/// and the text a stale page sent comes back on the recovery page.
#[tokio::test]
async fn a_closed_draft_shows_the_sent_text_back() {
    let d = serve("gone-draft", "", true, Default::default()).await;
    d.sign_in().await;
    d.post("/dashboard/settings/config/open", &[("path", "routing")]).await;
    let shown = field_value(&d.get("/dashboard/settings/config").await.body, "revision").unwrap();
    // Another tab discards the draft.
    assert_eq!(
        d.post(
            "/dashboard/settings/config/discard",
            &[("path", "routing"), ("revision", &shown)]
        )
        .await
        .status,
        303
    );
    for action in ["stash", "review", "continue"] {
        let p = d
            .post(
                &format!("/dashboard/settings/config/{action}"),
                &[
                    ("path", "routing"),
                    ("text", "{\"sent-from-a\": 1}"),
                    ("revision", &shown),
                ],
            )
            .await;
        assert_eq!(p.status, 409, "{action}");
        assert!(p.body.contains("id=\"routing-recovered\""), "{}", p.body);
        assert!(p.body.contains("sent-from-a"), "{action}");
        assert!(p.body.contains("id=\"routing-text\""), "the editor is open again");
        d.post("/dashboard/settings/config/dismiss", &[("path", "routing")])
            .await;
        let now = field_value(&d.get("/dashboard/settings/config").await.body, "revision").unwrap();
        d.post(
            "/dashboard/settings/config/discard",
            &[("path", "routing"), ("revision", &now)],
        )
        .await;
    }
}
