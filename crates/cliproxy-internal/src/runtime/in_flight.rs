//! Standalone in-flight request counts (Go `conductor_inflight.go`, CLIProxyAPI
//! b285660f): one [`Scope`] per dispatched request, open from before credential
//! selection, through retries, to the end of its response stream. Operators read
//! the counts to decide when to restart, and shutdown waits for them to drain.
//!
//! Only counts, start times and provider names are kept: no request data, client
//! addresses or credential identifiers. Home mode does not count here; Home's execution
//! registry tracks its executions.
//!
//! A Codex response-steering WebSocket turn (`codex.response-steering`) keeps one
//! stream for the rest of its connection, so between its responses the request is
//! open but not counted ([`Handle::responding`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

struct Open {
    /// When the request, or its current response, started; `None` while it waits
    /// between responses.
    started: Option<SystemTime>,
    /// The provider of the credential selected last; `None` before selection.
    provider: Option<String>,
}

#[derive(Default)]
struct State {
    next: u64,
    open: HashMap<u64, Open>,
}

/// The in-flight requests of one runtime.
pub struct InFlight(tokio::sync::watch::Sender<State>);

impl Default for InFlight {
    fn default() -> Self {
        Self(tokio::sync::watch::Sender::new(State::default()))
    }
}

/// The counts the Management API reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub in_flight: usize,
    /// When the oldest open request started; `None` when none is open.
    pub oldest_started_at: Option<SystemTime>,
    /// Open requests by the provider of the credential they selected last. A request
    /// still waiting for its first credential is counted only in `in_flight`.
    pub by_provider: std::collections::BTreeMap<String, usize>,
}

impl InFlight {
    /// Opens a request. It stays open until the returned scope is dropped.
    pub fn begin(self: &Arc<Self>) -> Scope {
        let mut id = 0;
        self.0.send_modify(|state| {
            id = state.next;
            state.next += 1;
            state.open.insert(
                id,
                Open {
                    started: Some(SystemTime::now()),
                    provider: None,
                },
            );
        });
        Scope(Handle {
            tracker: self.clone(),
            id,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.0.borrow();
        let mut snapshot = Snapshot::default();
        for open in state.open.values() {
            let Some(started) = open.started else { continue };
            snapshot.in_flight += 1;
            snapshot.oldest_started_at = Some(snapshot.oldest_started_at.map_or(started, |t| t.min(started)));
            if let Some(provider) = &open.provider {
                *snapshot.by_provider.entry(provider.clone()).or_default() += 1;
            }
        }
        snapshot
    }

    /// Resolves once no request is counted.
    pub async fn idle(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx
            .wait_for(|state| state.open.values().all(|open| open.started.is_none()))
            .await;
    }
}

/// A reference to one open request that does not keep it open: the request's trace
/// holds it to attribute the request to the provider of each selected credential.
#[derive(Clone)]
pub struct Handle {
    tracker: Arc<InFlight>,
    id: u64,
}

impl Handle {
    /// Attributes the request to `provider` while it is open.
    pub fn selected(&self, provider: &str) {
        self.tracker
            .0
            .send_if_modified(|state| match state.open.get_mut(&self.id) {
                Some(open) if open.provider.as_deref() != Some(provider) => {
                    open.provider = Some(provider.to_owned());
                    true
                }
                _ => false,
            });
    }

    /// Counts the request again, from now, when a response starts (`true`), and stops
    /// counting it while it waits between responses (`false`).
    pub fn responding(&self, responding: bool) {
        self.tracker
            .0
            .send_if_modified(|state| match state.open.get_mut(&self.id) {
                Some(open) if open.started.is_some() != responding => {
                    open.started = responding.then(SystemTime::now);
                    true
                }
                _ => false,
            });
    }
}

/// Keeps one request open; dropping it closes the request.
pub struct Scope(Handle);

impl Scope {
    pub fn handle(&self) -> Handle {
        self.0.clone()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let Handle { tracker, id } = &self.0;
        tracker.0.send_modify(|state| {
            state.open.remove(id);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn counts_open_requests_by_their_selected_provider() {
        let tracker = Arc::new(InFlight::default());
        assert_eq!(tracker.snapshot(), Snapshot::default());
        let before = SystemTime::now();
        let first = tracker.begin();
        let second = tracker.begin();
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 2);
        assert!(snapshot.by_provider.is_empty(), "nothing selected yet");
        let oldest = snapshot.oldest_started_at.unwrap();
        assert!(oldest >= before && oldest <= SystemTime::now());

        // A retry on another provider moves the request; it is still one request.
        first.handle().selected("claude");
        second.handle().selected("claude");
        first.handle().selected("codex");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 2);
        assert_eq!(
            snapshot.by_provider.into_iter().collect::<Vec<_>>(),
            [("claude".to_owned(), 1), ("codex".to_owned(), 1)]
        );

        // A handle outlives its request without reopening it.
        let stale = first.handle();
        drop(first);
        stale.selected("xai");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 1);
        assert_eq!(
            snapshot.by_provider.into_iter().collect::<Vec<_>>(),
            [("claude".to_owned(), 1)]
        );

        // Between the responses of a steering turn the request is not counted; its next
        // response counts from its own start.
        let steering = tracker.begin();
        steering.handle().selected("codex");
        steering.handle().responding(false);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 1);
        assert_eq!(snapshot.by_provider.get("codex"), None);
        let resumed = SystemTime::now();
        steering.handle().responding(true);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 2);
        assert_eq!(snapshot.by_provider.get("codex"), Some(&1));
        assert!(snapshot.oldest_started_at.unwrap() <= resumed, "the older request");
        steering.handle().responding(false);
        assert_eq!(tracker.snapshot().in_flight, 1);

        let idle = tokio::spawn({
            let tracker = tracker.clone();
            async move { tracker.idle().await }
        });
        tokio::task::yield_now().await;
        assert!(!idle.is_finished(), "a request is still open");
        // The steering turn waiting between responses does not hold `idle`.
        drop(second);
        tokio::time::timeout(std::time::Duration::from_secs(5), idle)
            .await
            .expect("idle once the last request closes")
            .unwrap();
        assert_eq!(tracker.snapshot(), Snapshot::default());
    }
}
