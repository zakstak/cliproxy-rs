//! Remote model catalog refresh against local mock sources. Its own test binary: the
//! refresh swaps the process-wide static catalog.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use cliproxy_internal::catalog::{catalog_generation, pinned};

const EMBEDDED: &str = include_str!("../src/catalog/models.json");

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A model that exercises the typed catalog decode (in the `meta` section; the case
/// first used the `gemini` section, removed with issue #49): nulls in a string list and
/// a header map, HTML characters, the integer `-0` and unknown members.
const TYPED_MODEL: &str = r#"{"id":"gemini-typed","inputTokenLimit":123,"supportedInputModalities":[null,"text"],"config":{"override_header":{"X-Test":null,"b":"<v>"}},"thinking":{"min":1,"levels":["low"],"disable_type":"x"},"display_name":"D","created":-0,"native_capabilities":{"web_search":true},"unknown":{"a":[1.5]}}"#;

/// The Management API's model definition for [`TYPED_MODEL`]. Every definition carries
/// `id`, `object`, `created`, `owned_by` and `type`, empty or zero when the catalog
/// omits them. A null list item or header value reads as `""`, `-0` reads as 0, and
/// members the catalog schema does not define are dropped.
fn typed_model_definition() -> serde_json::Value {
    serde_json::json!({
        "id": "gemini-typed",
        "object": "",
        "created": 0,
        "owned_by": "",
        "type": "",
        "display_name": "D",
        "inputTokenLimit": 123,
        "supportedInputModalities": ["", "text"],
        "thinking": {"min": 1, "disable_type": "x", "levels": ["low"]},
        "config": {"override_header": {"X-Test": "", "b": "<v>"}},
    })
}

/// The model definitions `body` lists, from a `{"channel":...,"models":[...]}` answer.
fn listed_definitions(body: &str) -> Vec<serde_json::Value> {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    assert_eq!(parsed["channel"], "meta", "{body}");
    parsed["models"].as_array().unwrap_or_else(|| panic!("{body}")).clone()
}

/// Catalogs refused whole (docs/DIFFERENCES-FROM-GO.md, remote model catalogs), as raw
/// text: a parsed `Value` cannot hold repeated members. Each adds one model (or a
/// section) to the otherwise acceptable refreshed catalog. Each case is ambiguous or
/// mistyped: an integer field spelled with a fraction or an exponent, or out of range;
/// a member repeated (also under another letter case), where readers disagree on which
/// value wins; a null where a string is required; a member name in the wrong case
/// inside `thinking`; or an ID that decodes empty. A refused catalog keeps the current
/// one instead of guessing.
const REFUSED: [(&str, &str); 17] = [
    (
        "repeated_header_bad_first",
        r#"{"id":"g","config":{"override_header":{"X-Test":123,"X-Test":"ok"}}}"#,
    ),
    ("zero_fraction", r#"{"id":"g","inputTokenLimit":0.0}"#),
    ("negative_zero_fraction", r#"{"id":"g","inputTokenLimit":-0.0}"#),
    ("zero_exponent", r#"{"id":"g","inputTokenLimit":-0e0}"#),
    ("underflow", r#"{"id":"g","inputTokenLimit":1e-400}"#),
    ("thinking_fraction", r#"{"id":"g","thinking":{"max":-0.0}}"#),
    (
        "repeated_in_two_cases",
        r#"{"id":"g","inputTokenLimit":1,"InputTokenLimit":2,"inputTokenLimit":3}"#,
    ),
    (
        "repeated_after_bad",
        r#"{"id":"g","inputTokenLimit":"bad","inputTokenLimit":123}"#,
    ),
    (
        "repeated_list",
        r#"{"id":"g","supported_parameters":["a","b"],"supported_parameters":["c"]}"#,
    ),
    (
        "repeated_thinking",
        r#"{"id":"g","thinking":{"min":1},"thinking":{"max":2}}"#,
    ),
    (
        "repeated_native",
        r#"{"id":"g","native_capabilities":{"web_search":"x","web_search":true}}"#,
    ),
    ("thinking_member_case", r#"{"id":"g","thinking":{"Min":1}}"#),
    ("type_null", r#"{"id":"g","type":null}"#),
    ("levels_null", r#"{"id":"g","thinking":{"levels":[null]}}"#),
    ("empty_decoded_id", r#"{"id":"g","ID":""}"#),
    ("section_in_two_cases", r#"SECTION"META":[{"id":"b"}]"#),
    ("section_in_another_case", r#"LONE"META":[{"id":"b"}]"#),
];

/// An accepted model with `-0` in an integer field (read as 0) and a repeated header
/// name (the last value wins).
const LENIENT: &str = r#"{"id":"g-lenient","type":"gemini","owned_by":"google","context_length":4096,"thinking":{"min":-0,"max":1024},"config":{"override_header":{"X-Test":"a","X-Test":"ok","x-test":null}}}"#;

/// The refreshed catalog with `case` from [`REFUSED`] added, its model ID made unique so
/// that one wrongly accepted case cannot hide the next.
fn refused(modified: &str, name: &str, case: &str) -> String {
    let case = &case.replace(r#"{"id":"g""#, &format!(r#"{{"id":"g-{name}""#));
    if let Some(section) = case.strip_prefix("SECTION") {
        // After the last section, so this one is read last.
        return format!("{},{section}}}", modified.strip_suffix('}').unwrap());
    }
    if let Some(section) = case.strip_prefix("LONE") {
        // In place of the `meta` section, the last one.
        let meta = modified.find(r#""meta":["#).unwrap();
        return format!("{}{section}}}", &modified[..meta]);
    }
    modified.replacen(r#""meta":["#, &format!(r#""meta":[{case},"#), 1)
}

/// The embedded catalog with one extra Claude model and a placeholder for
/// [`TYPED_MODEL`], which [`render`] fills in.
fn with_extra_claude_model() -> serde_json::Map<String, serde_json::Value> {
    let mut root: serde_json::Map<String, serde_json::Value> = serde_json::from_str(EMBEDDED).unwrap();
    let mut extra = root["claude"][0].as_object().unwrap().clone();
    extra.insert("id".into(), "claude-refreshed-1".into());
    root["claude"].as_array_mut().unwrap().push(extra.into());
    root["meta"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"id": "TYPED_MODEL"}));
    root
}

/// `root` as text with [`TYPED_MODEL`] as written: serde would write its `-0` as `-0.0`.
fn render(root: &serde_json::Map<String, serde_json::Value>) -> String {
    serde_json::to_string(root)
        .unwrap()
        .replacen(r#"{"id":"TYPED_MODEL"}"#, TYPED_MODEL, 1)
}

#[tokio::test]
async fn refresh_skips_failing_sources_and_swaps_a_changed_catalog() {
    let hits = Arc::new(AtomicUsize::new(0));
    let root = with_extra_claude_model();
    let modified = render(&root);
    let invalid = r#"{"claude":[{"id":"a"},{"id":"a"}]}"#.to_owned();
    // The typed decode refuses a fractional token limit.
    let mistyped = {
        let mut root = root.clone();
        root["meta"][0]["inputTokenLimit"] = serde_json::json!(1.5);
        render(&root)
    };
    let lenient = modified.replacen(r#""meta":["#, &format!(r#""meta":[{LENIENT},"#), 1);
    let refused_cases: Vec<(&str, String)> = REFUSED.iter().map(|(n, c)| (*n, refused(&modified, n, c))).collect();
    let without_meta = {
        let mut root = root.clone();
        root.insert("meta".into(), serde_json::Value::Array(Vec::new()));
        render(&root)
    };
    let app = axum::Router::new()
        .route(
            "/{name}",
            axum::routing::get(move |State(hits): State<Arc<AtomicUsize>>, Path(name): Path<String>| {
                let (modified, invalid, mistyped, without_meta, refused_cases, lenient) = (
                    modified.clone(),
                    invalid.clone(),
                    mistyped.clone(),
                    without_meta.clone(),
                    refused_cases.clone(),
                    lenient.clone(),
                );
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    match name.as_str() {
                        "down" => (StatusCode::INTERNAL_SERVER_ERROR, String::new()).into_response(),
                        "invalid" => invalid.into_response(),
                        "mistyped" => mistyped.into_response(),
                        "modified" => modified.into_response(),
                        "lenient" => lenient.into_response(),
                        name if name.starts_with("refused-") => {
                            let case = refused_cases.iter().find(|(n, _)| name[8..] == **n).unwrap();
                            case.1.clone().into_response()
                        }
                        _ => without_meta.into_response(),
                    }
                }
            }),
        )
        .with_state(hits.clone());
    let base = serve(app).await;
    let urls = |names: &[&str]| names.iter().map(|n| format!("{base}/{n}")).collect::<Vec<_>>();

    assert!(pinned().lookup("claude-refreshed-1").is_none());
    let mut metadata = serde_json::Map::new();
    metadata.insert("type".into(), "claude".into());
    metadata.insert("access_token".into(), "fake-token".into());
    let credential = cliproxy_internal::credential::Credential::from_file(
        std::path::Path::new("/auth"),
        std::path::Path::new("/auth/c.json"),
        metadata,
    )
    .unwrap();
    let mut metadata = serde_json::Map::new();
    metadata.insert("type".into(), "meta".into());
    metadata.insert("access_token".into(), "fake-meta-token".into());
    let meta = cliproxy_internal::credential::Credential::from_file(
        std::path::Path::new("/auth"),
        std::path::Path::new("/auth/g.json"),
        metadata,
    )
    .unwrap();
    let meta_id = meta.id.clone();
    let executors = cliproxy_internal::providers::Executors {
        claude: cliproxy_internal::providers::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
        codex: Default::default(),
        meta: Default::default(),
        xai: Default::default(),
    };
    let auth = std::env::temp_dir().join(format!("model-updater-{}", std::process::id()));
    std::fs::create_dir_all(&auth).unwrap();
    let config = auth.join("config.yaml");
    let hash = bcrypt::hash("fake-management-only", 4).unwrap();
    let yaml = format!(
        "api-keys:\n  - fake-client-key\nmanagement:\n  secret-key: '{hash}'\noauth:\n  auth-dir: {}\n",
        auth.display()
    );
    std::fs::write(&config, yaml).unwrap();
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        cliproxy_internal::config::Config::load(&config).unwrap(),
        vec![credential, meta],
        executors,
    ));
    let registered =
        |rt: &cliproxy_internal::runtime::Runtime| rt.registry().ids().any(|id| id == "claude-refreshed-1");
    assert!(!registered(&rt));
    let management = cliproxy_internal::gateway::management::Management::new(rt.clone(), config);
    let app = cliproxy_internal::gateway::app(rt.clone(), cliproxy_internal::gateway::management::router(management));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let served = |addr: std::net::SocketAddr| async move {
        cliproxy_internal::net::Client::new()
            .get(format!("http://{addr}/v8/management/routing/model-definitions/meta"))
            .bearer_auth("fake-management-only")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    let meta_before = pinned().channel("meta").len();
    let generation = catalog_generation();

    // Every source fails: the current catalog stays.
    cliproxy_internal::gateway::model_updater::refresh(&urls(&["down", "invalid", "mistyped"])).await;
    assert_eq!(catalog_generation(), generation);

    // Each refused catalog leaves the catalog and the served definitions as they were.
    let mut accepted = Vec::new();
    for (name, _) in REFUSED {
        let (before, served_before) = (catalog_generation(), served(addr).await);
        cliproxy_internal::gateway::model_updater::refresh(&urls(&[&format!("refused-{name}")])).await;
        if catalog_generation() != before || served(addr).await != served_before {
            accepted.push(name);
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:?}");

    // A 500 and an invalid catalog are skipped; the third source is applied.
    cliproxy_internal::gateway::model_updater::refresh(&urls(&["down", "invalid", "modified"])).await;
    assert_eq!(hits.load(Ordering::SeqCst), 6 + REFUSED.len());
    assert_eq!(catalog_generation(), generation + 1);
    assert!(pinned().lookup("claude-refreshed-1").is_some());
    // Management's model definitions read the refreshed catalog.
    let definitions = cliproxy_internal::catalog::dynamic::static_definitions("claude").unwrap();
    assert_eq!(definitions.last().unwrap().id, "claude-refreshed-1");
    // ... and list the refreshed typed model last, as the catalog orders it.
    let body = served(addr).await;
    assert_eq!(
        listed_definitions(&body).last(),
        Some(&typed_model_definition()),
        "{body}"
    );
    std::fs::remove_dir_all(&auth).unwrap();
    // A refresh re-registers the credentials of changed providers.
    assert!(registered(&rt));

    // The same content again changes nothing.
    let reader = pinned();
    let previous = Arc::downgrade(&reader);
    cliproxy_internal::gateway::model_updater::refresh(&urls(&["modified"])).await;
    assert_eq!(catalog_generation(), generation + 1);
    assert!(Arc::ptr_eq(&reader, &pinned()));

    // An empty remote `meta` section keeps the current one.
    cliproxy_internal::gateway::model_updater::refresh(&urls(&["no-meta"])).await;
    assert_eq!(catalog_generation(), generation + 1, "identical once meta is kept");
    // The refreshed `meta` section carries the typed model too.
    assert_eq!(pinned().channel("meta").len(), meta_before + 1);

    // `-0` is 0 in the static catalog, the Meta credential's registration, the client
    // model list and the management rendering; the last of repeated header names wins.
    cliproxy_internal::gateway::model_updater::refresh(&urls(&["lenient"])).await;
    assert_eq!(catalog_generation(), generation + 2);
    let thinking = |min, max| {
        Some(cliproxy_internal::catalog::ThinkingSupport {
            min,
            max,
            ..Default::default()
        })
    };
    let current = pinned();
    let model = current.lookup("g-lenient").unwrap();
    assert_eq!(model.thinking, thinking(0, 1024));
    assert!(reader.lookup("g-lenient").is_none());
    assert!(reader.lookup("claude-refreshed-1").is_some());
    drop(reader);
    assert!(previous.upgrade().is_none(), "the replaced catalog still has an owner");
    let spec = rt.registry().client_model(&meta_id, "g-lenient").expect("registered");
    assert_eq!(
        (spec.owned_by.as_str(), spec.context_length, spec.thinking.clone()),
        ("google", 4096, thinking(0, 1024))
    );
    let models: serde_json::Value = cliproxy_internal::net::Client::new()
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth("fake-client-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "g-lenient");
    assert_eq!(listed.expect("listed")["owned_by"], "google", "{models}");
    // The management definition: a zero `thinking.min` is omitted like other empty
    // optional members, and header names that differ only in case stay separate.
    let body = served(addr).await;
    let lenient = listed_definitions(&body).into_iter().find(|m| m["id"] == "g-lenient");
    assert_eq!(
        lenient,
        Some(serde_json::json!({
            "id": "g-lenient",
            "object": "",
            "created": 0,
            "owned_by": "google",
            "type": "gemini",
            "context_length": 4096,
            "thinking": {"max": 1024},
            "config": {"override_header": {"X-Test": "ok", "x-test": ""}},
        })),
        "{body}"
    );
}
