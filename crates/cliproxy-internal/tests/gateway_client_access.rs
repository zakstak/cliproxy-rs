//! Who may use a keyless proxy, and which management requests count towards a ban,
//! through the binary's middleware stack (crates/cliproxy/src/main.rs, without Home and
//! observability) over a real loopback socket. Each request's peer comes from
//! `X-Test-Peer`, recorded as the listener records it, and defaults to loopback. Go
//! v8.0.35 is open with no client keys, grants CORS to every origin and counts missing
//! management keys (docs/DIFFERENCES-FROM-GO.md "Keyless proxy").
//!
//! Every server has a private config and auth-dir and no upstream: no request here
//! reaches a provider, and only loopback sockets are opened.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use cliproxy_internal::config::Config;
use cliproxy_internal::gateway::management::{self, Management};
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;

const LOCAL: &str = "127.0.0.1:40000";
const REMOTE: &str = "203.0.113.5:40000";
const EVIL: &str = "https://evil.example";
const KEY: &str = "fake-management";
const CLIENT_KEY: &str = "fake-client";
const WRONG: &str = "Bearer fake-wrong";
const FROM_MACHINE: &str = "only clients on this machine";
const FROM_WEBSITE: &str = "requests from other websites are refused";
const ADDRESSED: &str = "only requests addressed to localhost or a loopback address";
const MANAGEMENT_REFUSED: &str = r#"{"error":"management requests from another website are refused"}"#;
const CONFIG: &str = "/v8/management/config";

struct Server {
    base: String,
    dir: PathBuf,
    rt: Arc<cliproxy_internal::runtime::Runtime>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Reply {
    status: u16,
    headers: http::HeaderMap,
    body: String,
}

impl Reply {
    fn allow_origin(&self) -> Option<&str> {
        self.headers
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap())
    }
}

/// The peer the listener would record, from `X-Test-Peer`.
async fn peer(mut req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let peer: SocketAddr = req
        .headers()
        .get("x-test-peer")
        .map_or(LOCAL, |v| v.to_str().unwrap())
        .parse()
        .unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
    next.run(req).await
}

fn config_text(dir: &std::path::Path, extra: &str) -> String {
    let hash = bcrypt::hash(KEY, 4).unwrap();
    format!(
        "server:\n  port: 0\nmanagement:\n  secret-key: '{hash}'\n  allow-remote: true\nauth-dir: {}\n{extra}",
        dir.join("auth").display()
    )
}

/// A server with a private auth-dir, the management key [`KEY`] (remote management
/// allowed, so only the website check can refuse a remote key), and `extra` (YAML).
async fn serve(extra: &str) -> Server {
    let dir = std::env::temp_dir().join(format!("cpa-client-access-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    let path = dir.join("config.yaml");
    std::fs::write(&path, config_text(&dir, extra)).unwrap();
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        Config::load(&path).unwrap(),
        vec![],
        Executors {
            // Nothing listens here; no request in this file reaches an upstream.
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            meta: Default::default(),
            xai: Default::default(),
        },
    ));
    let options = management::Options {
        // Never read MANAGEMENT_PASSWORD from the environment running the tests.
        management_password: Some(String::new()),
        log_dir: Some(dir.join("logs")),
        ..Default::default()
    };
    let state = Management::with_options(rt.clone(), path, options);
    let app = cliproxy_internal::gateway::app(rt.clone(), management::router(state.clone()));
    let app = cliproxy_internal::gateway::safe_mode::router(&rt, app);
    let app = app.layer(axum::middleware::from_fn_with_state(rt.clone(), management::cors));
    let app = cliproxy_internal::gateway::request_logging::router(&state, app);
    let app = cliproxy_internal::gateway::body_limit::layer(&rt, app).layer(axum::middleware::from_fn(peer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { base, dir, rt, task }
}

async fn send(server: &Server, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut req =
        cliproxy_internal::net::Client::new().request(method.parse().unwrap(), format!("{}{path}", server.base));
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    Reply {
        status,
        headers,
        body: res.text().await.unwrap(),
    }
}

async fn models(server: &Server, headers: &[(&str, &str)]) -> Reply {
    send(server, "GET", "/v1/models", headers).await
}

#[tokio::test]
async fn keyless_proxy_refuses_other_machines() {
    let s = serve("").await;
    for peer in [
        REMOTE,
        "192.168.1.20:5000",
        "[2001:db8::1]:5000",
        "[::ffff:203.0.113.5]:5000",
    ] {
        let r = models(&s, &[("x-test-peer", peer)]).await;
        assert_eq!(r.status, 403, "{peer}: {}", r.body);
        assert!(r.body.contains(FROM_MACHINE), "{peer}: {}", r.body);
    }
}

#[tokio::test]
async fn keyless_proxy_serves_this_machine() {
    let s = serve("").await;
    for peer in [LOCAL, "127.0.0.2:5000", "[::1]:5000", "[::ffff:127.0.0.1]:5000"] {
        let r = models(&s, &[("x-test-peer", peer)]).await;
        assert_eq!(r.status, 200, "{peer}: {}", r.body);
        // No Origin, so no CORS grant is needed.
        assert_eq!(r.allow_origin(), None, "{peer}");
    }
    // A loopback page that sends no Sec-Fetch-Site gets its own origin back.
    let r = models(&s, &[("origin", "http://localhost:3000")]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.allow_origin(), Some("http://localhost:3000"));
    assert!(
        r.headers.get_all("vary").iter().any(|v| v == "Origin"),
        "an echoed origin varies"
    );
    // A same-origin browser request (a page the proxy itself serves).
    let r = models(&s, &[("sec-fetch-site", "same-origin")]).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn keyless_proxy_refuses_other_websites() {
    let s = serve("").await;
    for headers in [
        &[("origin", EVIL)][..],
        &[("origin", "null")],
        &[("origin", "app://desktop.example")],
        &[("origin", "http://localhost.evil.example")],
        &[("sec-fetch-site", "cross-site")],
        &[("sec-fetch-site", "same-site"), ("origin", "http://localhost:3000")],
    ] {
        let r = models(&s, headers).await;
        assert_eq!(r.status, 403, "{headers:?}: {}", r.body);
        assert!(r.body.contains(FROM_WEBSITE), "{headers:?}: {}", r.body);
        assert_eq!(r.allow_origin(), None, "{headers:?}");
    }
    // The preflight still ends in 204, but grants nothing to another site.
    let r = send(
        &s,
        "OPTIONS",
        "/v1/chat/completions",
        &[("origin", EVIL), ("access-control-request-headers", "authorization")],
    )
    .await;
    assert_eq!(r.status, 204);
    assert_eq!(r.allow_origin(), None);
    assert!(r.headers.get("access-control-allow-headers").is_none());
}

#[tokio::test]
async fn keyless_proxy_treats_a_relaying_loopback_peer_as_remote() {
    let s = serve("").await;
    for header in ["x-forwarded-for", "x-real-ip", "cf-connecting-ip"] {
        let r = models(&s, &[(header, "198.51.100.7")]).await;
        assert_eq!(r.status, 403, "{header}: {}", r.body);
        assert!(r.body.contains(FROM_MACHINE), "{header}: {}", r.body);
    }
    let r = models(&s, &[("forwarded", "for=198.51.100.7")]).await;
    assert_eq!(r.status, 403, "{}", r.body);
}

/// A page on a name that resolves to 127.0.0.1 sends same-origin requests with no
/// `Origin`; only the `Host` gives it away.
#[tokio::test]
async fn keyless_proxy_refuses_names_other_than_localhost() {
    let s = serve("").await;
    for host in [
        "attacker.example",
        "attacker.example:8317",
        "127.0.0.1.nip.io",
        "localhost.attacker.example",
    ] {
        let r = models(&s, &[("host", host), ("sec-fetch-site", "same-origin")]).await;
        assert_eq!(r.status, 403, "{host}: {}", r.body);
        assert!(r.body.contains(ADDRESSED), "{host}: {}", r.body);
        assert_eq!(r.allow_origin(), None, "{host}");
    }
    // What native clients on this machine send.
    for host in [
        "localhost:8317",
        "LOCALHOST",
        "localhost.",
        "app.localhost:8317",
        "127.0.0.1:8317",
        "127.0.0.2",
        "[::1]:8317",
    ] {
        let r = models(&s, &[("host", host)]).await;
        assert_eq!(r.status, 200, "{host}: {}", r.body);
    }
}

/// The Responses WebSocket and the Realtime routes have their own entry points; each
/// applies the same rule before its handler.
#[tokio::test]
async fn keyless_websocket_and_realtime_routes_stay_local() {
    let s = serve("").await;
    for (method, path, wire) in [
        ("GET", "/v1/responses", "gin"),
        ("POST", "/v1/live", "gin"),
        ("POST", "/v1/realtime/client_secrets", "openai"),
        ("POST", "/v1/realtime/calls", "openai"),
    ] {
        for headers in [&[("x-test-peer", REMOTE)][..], &[("origin", EVIL)]] {
            let r = send(&s, method, path, headers).await;
            assert_eq!(r.status, 403, "{method} {path} {headers:?}: {}", r.body);
            let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            let message = match wire {
                "gin" => body["error"].as_str(),
                _ => {
                    assert_eq!(body["error"]["code"], "client_access_refused", "{path}");
                    body["error"]["message"].as_str()
                }
            };
            assert!(
                message.unwrap().contains("no client keys are configured"),
                "{path}: {}",
                r.body
            );
        }
        // A local client gets past access control to the handler.
        let r = send(&s, method, path, &[]).await;
        assert!(
            ![401, 403, 404].contains(&r.status),
            "{method} {path}: {} {}",
            r.status,
            r.body
        );
    }
}

#[tokio::test]
async fn allow_open_access_restores_the_open_proxy() {
    let s = serve("access:\n  allow-open-access: true\n").await;
    for headers in [
        &[("x-test-peer", REMOTE)][..],
        &[("x-forwarded-for", "198.51.100.7")],
        &[("origin", EVIL), ("sec-fetch-site", "cross-site")],
        &[("host", "attacker.example")],
    ] {
        let r = models(&s, headers).await;
        assert_eq!(r.status, 200, "{headers:?}: {}", r.body);
        assert_eq!(r.allow_origin(), Some("*"), "{headers:?}");
    }
    let r = send(&s, "OPTIONS", "/v1/chat/completions", &[("origin", EVIL)]).await;
    assert_eq!((r.status, r.allow_origin()), (204, Some("*")));
}

/// The setting applies on reload, without a restart, in both directions.
#[tokio::test]
async fn allow_open_access_follows_config_reloads() {
    let s = serve("").await;
    let remote = [("x-test-peer", REMOTE)];
    assert_eq!(models(&s, &remote).await.status, 403);
    let open = Config::parse(&config_text(&s.dir, "access:\n  allow-open-access: true\n")).unwrap();
    assert!(s.rt.publish_config(open));
    assert_eq!(models(&s, &remote).await.status, 200);
    let closed = Config::parse(&config_text(&s.dir, "access:\n  allow-open-access: false\n")).unwrap();
    assert!(s.rt.publish_config(closed));
    assert_eq!(models(&s, &remote).await.status, 403);
}

/// Client keys are the supported way to serve other machines: keyed configs behave as
/// before, whatever `allow-open-access` says.
#[tokio::test]
async fn client_keys_behave_as_before() {
    for extra in [
        format!("access:\n  api-keys: [{CLIENT_KEY}]\n"),
        format!("access:\n  api-keys: [{CLIENT_KEY}]\n  allow-open-access: true\n"),
    ] {
        let s = serve(&extra).await;
        let r = models(&s, &[("x-test-peer", REMOTE)]).await;
        assert_eq!((r.status, r.body.as_str()), (401, r#"{"error":"Missing API key"}"#));
        assert_eq!(r.allow_origin(), Some("*"));
        let bearer = format!("Bearer {CLIENT_KEY}");
        let bearer = bearer.as_str();
        for headers in [
            &[("x-test-peer", REMOTE), ("authorization", bearer)][..],
            &[("x-forwarded-for", "198.51.100.7"), ("authorization", bearer)],
            &[("host", "proxy.example"), ("x-api-key", CLIENT_KEY)],
            &[
                ("origin", EVIL),
                ("sec-fetch-site", "cross-site"),
                ("authorization", bearer),
            ],
        ] {
            let r = models(&s, headers).await;
            assert_eq!(r.status, 200, "{extra} {headers:?}: {}", r.body);
            assert_eq!(r.allow_origin(), Some("*"), "{headers:?}");
        }
        let r = send(&s, "OPTIONS", "/v1/chat/completions", &[("origin", EVIL)]).await;
        assert_eq!((r.status, r.allow_origin()), (204, Some("*")));
    }
}

#[tokio::test]
async fn cross_origin_management_requests_are_refused_and_never_ban() {
    let s = serve("").await;
    for i in 0..6 {
        let headers: &[(&str, &str)] = if i % 2 == 0 {
            &[("origin", EVIL), ("authorization", WRONG)]
        } else {
            &[("sec-fetch-site", "cross-site"), ("authorization", WRONG)]
        };
        let r = send(&s, "GET", CONFIG, headers).await;
        assert_eq!((r.status, r.body.as_str()), (403, MANAGEMENT_REFUSED), "{headers:?}");
        assert_eq!(r.allow_origin(), None);
        assert!(r.headers.contains_key("x-cpa-version"));
    }
    // Even the right key from another site is refused.
    let right = format!("Bearer {KEY}");
    let right = right.as_str();
    let r = send(&s, "GET", CONFIG, &[("origin", EVIL), ("authorization", right)]).await;
    assert_eq!((r.status, r.body.as_str()), (403, MANAGEMENT_REFUSED));
    let r = send(&s, "OPTIONS", CONFIG, &[("origin", EVIL)]).await;
    assert_eq!((r.status, r.allow_origin()), (204, None));
    for headers in [
        &[("origin", "null"), ("authorization", WRONG)][..],
        &[("sec-fetch-site", "same-site"), ("authorization", WRONG)],
        &[("origin", "http://127.0.0.1:1"), ("authorization", WRONG)],
        &[
            ("origin", EVIL),
            ("x-forwarded-host", "dash.example"),
            ("authorization", WRONG),
        ],
    ] {
        let r = send(&s, "GET", CONFIG, headers).await;
        assert_eq!((r.status, r.body.as_str()), (403, MANAGEMENT_REFUSED), "{headers:?}");
    }
    // A reverse proxy that names the public host in X-Forwarded-Host.
    let r = send(
        &s,
        "GET",
        CONFIG,
        &[
            ("origin", "https://dash.example"),
            ("x-forwarded-host", "dash.example"),
            ("authorization", right),
        ],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Not banned, and the dashboard on the server's own origin still works.
    let own = s.base.clone();
    let r = send(
        &s,
        "GET",
        CONFIG,
        &[
            ("origin", own.as_str()),
            ("sec-fetch-site", "same-origin"),
            ("authorization", right),
        ],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.allow_origin(), None, "management grants no CORS");
    // Behind a reverse proxy that rewrites Host, the browser's Sec-Fetch-Site decides.
    let r = send(
        &s,
        "GET",
        CONFIG,
        &[
            ("origin", "https://dash.example"),
            ("sec-fetch-site", "same-origin"),
            ("authorization", right),
        ],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

/// The dashboard page and the requests it sends from its own origin, with and without
/// client keys, from this machine and (with `allow-remote`) from another.
#[tokio::test]
async fn the_dashboard_keeps_working_from_its_own_origin() {
    for extra in ["".to_owned(), format!("access:\n  api-keys: [{CLIENT_KEY}]\n")] {
        let s = serve(&extra).await;
        let page = send(&s, "GET", "/management.html", &[("sec-fetch-site", "none")]).await;
        assert_eq!(page.status, 200, "{extra}: {}", page.status);
        let own = s.base.clone();
        let right = format!("Bearer {KEY}");
        for peer in [LOCAL, REMOTE] {
            let r = send(
                &s,
                "GET",
                CONFIG,
                &[
                    ("x-test-peer", peer),
                    ("origin", own.as_str()),
                    ("sec-fetch-site", "same-origin"),
                    ("authorization", right.as_str()),
                ],
            )
            .await;
            assert_eq!(r.status, 200, "{extra} {peer}: {}", r.body);
            assert_eq!(r.allow_origin(), None, "management grants no CORS");
        }
        // `X-Management-Key` from a script (no Origin) is unaffected.
        let r = send(&s, "GET", CONFIG, &[("x-management-key", KEY)]).await;
        assert_eq!(r.status, 200, "{extra}: {}", r.body);
    }
}

#[tokio::test]
async fn missing_management_keys_never_ban() {
    let s = serve("").await;
    for _ in 0..6 {
        let r = send(&s, "GET", CONFIG, &[]).await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (401, r#"{"error":"missing management key"}"#)
        );
    }
    let right = format!("Bearer {KEY}");
    let r = send(&s, "GET", CONFIG, &[("authorization", right.as_str())]).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn wrong_management_keys_from_the_own_origin_still_ban() {
    let s = serve("").await;
    let own = s.base.clone();
    for _ in 0..5 {
        let r = send(&s, "GET", CONFIG, &[("origin", own.as_str()), ("authorization", WRONG)]).await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (401, r#"{"error":"invalid management key"}"#)
        );
    }
    let right = format!("Bearer {KEY}");
    let r = send(
        &s,
        "GET",
        CONFIG,
        &[("origin", own.as_str()), ("authorization", right.as_str())],
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(
        r.body.contains("IP banned due to too many failed attempts"),
        "{}",
        r.body
    );
}
