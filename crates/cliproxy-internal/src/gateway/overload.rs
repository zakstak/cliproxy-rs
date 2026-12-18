//! Retryable admission failures before a new request is sent or recorded.

use std::path::Path;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};

use crate::config::{Config, overload::Policy};

const RETRY_AFTER: &str = "3";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Busy {
    Disk,
    Memory,
}

pub(crate) fn check(config: &Config) -> Option<Busy> {
    let policy = config.derived(|cfg| Policy::parse(&cfg.document).expect("validated overload policy"));
    check_usage(&policy, available_bytes, memory_bytes)
}

fn check_usage(
    policy: &Policy,
    available: impl FnOnce(&Path) -> Option<u64>,
    memory: impl FnOnce() -> Option<u64>,
) -> Option<Busy> {
    if let Some((path, floor)) = &policy.recording
        && available(path).is_none_or(|available| available < *floor)
    {
        return Some(Busy::Disk);
    }
    if let Some(limit) = policy.memory_bytes
        && memory().is_none_or(|used| used >= limit)
    {
        return Some(Busy::Memory);
    }
    None
}

impl Busy {
    fn message(self) -> &'static str {
        match self {
            Self::Disk => "Gateway busy: recording storage headroom is low or unavailable. Retry shortly.",
            Self::Memory => "Gateway busy: memory headroom is low or unavailable. Retry shortly.",
        }
    }

    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER));
        headers
    }

    pub(crate) fn http(self, anthropic: bool) -> Response {
        let status = if anthropic { 529 } else { 503 };
        let mut body = json!({"error": {
            "type": if anthropic { "overloaded_error" } else { "server_error" },
            "message": self.message(),
            "code": "gateway_overloaded"
        }});
        if anthropic {
            body["type"] = Value::String("error".to_owned());
        }
        let mut response = crate::gateway::respond::gin_json(status, body.to_string());
        response.headers_mut().extend(Self::headers());
        response
    }

    pub(crate) fn websocket(self) -> String {
        // The pinned Codex client retries the wrapped connection-limit code.
        let body = json!({"error": {
            "type": "server_error",
            "code": "websocket_connection_limit_reached",
            "message": self.message(),
        }});
        super::websocket_requests::error_payload(
            StatusCode::SERVICE_UNAVAILABLE.as_u16(),
            &body.to_string(),
            Some(&Self::headers()),
        )
    }
}

#[cfg(unix)]
fn available_bytes(path: &Path) -> Option<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and stat points to writable storage.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs initialized the result on success.
    let stat = unsafe { stat.assume_init() };
    let bytes = u128::from(stat.f_bavail) * u128::from(stat.f_frsize);
    Some(u64::try_from(bytes).unwrap_or(u64::MAX))
}

#[cfg(not(unix))]
fn available_bytes(_: &Path) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn memory_bytes() -> Option<u64> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let group = cgroups.lines().find_map(|line| line.strip_prefix("0::/"))?;
    let stat = std::fs::read_to_string(Path::new("/sys/fs/cgroup").join(group).join("memory.stat")).ok()?;
    private_memory(&stat)
}

#[cfg(not(target_os = "linux"))]
fn memory_bytes() -> Option<u64> {
    None
}

/// The cgroup's anonymous, shared and socket bytes. Leave reclaimable recording
/// page cache out of the threshold.
#[cfg(any(test, target_os = "linux"))]
fn private_memory(stat: &str) -> Option<u64> {
    let mut anon = None;
    let mut other = 0_u64;
    for line in stat.lines() {
        let Some((kind, value)) = line.split_once(' ') else {
            continue;
        };
        match kind {
            "anon" => anon = Some(value.trim().parse::<u64>().ok()?),
            "shmem" | "sock" => other = other.saturating_add(value.trim().parse::<u64>().ok()?),
            _ => {}
        }
    }
    anon.map(|anon| anon.saturating_add(other))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_headroom_and_missing_probes_stop_new_turns() {
        let policy = Policy {
            recording: Some(("/recordings".into(), 500)),
            memory_bytes: Some(1_000),
        };
        assert_eq!(check_usage(&policy, |_| Some(499), || Some(0)), Some(Busy::Disk));
        assert_eq!(check_usage(&policy, |_| None, || Some(0)), Some(Busy::Disk));
        assert_eq!(check_usage(&policy, |_| Some(500), || Some(1_000)), Some(Busy::Memory));
        assert_eq!(check_usage(&policy, |_| Some(500), || None), Some(Busy::Memory));
        assert_eq!(check_usage(&policy, |_| Some(500), || Some(999)), None);
        assert_eq!(
            check_usage(&Policy::default(), |_| panic!("disabled"), || panic!("disabled")),
            None
        );
    }

    #[test]
    fn memory_threshold_excludes_file_cache_and_requires_anonymous_usage() {
        assert_eq!(private_memory("anon 100\nfile 900\nshmem 5\nsock 2\n"), Some(107));
        assert_eq!(private_memory("file 900\n"), None);
    }

    #[test]
    fn websocket_busy_is_retryable_for_codex_and_does_not_claim_quota() {
        let payload: Value = serde_json::from_str(&Busy::Disk.websocket()).unwrap();
        assert_eq!(payload["status"], 503);
        assert_eq!(payload["error"]["code"], "websocket_connection_limit_reached");
        assert_eq!(payload["headers"]["Retry-After"], "3");
    }

    #[tokio::test]
    async fn authenticated_busy_requests_skip_body_and_capture_while_health_and_models_stay_up() {
        use axum::body::{Body, Bytes};
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!("cliproxy-overload-{}", uuid::Uuid::new_v4()));
        let auth = dir.join("auth");
        let logs = dir.join("logs");
        std::fs::create_dir_all(&auth).unwrap();
        std::fs::create_dir(&logs).unwrap();
        let config = Config::parse(&format!(
            "oauth: {{auth-dir: '{auth}'}}\naccess: {{api-keys: [local-test]}}\n\
             observability: {{logs: {{request-log: true}}}}\n\
             server:\n  overload:\n    recording-path: '{dir}'\n    min-recording-free-bytes: 9223372036854775807\n",
            auth = auth.display(),
            dir = dir.display(),
        ))
        .unwrap();
        let rt = std::sync::Arc::new(crate::gateway::testing::runtime(
            config,
            Vec::new(),
            crate::providers::Executors {
                claude: crate::providers::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
                codex: Default::default(),
                meta: Default::default(),
                xai: Default::default(),
            },
        ));
        let management = crate::gateway::management::Management::with_options(
            rt.clone(),
            dir.join("config.yaml"),
            crate::gateway::management::Options {
                log_dir: Some(logs.clone()),
                ..Default::default()
            },
        );
        let app = crate::gateway::request_logging::router(&management, crate::gateway::router(rt));
        for (path, auth, status) in [
            ("/v1/responses", "local-test", 503),
            ("/v1/messages", "local-test", 529),
            ("/v1/realtime/calls", "local-test", 503),
            ("/v1/responses", "invalid", 401),
        ] {
            let request = Request::post(path)
                .header(header::AUTHORIZATION, format!("Bearer {auth}"))
                .body(Body::from_stream(futures_util::stream::poll_fn(
                    |_| -> std::task::Poll<Option<Result<Bytes, std::io::Error>>> {
                        panic!("refused request body was polled")
                    },
                )))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status, "{path}");
            if auth == "local-test" {
                assert_eq!(response.headers()[header::RETRY_AFTER], "3");
                let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"]["code"], "gateway_overloaded");
                if status == 529 {
                    assert_eq!(body["error"]["type"], "overloaded_error");
                }
                assert_eq!(std::fs::read_dir(&logs).unwrap().count(), 0);
            }
        }
        for path in ["/healthz", "/v1/models"] {
            let request = Request::get(path)
                .header(header::AUTHORIZATION, "Bearer local-test")
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), 200, "{path}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
