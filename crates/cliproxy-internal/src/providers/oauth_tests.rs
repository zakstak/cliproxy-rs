use super::*;
use axum::extract::{Request, State};
use axum::response::IntoResponse;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<(String, http::HeaderMap, Vec<u8>)>>,
    profile_status: u16,
    token_status: u16,
    /// Statuses for the next token calls, before `token_status` applies. 1 answers 200
    /// with a body that is not JSON.
    token_statuses: Mutex<std::collections::VecDeque<u16>>,
    omit_refresh: bool,
    /// Extra members of the profile's `organization`, such as the plan fields.
    profile_plan: Option<Value>,
    /// Plan fields in the token response's `organization`, which no client reads.
    token_plan: bool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    hold: bool,
    token_calls: AtomicUsize,
}

async fn handler(State(mock): State<Arc<Mock>>, request: Request) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 8192).await.unwrap();
    mock.calls
        .lock()
        .unwrap()
        .push((parts.uri.path().into(), parts.headers, body.to_vec()));
    if parts.uri.path() == "/token" {
        mock.token_calls.fetch_add(1, Ordering::SeqCst);
        mock.started.notify_one();
        if mock.hold {
            mock.release.notified().await;
        }
        let status = mock
            .token_statuses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(mock.token_status);
        if status == 1 {
            return "not json".into_response();
        }
        if status != 0 {
            return (
                http::StatusCode::from_u16(status).unwrap(),
                [("retry-after", "2")],
                "fake-refresh-echo",
            )
                .into_response();
        }
        let mut response = json!({"access_token":"sk-ant-oat-new-fake", "expires_in":36000,
            "account":{"uuid":"token-account", "email_address":"token@example.test"},
            "organization":{"uuid":"token-org", "name":"Token Organization"}});
        if !mock.omit_refresh {
            response["refresh_token"] = "fake-rotated".into();
        }
        if mock.token_plan {
            response["organization"]["organization_type"] = "claude_enterprise".into();
            response["organization"]["rate_limit_tier"] = "token_response_tier".into();
        }
        axum::Json(response).into_response()
    } else if parts.uri.path() == "/profile" {
        if mock.profile_status != 0 {
            return (
                http::StatusCode::from_u16(mock.profile_status).unwrap(),
                "fake-access-echo",
            )
                .into_response();
        }
        let mut profile = json!({"account":{"uuid":"profile-account", "email":"profile@example.test"},
            "organization":{"uuid":"profile-org", "name":"Profile Organization"}});
        if let Some(Value::Object(plan)) = &mock.profile_plan {
            for (key, value) in plan {
                profile["organization"][key] = value.clone();
            }
        }
        axum::Json(profile).into_response()
    } else {
        axum::Json(json!({})).into_response()
    }
}

async fn service(mock: Arc<Mock>) -> OAuth {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(handler).with_state(mock);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    OAuth::with_endpoints(
        crate::net::Client::builder().http1_only().build().unwrap(),
        &format!("{base}/token"),
        &format!("{base}/profile"),
        &format!("{base}/roles"),
    )
}

fn credential() -> Credential {
    Credential::from_file(Path::new("/fake"), Path::new("/fake/claude.json"), json!({
        "type":"claude", "access_token":"sk-ant-oat-old-fake", "refresh_token":"fake-refresh",
        "email":"old@example.test", "account_uuid":"old-account", "organization_uuid":"old-org",
        "expired":"2000-01-01T00:00:00Z", "claude_device_ids":["invalid", format!(" {} ", "A".repeat(64)), "b".repeat(64)],
        "unknown":{"preserve":true}, "id_token":"fake-id"
    }).as_object().unwrap().clone()).unwrap()
}

#[test]
fn refresh_lead_and_legacy_refresh_spelling() {
    let now = DateTime::parse_from_rfc3339("2026-10-02T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut credential = credential();
    credential
        .metadata
        .insert("expired".into(), "2026-10-02T16:00:01Z".into());
    assert!(!refresh_due(&credential, now));
    credential
        .metadata
        .insert("expired".into(), "2026-10-02T16:00:00Z".into());
    assert!(refresh_due(&credential, now));
    credential.metadata.insert("refresh_token".into(), "".into());
    assert!(!refresh_due(&credential, now));
    credential.metadata.insert("refreshToken".into(), "fake-legacy".into());
    assert!(refresh_due(&credential, now));
}

#[tokio::test]
async fn refresh_rotation_preserves_identity_on_optional_profile_failure() {
    let mock = Arc::new(Mock {
        profile_status: 503,
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let mut credential = credential();
    // Identity preparation never refreshes, even inside the refresh lead.
    assert!(refresh_due(&credential, Utc::now()));
    let prepared = oauth
        .prepare(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    assert_eq!(prepared.set.keys().collect::<Vec<_>>(), ["claude_device_ids"]);
    prepared.apply(&mut credential.metadata);
    let patch = oauth
        .refresh_credential(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    patch.apply(&mut credential.metadata);
    assert!(!refresh_due(&credential, Utc::now()));
    assert_eq!(credential.str("access_token"), Some("sk-ant-oat-new-fake"));
    assert_eq!(credential.str("refresh_token"), Some("fake-rotated"));
    assert_eq!(credential.str("account_uuid"), Some("old-account"));
    assert_eq!(credential.str("email"), Some("old@example.test"));
    assert_eq!(credential.str("id_token"), Some("fake-id"));
    assert_eq!(credential.metadata["unknown"], json!({"preserve":true}));
    assert_eq!(credential.metadata["claude_device_ids"], json!(["a".repeat(64)]));
    assert!(!needs_prepare(&credential, chrono::Utc::now()));
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    // #76 (C8): a refresh asks for the established scopes (Claude Code 2.1.322's `czt()`
    // without `user:plugins`), written out here; only authorization asks for the Console scope.
    assert_eq!(calls[0].2, format!(r#"{{"client_id":"{CLIENT_ID}","grant_type":"refresh_token","refresh_token":"fake-refresh","scope":"user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"}}"#).as_bytes());
    assert_eq!(calls[1].1["authorization"], "Bearer sk-ant-oat-new-fake");
}

#[tokio::test]
async fn missing_rotated_refresh_and_profile_fields_keep_saved_values() {
    let mock = Arc::new(Mock {
        omit_refresh: true,
        ..Default::default()
    });
    let oauth = service(mock).await;
    let patch = oauth.refresh("fake-refresh").await.unwrap();
    assert_eq!(patch.set["refresh_token"], "fake-refresh");
    assert_eq!(patch.set["account_uuid"], "profile-account");
    assert_eq!(patch.set["email"], "profile@example.test");
}

fn with_plan(organization_type: &str, tier: &str) -> Credential {
    let mut credential = credential();
    credential
        .metadata
        .insert("organization_type".into(), organization_type.into());
    credential.metadata.insert("rate_limit_tier".into(), tier.into());
    credential
}

fn plan(credential: &Credential) -> (Option<&str>, Option<&str>) {
    (credential.str("organization_type"), credential.str("rate_limit_tier"))
}

/// #257: Claude Code reads the plan from the profile's `organization` only. A profile that
/// reports a new plan without a tier removes the old tier rather than pairing them, and plan
/// fields in the token response are not a source.
#[tokio::test]
async fn refresh_takes_the_plan_from_the_profile_and_drops_a_stale_tier() {
    let mock = Arc::new(Mock {
        profile_plan: Some(json!({"organization_type":"claude_pro"})),
        token_plan: true,
        ..Default::default()
    });
    let oauth = service(mock).await;
    let mut credential = with_plan("claude_max", "default_claude_max_20x");
    let patch = oauth
        .refresh_credential(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    patch.apply(&mut credential.metadata);
    assert_eq!(plan(&credential), (Some("claude_pro"), None));
    assert!(!credential.metadata.contains_key("rate_limit_tier"));
    assert_eq!(credential.metadata["unknown"], json!({"preserve":true}));

    let mock = Arc::new(Mock {
        profile_plan: Some(json!({"organization_type":" claude_max ","rate_limit_tier":"default_claude_max_5x"})),
        ..Default::default()
    });
    let oauth = service(mock).await;
    let patch = oauth
        .refresh_credential(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    patch.apply(&mut credential.metadata);
    assert_eq!(plan(&credential), (Some("claude_max"), Some("default_claude_max_5x")));
}

/// A failed profile read after a successful rotation says nothing about the plan: the saved
/// plan stays, and the token response's plan fields are not used in its place.
#[tokio::test]
async fn refresh_keeps_the_saved_plan_when_the_profile_read_fails() {
    let mock = Arc::new(Mock {
        profile_status: 503,
        token_plan: true,
        ..Default::default()
    });
    let oauth = service(mock).await;
    let mut credential = with_plan("claude_max", "default_claude_max_20x");
    let patch = oauth
        .refresh_credential(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    for key in PLAN_KEYS {
        assert!(!patch.set.contains_key(key) && !patch.remove.iter().any(|k| k == key));
    }
    patch.apply(&mut credential.metadata);
    assert_eq!(credential.str("access_token"), Some("sk-ant-oat-new-fake"));
    assert_eq!(plan(&credential), (Some("claude_max"), Some("default_claude_max_20x")));
}

/// A login's plan comes from its profile read, never from the token response.
#[tokio::test]
async fn login_exchange_reads_the_plan_from_the_profile() {
    let mock = Arc::new(Mock {
        profile_plan: Some(json!({"organization_type":"claude_max","rate_limit_tier":"default_claude_max_5x"})),
        token_plan: true,
        ..Default::default()
    });
    let patch = service(mock)
        .await
        .exchange("fake-code", "fake-state", "fake-verifier")
        .await
        .unwrap();
    assert_eq!(patch.set["organization_type"], "claude_max");
    assert_eq!(patch.set["rate_limit_tier"], "default_claude_max_5x");

    let mock = Arc::new(Mock {
        token_plan: true,
        ..Default::default()
    });
    let patch = service(mock)
        .await
        .exchange("fake-code", "fake-state", "fake-verifier")
        .await
        .unwrap();
    for key in PLAN_KEYS {
        assert!(
            !patch.set.contains_key(key),
            "{key} must not come from the token response"
        );
        assert!(patch.remove.iter().any(|k| k == key));
    }
}

/// Identity preparation reads the profile too, and records the plan it reports.
#[tokio::test]
async fn identity_preparation_records_the_profile_plan() {
    let mock = Arc::new(Mock {
        profile_plan: Some(json!({"organization_type":"claude_team","rate_limit_tier":null})),
        ..Default::default()
    });
    let oauth = service(mock).await;
    let mut credential = with_plan("claude_max", "default_claude_max_20x");
    credential.metadata.remove("account_uuid");
    assert!(needs_identity(&credential));
    let patch = oauth
        .prepare(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    patch.apply(&mut credential.metadata);
    assert_eq!(credential.str("account_uuid"), Some("profile-account"));
    assert_eq!(plan(&credential), (Some("claude_team"), None));
}

#[test]
fn plan_values_are_short_identifiers() {
    let long = "a".repeat(64);
    let accepted = [
        (json!("claude_max"), "claude_max"),
        (json!(" default_claude_max_20x\n"), "default_claude_max_20x"),
        (json!("Tier-1.5"), "Tier-1.5"),
        (json!(long.clone()), long.as_str()),
    ];
    for (raw, want) in &accepted {
        assert_eq!(plan_value(raw), Some(*want), "{raw}");
    }
    let refused = [
        json!(""),
        json!("   "),
        json!(null),
        json!(123),
        json!(true),
        json!(["claude_max"]),
        json!({"type":"claude_max"}),
        json!("Max plan"),
        json!("<b>max</b>"),
        json!("claude_max\u{0}"),
        json!("clau\u{e9}de"),
        json!("a".repeat(65)),
    ];
    for raw in &refused {
        assert_eq!(plan_value(raw), None, "{raw}");
    }
}

#[tokio::test]
async fn token_key_singleflight_survives_canceled_waiter() {
    let mock = Arc::new(Mock {
        hold: true,
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let first = oauth.clone();
    let waiter = tokio::spawn(async move { first.refresh("fake-refresh").await });
    mock.started.notified().await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    let second = oauth.clone();
    let waiter = tokio::spawn(async move { second.refresh("fake-refresh").await });
    mock.release.notify_one();
    let patch = waiter.await.unwrap().unwrap();
    assert_eq!(patch.set["refresh_token"], "fake-rotated");
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
    // A finished exchange is not reused (Go singleflight): a forced refresh after a 401
    // exchanges again.
    mock.release.notify_one();
    oauth.refresh("fake-refresh").await.unwrap();
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_late_joiner_keeps_its_own_retry_budget() {
    // Go shares one exchange per token, not a caller's retry loop: B joins A's third
    // (failing) attempt and still retries on its own budget.
    let mock = Arc::new(Mock {
        hold: true,
        token_statuses: Mutex::new([503, 503, 503].into()),
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let refresh = |oauth: &OAuth| {
        let oauth = oauth.clone();
        tokio::spawn(async move { oauth.refresh("fake-refresh-late").await })
    };
    let a = refresh(&oauth);
    for _ in 0..2 {
        mock.started.notified().await;
        mock.release.notify_one();
    }
    mock.started.notified().await;
    let b = refresh(&oauth);
    tokio::time::sleep(Duration::from_millis(100)).await;
    mock.release.notify_one();
    assert_eq!(a.await.unwrap().unwrap_err().status, 503);
    tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
        .await
        .expect("the late joiner retries on its own budget");
    mock.release.notify_one();
    let patch = b.await.unwrap().unwrap();
    assert_eq!(patch.set["refresh_token"], "fake-rotated");
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 4);
}

/// Go c163bae4 (isClaudeRefreshRetryable): a 5xx answer is retried, but a response
/// that cannot be read is not. Anthropic may already have spent the single-use refresh
/// token, so a second exchange would turn the fault into invalid_grant.
#[tokio::test]
async fn an_unreadable_refresh_answer_is_not_retried() {
    let mock = Arc::new(Mock {
        token_statuses: Mutex::new([503, 1].into()),
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let error = oauth.refresh("fake-refresh-unreadable").await.unwrap_err();
    assert_eq!(error.status, 502);
    assert_eq!(
        mock.token_calls.load(Ordering::SeqCst),
        2,
        "the 503 is retried once, then no more"
    );
    // A connection dropped before any answer (DoesNotReplayAfterTransportError).
    let error = refresh_against_raw(b"").await;
    assert_eq!(error.scope, FailureScope::Transport);
    // A 200 whose body ends before its Content-Length, then the connection closes.
    refresh_against_raw(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"access_token\"",
    )
    .await;
    // A 200 whose gzip body is not gzip.
    refresh_against_raw(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot gzip",
    )
    .await;
}

/// Refreshes against a server that answers every connection with `raw` and closes it,
/// and asserts that exactly one token request was made.
async fn refresh_against_raw(raw: &'static [u8]) -> ExecError {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        let accepted = accepted.clone();
        async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                if !raw.is_empty() {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(raw).await;
                }
                drop(socket);
            }
        }
    });
    let oauth = OAuth::with_endpoints(crate::net::Client::new(), &url, &url, &url);
    let error = oauth.refresh("fake-refresh-raw").await.unwrap_err();
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "retried after {error:?}");
    error
}

/// A refused refresh keeps the token endpoint's OAuth error code when it is a known
/// one (RFC 6749 or an Anthropic error type) and nothing else of the body.
#[tokio::test]
async fn a_refused_refresh_keeps_only_a_known_error_code() {
    async fn refused(body: &'static str) -> String {
        let raw = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let error = refresh_against_raw(Box::leak(raw.into_bytes().into_boxed_slice())).await;
        assert_eq!(error.status, 400);
        String::from_utf8(error.body.to_vec()).unwrap()
    }
    assert_eq!(
        refused(r#"{"error":"invalid_grant","error_description":"token fake-refresh-raw revoked"}"#).await,
        "Claude OAuth acquisition failed: invalid_grant"
    );
    assert_eq!(
        refused(r#"{"type":"error","error":{"type":"authentication_error","message":"fake-refresh-raw"}}"#).await,
        "Claude OAuth acquisition failed: authentication_error"
    );
    // A lower-case value that is not a known code could be a secret.
    assert_eq!(
        refused(r#"{"error":"opaquelowercasesecret"}"#).await,
        "Claude OAuth acquisition failed"
    );
}

#[tokio::test]
async fn terminal_refresh_rejection_is_typed_and_does_not_expose_raw_provider_details() {
    use crate::execution::RenewalRejection::{AccountOnHold, RefreshTokenExpired};
    for (status, body, expected) in [
        (
            400,
            r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
            Some(RefreshTokenExpired),
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_description":"account_on_hold","error_uri":"https://claude.ai/restricted?ref=PRIVATE"}"#,
            Some(AccountOnHold),
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_uri":"https://claude.ai/restricted/appeal?ref=PRIVATE"}"#,
            Some(AccountOnHold),
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_uri":"https://claude.ai.evil.test/restricted?ref=PRIVATE"}"#,
            None,
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_uri":"https://claude.ai:444/restricted?ref=PRIVATE"}"#,
            None,
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_uri":"https://claude.ai/restricted-other?ref=PRIVATE"}"#,
            None,
        ),
        (
            400,
            r#"{"error":"invalid_request","error_description":"account_on_hold"}"#,
            None,
        ),
        (
            403,
            r#"{"error":"invalid_grant","error_description":"account_on_hold"}"#,
            None,
        ),
        (
            400,
            r#"{"error":"invalid_grant","error_description":"PRIVATE account_on_hold"}"#,
            None,
        ),
        (400, r#"account_on_hold"#, None),
    ] {
        let raw = format!(
            "HTTP/1.1 {status} Rejected\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let error = refresh_against_raw(Box::leak(raw.into_bytes().into_boxed_slice())).await;
        assert_eq!(error.renewal_rejection, expected, "{body}");
        if let Some(reason) = expected {
            assert_eq!(
                error.body,
                format!("Claude OAuth acquisition failed: {}", reason.code())
            );
        }
        assert!(!format!("{error:?}").contains("PRIVATE"));
    }
}

#[tokio::test]
async fn a_canceled_caller_stops_retrying() {
    let mock = Arc::new(Mock {
        token_statuses: Mutex::new([503].into()),
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let caller = {
        let oauth = oauth.clone();
        tokio::spawn(async move { oauth.refresh("fake-refresh-cancel").await })
    };
    mock.started.notified().await;
    // The first exchange has failed; the caller is in its one-second backoff.
    tokio::time::sleep(Duration::from_millis(300)).await;
    caller.abort();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refresh_429_backoff_and_error_redaction() {
    let mock = Arc::new(Mock {
        token_status: 429,
        ..Default::default()
    });
    let oauth = service(mock.clone()).await;
    let error = oauth.refresh("fake-refresh-429").await.unwrap_err();
    assert_eq!(error.status, 429);
    assert_eq!(error.retry_after, Some(Duration::from_secs(5)));
    assert!(!error.to_string().contains("fake-refresh"));
    assert!(error.headers.is_empty());
    // Blocked until Retry-After: no second exchange.
    let error = oauth.refresh("fake-refresh-429").await.unwrap_err();
    assert_eq!(error.status, 429);
    assert!(
        error
            .retry_after
            .is_some_and(|d| d <= Duration::from_secs(5) && !d.is_zero())
    );
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
    let mut headers = http::HeaderMap::new();
    headers.insert("retry-after-ms", "9000".parse().unwrap());
    assert_eq!(refresh_backoff(&headers), Duration::from_secs(9));
    headers.insert("retry-after", "9999".parse().unwrap());
    assert_eq!(refresh_backoff(&headers), Duration::from_secs(300));
}

#[tokio::test]
async fn code_exchange_login_layout_and_atomic_permissions() {
    let mock: Arc<Mock> = Arc::default();
    let oauth = service(mock.clone()).await;
    let patch = oauth
        .exchange("fake-code#state-fragment", "state-argument", "fake-verifier")
        .await
        .unwrap();
    let calls = mock.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        ["/token", "/profile", "/roles"]
    );
    assert_eq!(calls[0].2, format!(r#"{{"grant_type":"authorization_code","code":"fake-code","redirect_uri":"{REDIRECT_URI}","client_id":"{CLIENT_ID}","code_verifier":"fake-verifier","state":"state-fragment"}}"#).as_bytes());
    drop(calls);
    for field in [
        "id_token",
        "access_token",
        "refresh_token",
        "last_refresh",
        "email",
        "type",
        "expired",
    ] {
        assert!(patch.set[field].is_string(), "{field} must always serialize");
    }
    assert!(canonical_pool(patch.set.get("claude_device_ids")));
}

#[test]
fn pkce_and_authorize_url() {
    let (verifier, challenge) = pkce().unwrap();
    assert_eq!(verifier.len(), 128);
    assert_eq!(challenge.len(), 43);
    let url = Url::parse(&authorize_url("good-state", &challenge)).unwrap();
    assert!(
        url.query_pairs()
            .any(|(key, value)| key == "scope" && value == AUTHORIZE_SCOPE)
    );
}

/// #76 (C8): the exact authorization query (Go `url.Values.Encode` order), with the
/// Console scope ahead of the refresh scopes (Claude Code 2.1.322's `fHo()` order, without
/// its `user:plugins`), and the state passed through verbatim.
#[test]
fn authorize_url_asks_for_the_console_scope_and_keeps_the_state() {
    let state = "Ab-_09xyzAb-_09xyzAb-_09xyzAb-_09xyzAb-_09x";
    assert_eq!(
        authorize_url(state, "challenge-FAKE"),
        format!(
            "https://claude.ai/oauth/authorize?client_id={CLIENT_ID}&code=true&code_challenge=challenge-FAKE\
             &code_challenge_method=S256&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback\
             &response_type=code&scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference\
             +user%3Asessions%3Aclaude_code+user%3Amcp_servers+user%3Afile_upload&state={state}"
        )
    );
    assert_eq!(
        AUTHORIZE_SCOPE.strip_prefix("org:create_api_key "),
        Some(REFRESH_SCOPE),
        "authorization adds exactly the Console scope"
    );
}

/// #76 (C8): a login state is 256 random bits, unpadded base64url (43 characters, the
/// management OAuth session alphabet), and never repeats.
#[test]
fn login_state_is_256_bit_base64url() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..1000 {
        let s = state().unwrap();
        assert_eq!(s.len(), 43, "{s}");
        assert!(
            s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{s}"
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&s).unwrap().len(), 32);
        assert!(seen.insert(s));
    }
}

#[tokio::test]
async fn raw_oauth_token_and_inspection_header_order_and_case() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let capture = tokio::spawn(async move {
        let mut captures = Vec::new();
        for index in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                bytes.push(byte[0]);
            }
            let headers = String::from_utf8(bytes).unwrap();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .map(|s| s.parse::<usize>().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            captures.push((headers, body));
            let body = if index == 0 {
                r#"{"access_token":"fake-access","refresh_token":"fake-refresh","expires_in":36000}"#
            } else {
                "{}"
            };
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
        captures
    });
    let oauth = OAuth::with_endpoints(
        crate::net::Client::builder().http1_only().build().unwrap(),
        &format!("{base}/token"),
        &format!("{base}/profile"),
        &format!("{base}/roles"),
    );
    oauth
        .exchange("fake-code", "fake-state", "fake-verifier")
        .await
        .unwrap();
    let captures = capture.await.unwrap();
    let names = |raw: &str| {
        raw.lines()
            .skip(1)
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.to_owned()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&captures[0].0),
        [
            "Accept",
            "Content-Type",
            "User-Agent",
            "Content-Length",
            "Accept-Encoding",
            "Host",
            "Connection"
        ]
    );
    for (headers, body) in &captures[1..] {
        assert_eq!(
            names(headers),
            [
                "Accept",
                "Content-Type",
                "Authorization",
                "Cache-Control",
                "User-Agent",
                "Accept-Encoding",
                "Host",
                "Connection"
            ]
        );
        assert!(headers.contains("Authorization: Bearer fake-access\r\n"));
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn many_credentials_refresh_without_an_admission_limit() {
    let mock = Arc::new(Mock::default());
    let oauth = service(mock.clone()).await;
    for i in 0..65 {
        oauth.refresh(&format!("fake-refresh-many-{i}")).await.unwrap();
    }
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 65);
}

#[tokio::test]
async fn prepare_forces_a_refresh_outside_the_lead_window() {
    // The runtime's refresh-and-retry after a 401 (Go tryRefreshAfterUnauthorized) calls
    // prepare on an identified credential whose token has not expired yet.
    let mock = Arc::new(Mock::default());
    let oauth = service(mock.clone()).await;
    let mut credential = credential();
    credential
        .metadata
        .insert("expired".into(), "2099-01-01T00:00:00Z".into());
    credential
        .metadata
        .insert("refresh_token".into(), "fake-refresh-forced".into());
    credential
        .metadata
        .insert("claude_device_ids".into(), json!(["a".repeat(64)]));
    assert!(
        !needs_prepare(&credential, chrono::Utc::now()),
        "not due and identified"
    );
    let patch = oauth
        .prepare(&credential, &crate::providers::proxy::Proxy::Inherit)
        .await
        .unwrap();
    assert_eq!(patch.set["access_token"], "sk-ant-oat-new-fake");
    assert_eq!(mock.token_calls.load(Ordering::SeqCst), 1);
}

/// Generated device IDs are random: like the Go golden, any 64-hex run that is not
/// a fixture ID (one repeated character) reads as `<device>`.
/// Shared Home device state belongs to a credential identity. A second node
/// must reuse that state, and a different identity must receive a distinct key.
#[tokio::test]
async fn home_device_pools_reuse_identity_and_isolate_other_credentials() {
    let values = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let home = crate::home::fake::FakeHome::start(crate::providers::claude::kv_test::kv_home(values.clone())).await;
    let client = home.client();
    let credential = |id: &str| Credential {
        id: id.into(),
        provider: "claude".into(),
        source: crate::credential::Source::Config {
            section: "home".into(),
            index: 0,
        },
        disabled: false,
        label: String::new(),
        attributes: if id.trim().is_empty() {
            Default::default()
        } else {
            [(crate::config::credentials::HOME_AUTH_INDEX.into(), id.into())].into()
        },
        metadata: Default::default(),
        revision: 0,
    };
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    assert_eq!(
        home_device_pool(&client, &credential("account-a"), Some(a.clone()))
            .await
            .unwrap(),
        a
    );
    assert_eq!(
        home_device_pool(&client, &credential("account-a"), Some(b.clone()))
            .await
            .unwrap(),
        a,
        "a competing node adopts the stored identity"
    );
    assert_eq!(
        home_device_pool(&client, &credential("account-b"), Some(b.clone()))
            .await
            .unwrap(),
        b
    );
    assert_eq!(values.lock().unwrap().len(), 2);
    let before = home.commands().len();
    let err = home_device_pool(&client, &credential(" "), None).await.unwrap_err();
    assert_eq!(err.scope, FailureScope::Transport);
    assert_eq!(
        home.commands().len(),
        before,
        "empty identity cannot access shared state"
    );
    // A Home auth index identifies the same account across local file names.
    let mut indexed = credential("another-local-file");
    indexed
        .attributes
        .insert(crate::config::credentials::HOME_AUTH_INDEX.into(), "account-a".into());
    assert_eq!(home_device_pool(&client, &indexed, None).await.unwrap(), a);
    // Stored valid pools are canonicalized with an existing-only write.
    let key = values
        .lock()
        .unwrap()
        .iter()
        .find(|(_, v)| v.contains(&b))
        .unwrap()
        .0
        .clone();
    values
        .lock()
        .unwrap()
        .insert(key.clone(), json!([format!(" {b} "), a]).to_string());
    assert_eq!(
        home_device_pool(&client, &credential("account-b"), None).await.unwrap(),
        b
    );
    assert_eq!(
        serde_json::from_str::<Value>(&values.lock().unwrap()[&key]).unwrap(),
        json!([b])
    );
    assert!(home.commands().iter().any(|args| args.iter().any(|a| a == "XX")));
    for bad in ["not-json", "[]", "[1]"] {
        values.lock().unwrap().insert(key.clone(), bad.into());
        assert!(
            home_device_pool(&client, &credential("account-b"), None).await.is_err(),
            "unsafe stored state is refused: {bad}"
        );
    }
}

/// Claude OAuth requests go out with Claude Code's axios header order and spelling
/// (auth/claude/utls_transport.go) on the raw HTTP/1.1 wire: the token POST and the
/// profile GET.
#[tokio::test]
async fn oauth_requests_keep_their_wire_order_and_spelling() {
    use tokio::io::AsyncBufReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut heads = Vec::new();
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut io = tokio::io::BufReader::new(tcp);
            let (mut names, mut length) = (Vec::new(), 0);
            loop {
                let mut line = String::new();
                io.read_line(&mut line).await.unwrap();
                let line = line.trim_end().to_owned();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(": ") {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.parse().unwrap();
                    }
                    names.push(name.to_owned());
                }
            }
            let mut body = vec![0; length];
            io.read_exact(&mut body).await.unwrap();
            io.get_mut()
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            heads.push(names);
        }
        heads
    });
    let oauth = OAuth::with_endpoints(
        crate::net::Client::builder().http1_only().build().unwrap(),
        &format!("{base}/token"),
        &format!("{base}/profile"),
        &format!("{base}/roles"),
    );
    let token = oauth.request(crate::net::Method::POST, &oauth.token_url).unwrap();
    token.body("{}").send().await.unwrap();
    let profile = oauth
        .request(crate::net::Method::GET, &oauth.profile_url)
        .unwrap()
        .header("authorization", "Bearer fake-token")
        .header("cache-control", "no-cache");
    profile.send().await.unwrap();
    let heads = server.await.unwrap();
    assert_eq!(heads[0], crate::providers::wire::OAUTH_TOKEN);
    assert_eq!(heads[1], crate::providers::wire::OAUTH_INSPECT);
}
