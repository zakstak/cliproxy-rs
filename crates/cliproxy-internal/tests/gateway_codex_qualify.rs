//! #29: the cross-path qualification matrix for the native Codex routes, through the real
//! router against capturing loopback upstreams. Each pinned contract request
//! (`cliproxy_internal::providers::codex_contract`: first-party source and the unknown-fields probe) plus a
//! large tool-schema body goes over every transport (HTTP streamed, HTTP buffered, a
//! WebSocket turn on an upstream socket and a WebSocket turn over HTTP) to every profile a
//! loopback can stand for (`chatgpt`, `compatible` and Sign in with ChatGPT; the `api-key`
//! profile is `compatible` on `api.openai.com`, which a loopback cannot be). Compaction,
//! an alias, an interrupted response and a truncated stream complete the matrix.
//!
//! Expected bytes come from the fixtures and the client's own input, never from proxy
//! output. A permitted transformation (`docs/codex/CONTRACT.md`) is applied to the
//! client's bytes explicitly where it applies: `stream: true` for a buffered `chatgpt`
//! client and for a WebSocket turn over HTTP, the `type` tag removed for a WebSocket turn
//! over HTTP, the routed `model` for an alias. Every upstream request also carries only
//! the credential's own token: no client key or client cookie crosses the proxy.
//!
//! Per-feature tests cover the native HTTP, WebSocket, translated and identity rules
//! in docs/codex/CONTRACT.md. Loopback upstreams, fake tokens and a private `auth-dir`
//! only.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::HeaderMap;
use cliproxy_internal::config::Config;
use cliproxy_internal::credential::Credential;
use cliproxy_internal::gateway::testing::codex_capture::{CaptureUpstream, Reply, Script};
use cliproxy_internal::net::ws::message::Message;
use cliproxy_internal::protocol::codex_body::{CodexBody, Kind};
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::codex_contract::fixture;
use futures_util::StreamExt;

const CLIENT_KEY: &str = "client-key-QUALIFY";
const CLIENT_COOKIE: &str = "sid=client-cookie-QUALIFY";
const CODEX_UA: &str = "codex_cli_rs/0.160.0 (Linux; x86_64) xterm-256color";

/// A private, empty `auth-dir`, removed when dropped: credential loading never falls back
/// to `~/.cli-proxy-api`.
struct AuthDir(std::path::PathBuf);

impl AuthDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("cpa-it-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for AuthDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Profile {
    Chatgpt,
    Compatible,
    Siwc,
}

const PROFILES: [Profile; 3] = [Profile::Chatgpt, Profile::Compatible, Profile::Siwc];

impl Profile {
    /// The upstream `Authorization` the credential's own token gives.
    fn bearer(self) -> &'static str {
        match self {
            Profile::Chatgpt => "Bearer at-FAKE",
            Profile::Compatible => "Bearer key-FAKE",
            Profile::Siwc => "Bearer siwc-at-FAKE",
        }
    }
}

fn credential(profile: Profile, base_url: &str, websockets: bool) -> Credential {
    let mut metadata = serde_json::json!({
        "type": "codex",
        "access_token": "at-FAKE",
        "account_id": "acct-FAKE",
        "expired": "2099-01-01T00:00:00Z",
    });
    if profile == Profile::Siwc {
        metadata["use_siwc"] = true.into();
        metadata["siwc"] = serde_json::json!({"access_token": "siwc-at-FAKE", "expired": "2099-01-01T00:00:00Z"});
    }
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/codex.json"),
        metadata.as_object().unwrap().clone(),
    )
    .unwrap();
    for (key, value) in [("base_url", base_url), ("plan_type", "plus")] {
        credential.attributes.insert(key.into(), value.into());
    }
    // The historical first-party fixtures name GPT-5.5, which a ChatGPT login no longer
    // registers (#235). The plan registers GPT-6.3 Astra for the media fixtures (#302).
    credential = cliproxy_internal::gateway::testing::fixture_models(credential, &["gpt-5.5"]);
    if profile == Profile::Compatible {
        credential.attributes.insert("api_key".into(), "key-FAKE".into());
    }
    if websockets {
        credential.attributes.insert("websockets".into(), "true".into());
    }
    credential
}

struct Proxy {
    addr: String,
    upstream: CaptureUpstream,
    _auth_dir: AuthDir,
}

async fn proxy(script: Script, extra: &str, credentials: impl FnOnce(&str) -> Vec<Credential>) -> Proxy {
    let upstream = CaptureUpstream::start(script).await;
    let auth_dir = AuthDir::new();
    let cfg = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [{CLIENT_KEY}]\n{}",
        auth_dir.0.display(),
        extra.replace("{upstream}", &upstream.base_url)
    ))
    .unwrap();
    let mut all = cliproxy_internal::config::credentials::from_config(&cfg);
    all.extend(credentials(&upstream.base_url));
    let executors = Executors {
        claude: cliproxy_internal::providers::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: cliproxy_internal::providers::codex::CodexExecutor::new().unwrap(),
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(cfg, all, executors));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, cliproxy_internal::gateway::router(rt))
            .await
            .unwrap()
    });
    Proxy {
        addr,
        upstream,
        _auth_dir: auth_dir,
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A fixture body with the matrix's model in place of `gpt-test`: the client's bytes.
fn client_body(name: &str) -> String {
    text(&fixture(name).bytes()).replacen(r#""model":"gpt-test""#, r#""model":"gpt-5.5""#, 1)
}

/// A large tool-schema request: 240 function tools whose schemas hold 30 properties each,
/// with escapes, `null`, `false`, raw number spellings and unknown keywords that any
/// re-serialization would change. About 1 MB.
fn large_schema_body() -> String {
    let mut tools = Vec::with_capacity(240);
    for t in 0..240 {
        let mut properties = Vec::with_capacity(30);
        for p in 0..30 {
            properties.push(format!(
                r#""field_{t}_{p}" : {{"type":"string","description":"caf\u00e9 \"quoted\" {p}","default":null,"x-future":false,"maxLength":1.50e2,"enum":["a","b",null]}}"#
            ));
        }
        tools.push(format!(
            r#"{{"type":"function","name":"tool_{t}","description":"Tool {t}.","strict":false,"parameters":{{"type":"object","additionalProperties":false,"properties":{{{}}},"required":[],"x-future-keyword":{{"n":12345678901234567890}}}}}}"#,
            properties.join(",")
        ));
    }
    format!(
        r#"{{"model":"gpt-5.5","stream":true,"input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":"use the tools"}}]}}],"tools":[{}],"tool_choice":"auto","parallel_tool_calls":false,"reasoning":null,"store":false,"include":["reasoning.encrypted_content"],"prompt_cache_key":"pck-qualify","prompt_cache_options":{{"ttl":"30m"}}}}"#,
        tools.join(",")
    )
}

/// The native request bodies of the matrix.
fn bodies() -> Vec<(&'static str, String)> {
    vec![
        ("http-request-full", client_body("http-request-full")),
        ("http-request-lite", client_body("http-request-lite")),
        ("http-request-minimal", client_body("http-request-minimal")),
        // First-party compaction v2: an ordinary streamed request ending in a
        // `compaction_trigger` item (core/src/compact_remote_v2_attempt.rs:228).
        ("http-request-compaction", client_body("http-request-compaction")),
        (
            "probe-request-unknown-fields",
            client_body("probe-request-unknown-fields"),
        ),
        ("large-schema", large_schema_body()),
        // FP1 (#115) source-refresh evidence at openai/codex main `5c3ff1dabf64`, not the
        // contract pin: multimodal tool-output items, file-backed audio included.
        (
            "http-request-tool-output-media",
            client_body("http-request-tool-output-media"),
        ),
        // #302: GPT-6.3 Astra audio and video understanding as OpenAI's guides document
        // them (provider-docs evidence): file-backed and inline audio, a hosted video read
        // and a stateless client video read continuation with its frames and audio.
        ("http-request-audio-inputs", client_body("http-request-audio-inputs")),
        ("http-request-video-hosted", client_body("http-request-video-hosted")),
        (
            "http-request-video-client-replay",
            client_body("http-request-video-client-replay"),
        ),
    ]
}

/// `body` with top-level `key` set to `value`: how the matrix builds a client variant or
/// applies a permitted transformation to the client's bytes.
fn with(body: &str, key: &str, value: &str) -> String {
    text(&CodexBody::parse(body.as_bytes()).unwrap().with_member(key, value))
}

fn without(body: &str, key: &str) -> String {
    text(&CodexBody::parse(body.as_bytes()).unwrap().without_member(key))
}

fn is_true(body: &str, key: &str) -> bool {
    CodexBody::parse(body.as_bytes())
        .unwrap()
        .get(key)
        .is_some_and(|m| m.kind == Kind::True)
}

/// The headers of a client that authenticates to the proxy with its own key and cookie.
fn client_request(builder: cliproxy_internal::net::RequestBuilder) -> cliproxy_internal::net::RequestBuilder {
    builder
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("x-api-key", CLIENT_KEY)
        .header("cookie", CLIENT_COOKIE)
        .header("user-agent", CODEX_UA)
        .header("originator", "codex_cli_rs")
}

/// Credential isolation: the upstream sees the credential's token and nothing of the
/// client's own key or cookie, under any header name.
fn assert_isolated(name: &str, profile: Profile, headers: &HeaderMap) {
    assert_eq!(
        headers["authorization"],
        profile.bearer(),
        "{name}: the credential's token"
    );
    for (header, value) in headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        assert!(
            !value.contains(CLIENT_KEY) && !value.contains("client-cookie-QUALIFY"),
            "{name}: the client's secret reached the upstream as {header}"
        );
    }
}

async fn post(proxy: &Proxy, path: &str, body: &str) -> (u16, String) {
    let response = client_request(cliproxy_internal::net::Client::new().post(format!("http://{}{path}", proxy.addr)))
        .header("content-type", "application/json")
        .body(body.to_owned())
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

/// The terminal event's `response` object of a fixture stream, as the fixture spells it.
fn terminal_response(name: &str) -> String {
    let frames = fixture(name).frames();
    let terminal = CodexBody::parse(frames.last().unwrap()).unwrap();
    text(terminal.get("response").unwrap().raw)
}

/// HTTP, streamed and buffered, on every profile: the client's bytes upstream (with
/// `stream: true` added for a buffered `chatgpt` client, the one permitted body change),
/// the fixture's events or the destination's answer back, unchanged, and only the
/// credential's token upstream.
#[tokio::test]
async fn http_streamed_and_buffered_across_profiles() {
    const JSON: &str =
        r#"{"id":"resp_json","object":"response","status":"completed","output":[],"future_field":[1.50,null,false]}"#;
    for profile in PROFILES {
        for (name, body) in bodies() {
            for stream in [true, false] {
                let client = with(&body, "stream", if stream { "true" } else { "false" });
                let sse_reply = stream || profile == Profile::Chatgpt;
                let reply = if sse_reply {
                    Reply::sse(fixture("sse-completed").bytes())
                } else {
                    Reply::json(200, JSON)
                };
                let proxy = proxy(
                    Script {
                        http: vec![reply],
                        ..Script::default()
                    },
                    "",
                    |url| vec![credential(profile, url, false)],
                )
                .await;
                let case = format!("{profile:?} {name} stream={stream}");
                let (status, answer) = post(&proxy, "/v1/responses", &client).await;
                assert_eq!(status, 200, "{case}: {answer}");
                let want_answer = match (stream, profile) {
                    (true, _) => text(&fixture("sse-completed").bytes()),
                    (false, Profile::Chatgpt) => terminal_response("sse-completed"),
                    (false, _) => JSON.to_owned(),
                };
                assert_eq!(answer, want_answer, "{case}: the client's answer");
                let sent = proxy.upstream.http().pop().expect("an upstream request");
                let want_sent = if !stream && profile == Profile::Chatgpt {
                    with(&client, "stream", "true")
                } else {
                    client.clone()
                };
                assert_eq!(text(&sent.body), want_sent, "{case}: the upstream bytes");
                assert_eq!(sent.uri.path(), "/responses", "{case}");
                assert_isolated(&case, profile, &sent.headers);
            }
        }
    }
}

/// `POST /responses/compact` on every profile (documented for the API; the pinned client
/// uses compaction v2, which the matrices above cover): the client's non-streamed body to
/// `/responses/compact` and the destination's answer back, both unchanged.
#[tokio::test]
async fn compaction_across_profiles() {
    const COMPACTED: &str = r#"{"id":"resp_c","object":"response.compaction","output":[{"type":"compaction","encrypted_content":"OPAQUE-FIXTURE"}],"future":null}"#;
    for profile in PROFILES {
        let proxy = proxy(
            Script {
                http: vec![Reply::json(200, COMPACTED)],
                ..Script::default()
            },
            "",
            |url| vec![credential(profile, url, false)],
        )
        .await;
        let body = with(&client_body("http-request-compaction"), "stream", "false");
        let (status, answer) = post(&proxy, "/v1/responses/compact", &body).await;
        assert_eq!((status, answer.as_str()), (200, COMPACTED), "{profile:?}");
        let sent = proxy.upstream.http().pop().unwrap();
        assert_eq!(sent.uri.path(), "/responses/compact", "{profile:?}");
        assert_eq!(text(&sent.body), body, "{profile:?}: the upstream bytes");
        assert_isolated(&format!("{profile:?} compact"), profile, &sent.headers);
    }
}

async fn websocket(proxy: &Proxy) -> cliproxy_internal::net::ws::WebSocket {
    cliproxy_internal::net::Client::new()
        .websocket(format!("ws://{}/v1/responses", proxy.addr))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("x-api-key", CLIENT_KEY)
        .header("cookie", CLIENT_COOKIE)
        .header("user-agent", CODEX_UA)
        .header("originator", "codex_cli_rs")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap()
}

/// The client's frames until a terminal event, or the close code.
async fn turn(socket: &mut cliproxy_internal::net::ws::WebSocket) -> (Vec<String>, Option<u16>) {
    let mut frames = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap_or_else(|_| panic!("timed out after {frames:?}"));
        match next {
            Some(Ok(Message::Text(t))) => {
                let t = t.as_str().to_owned();
                let done = ["response.completed", "response.incomplete", "response.failed"]
                    .iter()
                    .any(|k| t.contains(&format!("\"type\":\"{k}\"")));
                frames.push(t);
                if done {
                    return (frames, None);
                }
            }
            Some(Ok(Message::Close(frame))) => return (frames, Some(frame.map_or(1005, |f| u16::from(f.code)))),
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return (frames, Some(1006)),
        }
    }
}

/// WebSocket turns on every profile, on an upstream socket and over HTTP: the client's
/// `response.create` reaches the socket as sent, or the HTTP upstream without its tag and
/// with `stream: true`; the client gets each upstream event's payload unchanged, and only
/// the credential's token crosses the proxy.
#[tokio::test]
async fn websocket_turns_across_profiles_and_transports() {
    let events: Vec<String> = fixture("sse-completed").frames().iter().map(|f| text(f)).collect();
    for websockets in [true, false] {
        for profile in PROFILES {
            for (name, body) in bodies() {
                // A turn frame: the HTTP body with the WebSocket tag, `stream` as sent.
                let frame = with(&without(&body, "stream"), "type", r#""response.create""#);
                let script = if websockets {
                    Script {
                        ws: vec![fixture("sse-completed").frames()],
                        ..Script::default()
                    }
                } else {
                    Script {
                        http: vec![Reply::sse(fixture("sse-completed").bytes())],
                        ..Script::default()
                    }
                };
                let proxy = proxy(script, "", |url| vec![credential(profile, url, websockets)]).await;
                let case = format!("websockets={websockets} {profile:?} {name}");
                let mut socket = websocket(&proxy).await;
                socket.send(Message::text(frame.clone())).await.unwrap();
                let (frames, closed) = turn(&mut socket).await;
                assert_eq!(closed, None, "{case}: {frames:?}");
                assert_eq!(frames, events, "{case}: the upstream's events");
                if websockets {
                    let sockets = proxy.upstream.sockets();
                    assert_eq!(text(&sockets[0].frames[0]), frame, "{case}: the client's frame");
                    assert_isolated(&case, profile, &sockets[0].headers);
                } else {
                    let sent = proxy.upstream.http().pop().expect("an HTTP request");
                    let want = with(&without(&frame, "type"), "stream", "true");
                    assert!(!is_true(&frame, "stream"), "{case}: the frame omits stream");
                    assert_eq!(
                        text(&sent.body),
                        want,
                        "{case}: the frame without its tag, stream: true"
                    );
                    assert_isolated(&case, profile, &sent.headers);
                }
            }
        }
    }
}

/// An operator alias routes only `model`, over HTTP and over a WebSocket turn on HTTP:
/// the upstream gets the client's bytes with the model value replaced in place.
#[tokio::test]
async fn an_alias_routes_only_the_model_on_every_transport() {
    let extra = "codex-api-key:\n  - api-key: key-FAKE\n    base-url: {upstream}\n    models:\n      - name: gpt-upstream\n        alias: gpt-alias\n";
    let proxy = proxy(
        Script {
            http: vec![
                Reply::sse(fixture("sse-completed").bytes()),
                Reply::sse(fixture("sse-completed").bytes()),
            ],
            ..Script::default()
        },
        extra,
        |_| Vec::new(),
    )
    .await;
    let body =
        client_body("probe-request-unknown-fields").replacen(r#""model":"gpt-5.5""#, r#""model":"gpt-alias""#, 1);
    let (status, answer) = post(&proxy, "/v1/responses", &body).await;
    assert_eq!(status, 200, "{answer}");
    let sent = proxy.upstream.http().pop().unwrap();
    assert_eq!(
        text(&sent.body),
        with(&body, "model", r#""gpt-upstream""#),
        "HTTP: only the model"
    );
    assert_isolated("alias http", Profile::Compatible, &sent.headers);
    let mut socket = websocket(&proxy).await;
    let frame = with(&body, "type", r#""response.create""#);
    socket.send(Message::text(frame.clone())).await.unwrap();
    let (_, closed) = turn(&mut socket).await;
    assert_eq!(closed, None);
    let sent = proxy.upstream.http().pop().unwrap();
    let want = with(&without(&frame, "type"), "model", r#""gpt-upstream""#);
    assert_eq!(
        text(&sent.body),
        want,
        "WebSocket over HTTP: only the tag and the model"
    );
}

/// An interrupted response and a truncated stream on every profile, over HTTP: the
/// interrupted `response.incomplete` reaches the client unchanged; a stream that ends
/// without a terminal event ends for the client after the events that arrived, with no
/// event the upstream did not send.
#[tokio::test]
async fn interrupted_and_truncated_streams_across_profiles() {
    let incomplete = text(&fixture("sse-incomplete-partial").bytes());
    let completed = text(&fixture("sse-completed").bytes());
    // The first two events of the completed stream, then the end of the body.
    let cut = completed.match_indices("\n\n").nth(1).unwrap().0 + 2;
    let truncated = completed[..cut].to_owned();
    for profile in PROFILES {
        for (name, upstream) in [("interrupted", &incomplete), ("truncated", &truncated)] {
            let proxy = proxy(
                Script {
                    http: vec![Reply::sse(Bytes::from(upstream.clone()))],
                    ..Script::default()
                },
                "",
                |url| vec![credential(profile, url, false)],
            )
            .await;
            let (status, answer) = post(&proxy, "/v1/responses", &client_body("http-request-full")).await;
            assert_eq!(status, 200, "{profile:?} {name}");
            assert_eq!(
                &answer, upstream,
                "{profile:?} {name}: the events that arrived, unchanged"
            );
        }
    }
}

/// Structured failures on every profile, over HTTP: an upstream usage-limit 429 reaches
/// the client with its status and body, and a context-window `response.failed` arrives as
/// the provider's own event, unchanged. Each failure gets its own proxy, because the usage
/// limit cools the only credential.
#[tokio::test]
async fn structured_failures_across_profiles() {
    let limit = text(&fixture("http-error-usage-limit-429").bytes());
    let context = text(&fixture("sse-failed-context-window").bytes());
    for profile in PROFILES {
        let limited = proxy(
            Script {
                http: vec![Reply::json(429, limit.clone())],
                ..Script::default()
            },
            "",
            |url| vec![credential(profile, url, false)],
        )
        .await;
        let (status, answer) = post(&limited, "/v1/responses", &client_body("http-request-full")).await;
        assert_eq!(
            (status, answer.as_str()),
            (429, limit.as_str()),
            "{profile:?}: the usage limit"
        );
        let failed = proxy(
            Script {
                http: vec![Reply::sse(Bytes::from(context.clone()))],
                ..Script::default()
            },
            "",
            |url| vec![credential(profile, url, false)],
        )
        .await;
        let (status, answer) = post(&failed, "/v1/responses", &client_body("http-request-full")).await;
        assert_eq!(
            (status, answer.as_str()),
            (200, context.as_str()),
            "{profile:?}: the context-window event"
        );
    }
}

/// A proxy on `credentials` that keeps its runtime, so a test can read the scheduler's
/// view of an account after a failure.
async fn proxy_with_runtime(
    script: Script,
    credentials: impl FnOnce(&str) -> Vec<Credential>,
) -> (Proxy, Arc<cliproxy_internal::runtime::Runtime>) {
    proxy_with_config(script, "", credentials).await
}

/// [`proxy_with_runtime`] with the configuration fragment `extra`.
async fn proxy_with_config(
    script: Script,
    extra: &str,
    credentials: impl FnOnce(&str) -> Vec<Credential>,
) -> (Proxy, Arc<cliproxy_internal::runtime::Runtime>) {
    let upstream = CaptureUpstream::start(script).await;
    let auth_dir = AuthDir::new();
    let cfg = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [{CLIENT_KEY}]\n{extra}",
        auth_dir.0.display()
    ))
    .unwrap();
    let executors = Executors {
        claude: cliproxy_internal::providers::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: cliproxy_internal::providers::codex::CodexExecutor::new().unwrap(),
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        cfg,
        credentials(&upstream.base_url),
        executors,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let router = cliproxy_internal::gateway::router(rt.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (
        Proxy {
            addr,
            upstream,
            _auth_dir: auth_dir,
        },
        rt,
    )
}

/// A Sign in with ChatGPT credential with its own ID, on `base_url`.
fn siwc_credential(id: &str, base_url: &str) -> Credential {
    let mut credential = credential(Profile::Siwc, base_url, false);
    credential.id = id.into();
    credential
}

async fn post_with_headers(proxy: &Proxy, body: &str) -> (u16, HeaderMap, String) {
    let response =
        client_request(cliproxy_internal::net::Client::new().post(format!("http://{}/v1/responses", proxy.addr)))
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    (status, headers, response.text().await.unwrap())
}

const SIWC_REQUEST_ID: &str = "req_siwc_FIXTURE";

/// FP5 (#119): the request shapes OpenAI's SIWC preview limits document, both tool forms,
/// reach a Sign in with ChatGPT upstream as the client sent them, and the upstream's
/// stream reaches the client unchanged. So does a body with every field, tool and input
/// the limits name as unsupported: the proxy strips nothing to force it through.
#[tokio::test]
async fn siwc_documented_and_unsupported_requests_pass_unchanged() {
    for name in [
        "siwc-request-namespace",
        "siwc-request-additional-tools",
        "siwc-request-unsupported",
    ] {
        let proxy = proxy(
            Script {
                http: vec![Reply::sse(fixture("sse-completed").bytes())],
                ..Script::default()
            },
            "",
            |url| vec![credential(Profile::Siwc, url, false)],
        )
        .await;
        let body = client_body(name);
        let (status, answer) = post(&proxy, "/v1/responses", &body).await;
        assert_eq!(status, 200, "{name}: {answer}");
        assert_eq!(answer, text(&fixture("sse-completed").bytes()), "{name}: the stream");
        let sent = proxy.upstream.http();
        assert_eq!(sent.len(), 1, "{name}: one upstream request");
        assert_eq!(sent[0].uri.path(), "/responses", "{name}");
        assert_eq!(text(&sent[0].body), body, "{name}: the client's bytes");
        assert_isolated(name, Profile::Siwc, &sent[0].headers);
    }
}

/// FP5 (#119): OpenAI's documented SIWC failures reach the client with their status, body
/// (`error.code`, `error.param`, or the `detail` admission shape) and `x-request-id`, and
/// with no `Retry-After` or reset time the upstream did not send. A capability refusal is
/// not resent on another SIWC account. No failure here refuses the credential's tokens,
/// so the account's native ChatGPT partition stays as it was.
#[tokio::test]
async fn siwc_structured_errors_reach_the_client_unchanged() {
    for (name, status) in [
        ("siwc-error-unsupported-capability", 400),
        ("siwc-error-not-eligible", 403),
        ("siwc-error-usage-limit", 429),
        ("siwc-error-usage-unavailable", 503),
        ("siwc-error-admission-detail", 503),
    ] {
        let error = text(&fixture(name).bytes());
        let mut reply = Reply::json(status, error.clone());
        reply.headers.push(("x-request-id".into(), SIWC_REQUEST_ID.into()));
        let (proxy, rt) = proxy_with_runtime(
            Script {
                // A second reply, so a resend would be seen rather than answered by the
                // capture upstream's exhausted-script 500.
                http: vec![reply.clone(), reply],
                ..Script::default()
            },
            |url| vec![siwc_credential("siwc-a", url), siwc_credential("siwc-b", url)],
        )
        .await;
        let body = client_body("siwc-request-unsupported");
        let (got, headers, answer) = post_with_headers(&proxy, &body).await;
        assert_eq!((got, answer.as_str()), (status, error.as_str()), "{name}");
        assert_eq!(
            headers.get("x-request-id").and_then(|v| v.to_str().ok()),
            Some(SIWC_REQUEST_ID),
            "{name}: the request ID"
        );
        assert!(headers.get("retry-after").is_none(), "{name}: no invented retry time");
        let sent = proxy.upstream.http();
        for exchange in &sent {
            assert_eq!(text(&exchange.body), body, "{name}: the client's bytes");
        }
        // A capability refusal is a request fault: one attempt, and no account cools. The
        // others may try the pool's other account once, never the same account again.
        if status == 400 {
            assert_eq!(sent.len(), 1, "{name}: the same body is not resent");
        } else {
            assert!(sent.len() <= 2, "{name}: at most one attempt per account");
        }
        for credential in rt.store().snapshot() {
            if status == 400 {
                assert!(!rt.store().blocked(&credential, "gpt-5.5"), "{name}: {}", credential.id);
            }
            assert!(!rt.store().tokens_rejected(&credential), "{name}: {}", credential.id);
            assert_eq!(
                credential.metadata["access_token"], "at-FAKE",
                "{name}: the native partition"
            );
        }
        // #245: the usage limit pauses the user's plan, so each account that answered
        // cools for every model, with no reset the upstream did not send.
        if status == 429 {
            let cooling: Vec<_> = ["siwc-a", "siwc-b"]
                .into_iter()
                .flat_map(|id| rt.store().cooldowns(id))
                .collect();
            assert!(
                cooling
                    .iter()
                    .any(|state| state.model.is_empty() && state.status == 429),
                "{name}: a credential-wide cooldown: {cooling:?}"
            );
            assert!(
                cooling.iter().all(|state| state.recover_in.is_none()),
                "{name}: {cooling:?}"
            );
        }
    }
}

/// FP5 (#119): over a WebSocket, SIWC continuation can reference only responses from the
/// same authenticated connection. A first turn and its continuation go on one upstream
/// socket of one account, unchanged, even with another SIWC account in the pool.
#[tokio::test]
async fn siwc_websocket_continuation_stays_on_its_connection() {
    let frames: Vec<String> = fixture("siwc-ws-continuation")
        .frames()
        .iter()
        .map(|f| text(f).replacen(r#""model":"gpt-test""#, r#""model":"gpt-5.5""#, 1))
        .collect();
    let completed = fixture("sse-completed").frames();
    let proxy = proxy(
        Script {
            ws: vec![completed.clone(), completed],
            ..Script::default()
        },
        "",
        |url| {
            let mut a = siwc_credential("siwc-a", url);
            let mut b = siwc_credential("siwc-b", url);
            for c in [&mut a, &mut b] {
                c.attributes.insert("websockets".into(), "true".into());
            }
            vec![a, b]
        },
    )
    .await;
    let mut socket = websocket(&proxy).await;
    for frame in &frames {
        socket.send(Message::text(frame.clone())).await.unwrap();
        let (events, closed) = turn(&mut socket).await;
        assert_eq!(closed, None, "{events:?}");
    }
    let sockets = proxy.upstream.sockets();
    assert_eq!(sockets.len(), 1, "one upstream socket");
    let sent: Vec<String> = sockets[0].frames.iter().map(|f| text(f)).collect();
    assert_eq!(sent, frames, "both frames, unchanged, on that socket");
    assert_isolated("siwc continuation", Profile::Siwc, &sockets[0].headers);
}

/// FP5 (#119): a SIWC failure cools the account for SIWC only. When the operator turns
/// `use_siwc` off, the credential's outer ChatGPT OAuth tokens serve the next request at
/// once: the cooldown the SIWC tokens earned does not hold back the other token set.
#[tokio::test]
async fn a_siwc_failure_leaves_the_outer_partition_usable() {
    for (name, status) in [
        ("siwc-error-not-eligible", 403),
        ("siwc-error-usage-limit", 429),
        ("siwc-error-usage-unavailable", 503),
    ] {
        let (proxy, rt) = proxy_with_runtime(
            Script {
                http: vec![
                    Reply::json(status, fixture(name).bytes()),
                    Reply::sse(fixture("sse-completed").bytes()),
                ],
                ..Script::default()
            },
            |url| vec![siwc_credential("account", url)],
        )
        .await;
        let body = client_body("http-request-full");
        let (got, _) = post(&proxy, "/v1/responses", &body).await;
        assert_eq!(got, status, "{name}: the SIWC failure");
        let mut outer = Credential::clone(&rt.store().get("account").unwrap());
        outer.metadata.insert("use_siwc".into(), false.into());
        rt.store().upsert(outer);
        let (got, answer) = post(&proxy, "/v1/responses", &body).await;
        assert_eq!(got, 200, "{name}: the outer tokens serve: {answer}");
        let sent = proxy.upstream.http();
        assert_eq!(sent.len(), 2, "{name}");
        assert_eq!(sent[1].headers["authorization"], "Bearer at-FAKE", "{name}");
    }
}

/// A `chatgpt` credential with its own ID, on `base_url`.
fn pooled(id: &str, base_url: &str, websockets: bool) -> Credential {
    let mut credential = credential(Profile::Chatgpt, base_url, websockets);
    credential.id = id.into();
    credential
}

const OVERLOADED: &str = r#"{"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"Our servers are currently overloaded. Please try again later."}}"#;

/// #245: the retry advice an upstream gives with an overload or a limit sets how long the
/// account that answered stays out, on every transport, read where first-party Codex reads
/// it (`codex_http_client::RetryAfter` at 44ccf394573c): an HTTP `Retry-After`, a
/// `response.failed`'s `response.error.headers` (`sse/responses_error.rs:26-31`) and a
/// wrapped WebSocket frame's `error.headers` before its `headers`
/// (`endpoint/responses_websocket.rs:712-731`). An account's usage-limit reset outranks
/// the advice; without advice the ordinary cooldown applies. The request fails over before
/// anything was delivered, and the client gets the other account's answer unchanged: the
/// advice is never written to the client.
#[tokio::test]
async fn upstream_retry_advice_sets_the_cooldown_on_every_transport() {
    let completed = fixture("sse-completed");
    let created = text(&completed.frames()[0]);
    let with_retry_after = |mut reply: Reply, seconds: &str| {
        reply.headers.push(("retry-after".into(), seconds.into()));
        reply
    };
    let failed_overload = format!(
        "event: response.created\ndata: {created}\n\nevent: response.failed\ndata: {}\n\n",
        r#"{"type":"response.failed","response":{"id":"resp_fixture_1","status":"failed","error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy","headers":{"retry-after":"90"}}}}"#
    );
    let wrapped_overload = r#"{"type":"error","status":503,"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy","headers":{"retry-after":"45"}},"headers":{"retry-after":"12"}}"#;
    let usage_limit = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_in_seconds":1800}}"#;
    // (case, script, configuration, websockets, the cooling account's status, the wait)
    let cases: Vec<(&str, Script, &str, bool, u16, u64)> = vec![
        (
            "HTTP 503 with Retry-After",
            Script {
                http: vec![
                    with_retry_after(Reply::json(503, OVERLOADED), "120"),
                    Reply::sse(completed.bytes()),
                ],
                ..Script::default()
            },
            "",
            false,
            503,
            120,
        ),
        (
            "HTTP 503 without advice",
            Script {
                http: vec![Reply::json(503, OVERLOADED), Reply::sse(completed.bytes())],
                ..Script::default()
            },
            "",
            false,
            503,
            60,
        ),
        (
            "HTTP 429 usage limit with Retry-After",
            Script {
                http: vec![
                    with_retry_after(Reply::json(429, usage_limit), "5"),
                    Reply::sse(completed.bytes()),
                ],
                ..Script::default()
            },
            "",
            false,
            429,
            1800,
        ),
        (
            "in-stream overload held for bootstrap",
            Script {
                http: vec![Reply::sse(Bytes::from(failed_overload)), Reply::sse(completed.bytes())],
                ..Script::default()
            },
            "codex:\n  stream-bootstrap-buffering: true\n",
            false,
            // The in-stream failure's own status: no outer status names it.
            502,
            90,
        ),
        (
            "wrapped WebSocket overload",
            Script {
                ws: vec![
                    vec![Bytes::from_static(wrapped_overload.as_bytes())],
                    completed.frames(),
                ],
                ..Script::default()
            },
            "",
            true,
            503,
            45,
        ),
    ];
    let events: Vec<String> = completed.frames().iter().map(|f| text(f)).collect();
    for (case, script, extra, websockets, status, wait) in cases {
        let (proxy, rt) = proxy_with_config(script, extra, |url| {
            vec![pooled("codex-a", url, websockets), pooled("codex-b", url, websockets)]
        })
        .await;
        let body = client_body("http-request-full");
        if websockets {
            let frame = with(&without(&body, "stream"), "type", r#""response.create""#);
            let mut socket = websocket(&proxy).await;
            socket.send(Message::text(frame)).await.unwrap();
            let (frames, closed) = turn(&mut socket).await;
            assert_eq!(closed, None, "{case}: {frames:?}");
            assert_eq!(frames, events, "{case}: the other account's events, unchanged");
        } else {
            let (got, headers, answer) = post_with_headers(&proxy, &body).await;
            assert_eq!(
                (got, answer.as_str()),
                (200, text(&completed.bytes()).as_str()),
                "{case}: the other account's stream, unchanged"
            );
            assert!(
                headers.get("retry-after").is_none(),
                "{case}: no advice reaches the client"
            );
        }
        // A credential-wide cooldown also holds each model the account served.
        let cooled: Vec<_> = ["codex-a", "codex-b"]
            .into_iter()
            .map(|id| rt.store().cooldowns(id))
            .filter(|states| !states.is_empty())
            .collect();
        assert_eq!(
            cooled.len(),
            1,
            "{case}: only the account that answered cools: {cooled:?}"
        );
        let wait = Duration::from_secs(wait);
        for state in &cooled[0] {
            assert_eq!(state.status, status, "{case}: {state:?}");
            assert!(
                state.remaining <= wait && state.remaining + Duration::from_secs(10) > wait,
                "{case}: {state:?} for a wait of {wait:?}"
            );
        }
    }
}

/// The client-side `video_read_call` item of `sse-video-read-client-call`, as the fixture
/// spells it.
fn video_read_call() -> String {
    let frames = fixture("sse-video-read-client-call").frames();
    let done = CodexBody::parse(&frames[1]).unwrap();
    text(done.get("item").unwrap().raw)
}

/// #302: a client-side video read round trip on every profile. The upstream's
/// `video_read_call` reaches the client unchanged, streamed, buffered and on a WebSocket
/// turn, and the client's next request replays that item with its
/// `video_read_call_output` (frames and audio) byte for byte. A stored continuation that
/// sends only the new `video_metadata_call_output` and `video_read_call_output` with
/// `previous_response_id` passes unchanged over HTTP and gets ordinary text output.
#[tokio::test]
async fn video_read_items_round_trip_across_profiles_and_transports() {
    let call = text(&fixture("sse-video-read-client-call").bytes());
    let item = video_read_call();
    let replay = client_body("http-request-video-client-replay");
    assert!(replay.contains(&item), "the replay fixture carries the upstream's item");
    // The stateless first turn is the replay without the call and its result: the guide's
    // continuation appends the response output, then the new results, to the original
    // input (store false, encrypted reasoning included, same model and tools).
    let at = replay
        .find(&format!(",{item},"))
        .expect("the call follows the original input");
    assert!(replay.ends_with("}]}"), "the result closes the input");
    let first = format!("{}]}}", &replay[..at]);
    assert!(CodexBody::parse(first.as_bytes()).is_ok());
    let response = terminal_response("sse-video-read-client-call");
    for profile in PROFILES {
        // HTTP, streamed and buffered. A buffered client off `chatgpt` keeps
        // `stream: false`, so the destination answers with the response object.
        for stream in [true, false] {
            let completed = text(&fixture("sse-completed").bytes());
            let reply = if stream || profile == Profile::Chatgpt {
                Reply::sse(Bytes::from(call.clone()))
            } else {
                Reply::json(200, response.clone())
            };
            let mock = proxy(
                Script {
                    http: vec![reply, Reply::sse(Bytes::from(completed.clone()))],
                    ..Script::default()
                },
                "",
                |url| vec![credential(profile, url, false)],
            )
            .await;
            let case = format!("{profile:?} stream={stream}");
            let client = with(&first, "stream", if stream { "true" } else { "false" });
            let (status, answer) = post(&mock, "/v1/responses", &client).await;
            assert_eq!(status, 200, "{case}: {answer}");
            let want = if stream { &call } else { &response };
            assert_eq!(&answer, want, "{case}: the upstream's answer");
            assert!(answer.contains(&item), "{case}: the call reaches the client unchanged");
            let next = with(&replay, "stream", "true");
            let (status, answer) = post(&mock, "/v1/responses", &next).await;
            assert_eq!(
                (status, answer.as_str()),
                (200, completed.as_str()),
                "{case}: text output"
            );
            let sent = mock.upstream.http();
            assert_eq!(sent.len(), 2, "{case}");
            let want = if !stream && profile == Profile::Chatgpt {
                with(&client, "stream", "true")
            } else {
                client.clone()
            };
            assert_eq!(text(&sent[0].body), want, "{case}: the first request");
            assert_eq!(text(&sent[1].body), next, "{case}: the replay, byte for byte");
            for exchange in &sent {
                assert_isolated(&case, profile, &exchange.headers);
            }
        }

        // A WebSocket connection on an upstream socket: two turns.
        let completed: Vec<String> = fixture("sse-completed").frames().iter().map(|f| text(f)).collect();
        let events: Vec<String> = fixture("sse-video-read-client-call")
            .frames()
            .iter()
            .map(|f| text(f))
            .collect();
        let mock = proxy(
            Script {
                ws: vec![
                    fixture("sse-video-read-client-call").frames(),
                    fixture("sse-completed").frames(),
                ],
                ..Script::default()
            },
            "",
            |url| vec![credential(profile, url, true)],
        )
        .await;
        let case = format!("{profile:?} websocket");
        let mut socket = websocket(&mock).await;
        let first_frame = with(&first, "type", r#""response.create""#);
        socket.send(Message::text(first_frame.clone())).await.unwrap();
        let (frames, closed) = turn(&mut socket).await;
        assert_eq!((frames, closed), (events, None), "{case}: the call's events");
        let replay_frame = with(&replay, "type", r#""response.create""#);
        socket.send(Message::text(replay_frame.clone())).await.unwrap();
        let (frames, closed) = turn(&mut socket).await;
        assert_eq!((frames, closed), (completed, None), "{case}: text output");
        let sent: Vec<String> = mock
            .upstream
            .sockets()
            .iter()
            .flat_map(|s| s.frames.iter().map(|f| text(f)))
            .collect();
        assert_eq!(sent, [first_frame, replay_frame], "{case}: both frames, byte for byte");
        for socket in mock.upstream.sockets() {
            assert_isolated(&case, profile, &socket.headers);
        }

        // A stored continuation sends only the new results.
        let mock = proxy(
            Script {
                http: vec![Reply::sse(fixture("sse-completed").bytes())],
                ..Script::default()
            },
            "",
            |url| vec![credential(profile, url, false)],
        )
        .await;
        let results = with(&client_body("http-request-video-client-results"), "stream", "true");
        let (status, answer) = post(&mock, "/v1/responses", &results).await;
        assert_eq!(
            (status, answer),
            (200, text(&fixture("sse-completed").bytes())),
            "{profile:?}: stored results"
        );
        let sent = mock.upstream.http().pop().unwrap();
        assert_eq!(text(&sent.body), results, "{profile:?}: stored results, byte for byte");
        assert_isolated(&format!("{profile:?} stored"), profile, &sent.headers);
    }
}

/// #302: media does not move a request between credentials. In a pool of a ChatGPT
/// login and a compatible key, an audio or video request goes where its model routes,
/// and between two credentials serving the same model it takes the text-only pick:
/// GPT-6.3 Astra to the login, which alone serves it, and a key alias of another model
/// to the key with only `model` replaced, although that model has no documented audio
/// or video input. The proxy refuses nothing for its media; the upstream judges it.
#[tokio::test]
async fn media_requests_keep_their_model_route() {
    let extra = "codex-api-key:\n  - api-key: key-FAKE\n    base-url: {upstream}\n    models:\n      - name: gpt-6.2-sol\n        alias: key-only\n";
    let bodies = [
        client_body("http-request-audio-inputs"),
        client_body("http-request-video-hosted"),
        client_body("http-request-video-client-replay"),
    ];
    let mock = proxy(
        Script {
            http: (0..bodies.len() * 2)
                .map(|_| Reply::sse(fixture("sse-completed").bytes()))
                .collect(),
            ..Script::default()
        },
        extra,
        |url| vec![credential(Profile::Chatgpt, url, false)],
    )
    .await;
    for body in &bodies {
        let body = with(body, "stream", "true");
        let (status, _) = post(&mock, "/v1/responses", &body).await;
        assert_eq!(status, 200);
        let sent = mock.upstream.http().pop().unwrap();
        assert_eq!(text(&sent.body), body, "GPT-6.3 Astra: unchanged");
        assert_isolated("astra", Profile::Chatgpt, &sent.headers);

        let aliased = body.replacen(r#""model":"gpt-6.3-astra""#, r#""model":"key-only""#, 1);
        let (status, _) = post(&mock, "/v1/responses", &aliased).await;
        assert_eq!(status, 200);
        let sent = mock.upstream.http().pop().unwrap();
        assert_eq!(
            text(&sent.body),
            with(&aliased, "model", r#""gpt-6.2-sol""#),
            "the key alias: only the model"
        );
        assert_isolated("key alias", Profile::Compatible, &sent.headers);
    }
    assert_eq!(mock.upstream.http().len(), bodies.len() * 2);

    // A pool where both credentials serve GPT-6.3 Astra: at either position of the
    // rotation, a media request picks the credential a text-only request picks.
    let shared =
        "codex-api-key:\n  - api-key: key-FAKE\n    base-url: {upstream}\n    models:\n      - name: gpt-6.3-astra\n";
    let text_only =
        client_body("http-request-minimal").replacen(r#""model":"gpt-5.5""#, r#""model":"gpt-6.3-astra""#, 1);
    let picks = async |sequence: [&str; 2]| {
        let pool = proxy(
            Script {
                http: vec![
                    Reply::sse(fixture("sse-completed").bytes()),
                    Reply::sse(fixture("sse-completed").bytes()),
                ],
                ..Script::default()
            },
            shared,
            |url| vec![credential(Profile::Chatgpt, url, false)],
        )
        .await;
        for body in sequence {
            let (status, answer) = post(&pool, "/v1/responses", &with(body, "stream", "true")).await;
            assert_eq!(status, 200, "{answer}");
        }
        pool.upstream
            .http()
            .iter()
            .map(|sent| sent.headers["authorization"].to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let want = picks([&text_only, &text_only]).await;
    assert_ne!(want[0], want[1], "the rotation reaches both credentials");
    for body in &bodies {
        assert_eq!(picks([body, &text_only]).await, want, "media first");
        assert_eq!(picks([&text_only, body]).await, want, "media second");
    }
}
