//! Standalone in-flight request counts (Go `conductor_inflight.go`, CLIProxyAPI
//! b285660f): one [`Scope`] per dispatched request, open from before credential
//! selection, through retries, to the end of its response stream. Operators read the
//! counts to decide when to restart or drain.
//!
//! Only counts, start times and provider names are kept: no request data, client
//! addresses or credential identifiers. Home mode counts nothing here; Home's execution
//! registry tracks its executions.
//!
//! A Codex response-steering turn keeps one stream for the rest of its downstream
//! connection. Its executor reports when a request runs on that stream
//! ([`crate::execution::StreamActivity`]); between requests the turn stays open but is
//! not counted.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

struct Open {
    /// When the request, or the stream's current request, started; `None` while it does
    /// not run.
    started: Option<SystemTime>,
    /// The stream's own report ([`crate::execution::StreamActivity`]); a stream that
    /// reports nothing runs until it ends.
    serving: bool,
    /// Writes of a reply the stream already handed over ([`Handle::delivering`]).
    delivering: usize,
    /// The provider of the credential selected last; `None` before selection.
    provider: Option<String>,
    /// Whether the request runs ([`Open::settle`]), for [`Handle::idle`]. Closing the
    /// request drops it, which also ends a wait.
    running: tokio::sync::watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    next: u64,
    open: HashMap<u64, Open>,
}

/// The in-flight requests of one runtime.
#[derive(Default)]
pub struct InFlight(Mutex<State>);

/// The counts the Management API reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub in_flight: usize,
    /// When the oldest running request started; `None` while none runs.
    pub oldest_started_at: Option<SystemTime>,
    /// Running requests by the provider of the credential they selected last. A request
    /// still waiting for its first credential counts only in `in_flight`.
    pub by_provider: BTreeMap<String, usize>,
}

impl InFlight {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens a running request. It stays open until the returned scope is dropped.
    pub(crate) fn begin(self: &Arc<Self>) -> Scope {
        let mut state = self.state();
        let id = state.next;
        state.next += 1;
        state.open.insert(
            id,
            Open {
                started: Some(SystemTime::now()),
                serving: true,
                delivering: 0,
                provider: None,
                running: tokio::sync::watch::Sender::new(true),
            },
        );
        Scope(Handle {
            tracker: self.clone(),
            id,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state();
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
}

/// A reference to one open request that does not keep it open. Once the request
/// closed, it changes nothing.
#[derive(Clone)]
pub struct Handle {
    tracker: Arc<InFlight>,
    id: u64,
}

impl Open {
    /// The request runs while its stream serves it or a reply to it is being written;
    /// each run counts from its own start.
    fn settle(&mut self) {
        let running = self.serving || self.delivering > 0;
        if self.started.is_some() != running {
            self.started = running.then(SystemTime::now);
            self.running.send_replace(running);
        }
    }
}

impl Handle {
    fn update(&self, change: impl FnOnce(&mut Open)) {
        if let Some(open) = self.tracker.state().open.get_mut(&self.id) {
            change(open);
            open.settle();
        }
    }

    /// Keeps the request running until the returned guard drops: the server writes a
    /// reply its stream already handed over, which the stream may report as delivered
    /// once the consumer polls it again (`crate::providers::codex_duplex`).
    pub(crate) fn delivering(&self) -> Delivering {
        self.update(|open| open.delivering += 1);
        Delivering(self.clone())
    }

    /// Resolves once the request does not run: its stream serves nothing and no reply
    /// is being written ([`Handle::delivering`]), or the request closed. A shutdown
    /// drain closes a Codex response-steering connection then
    /// (`crate::gateway::websocket`): the stream's executor reports what it serves, and
    /// the connection takes the next item only after it wrote the last one.
    pub(crate) async fn idle(&self) {
        let Some(mut running) = self
            .tracker
            .state()
            .open
            .get(&self.id)
            .map(|open| open.running.subscribe())
        else {
            return;
        };
        // An error means the request closed.
        let _ = running.wait_for(|running| !running).await;
    }

    /// Attributes the request to `provider`, the provider of the credential it selected.
    pub(crate) fn selected(&self, provider: &str) {
        if let Some(open) = self.tracker.state().open.get_mut(&self.id)
            && open.provider.as_deref() != Some(provider)
        {
            open.provider = Some(provider.to_owned());
        }
    }
}

impl crate::execution::StreamActivity for Handle {
    /// A request starts running on the stream (counted from now) or none runs any more.
    fn running(&self, running: bool) {
        self.update(|open| open.serving = running);
    }
}

/// [`Handle::delivering`].
pub(crate) struct Delivering(Handle);

impl Drop for Delivering {
    fn drop(&mut self) {
        self.0
            .update(|open| open.delivering = open.delivering.saturating_sub(1));
    }
}

/// Keeps one request open; dropping it closes the request.
pub struct Scope(Handle);

impl Scope {
    pub(crate) fn handle(&self) -> Handle {
        self.0.clone()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.0.tracker.state().open.remove(&self.0.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::StreamActivity;

    fn providers(snapshot: &Snapshot) -> Vec<(&str, usize)> {
        snapshot.by_provider.iter().map(|(p, n)| (p.as_str(), *n)).collect()
    }

    #[test]
    fn counts_open_requests_by_their_selected_provider() {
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
        assert_eq!(providers(&snapshot), [("claude", 1), ("codex", 1)]);

        // A handle outlives its request without reopening it.
        let stale = first.handle();
        drop(first);
        stale.selected("xai");
        stale.running(true);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 1);
        assert_eq!(providers(&snapshot), [("claude", 1)]);
        drop(second);
        assert_eq!(tracker.snapshot(), Snapshot::default());
    }

    /// A stream that outlives its requests counts only while one runs, each from its own
    /// start.
    #[test]
    fn a_stream_between_requests_is_not_counted() {
        let tracker = Arc::new(InFlight::default());
        let older = tracker.begin();
        let older_start = tracker.snapshot().oldest_started_at.unwrap();
        let steering = tracker.begin();
        steering.handle().selected("codex");
        steering.handle().running(false);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.in_flight, 1);
        assert!(snapshot.by_provider.is_empty());
        drop(older);
        assert_eq!(
            tracker.snapshot(),
            Snapshot::default(),
            "the waiting stream is not counted"
        );

        let resumed = SystemTime::now();
        steering.handle().running(true);
        // Repeated reports change nothing, the start time included.
        let snapshot = tracker.snapshot();
        steering.handle().running(true);
        assert_eq!(tracker.snapshot(), snapshot);
        assert_eq!(snapshot.in_flight, 1);
        assert_eq!(providers(&snapshot), [("codex", 1)]);
        let started = snapshot.oldest_started_at.unwrap();
        assert!(
            started >= resumed && started >= older_start,
            "counted from its own start"
        );

        // A reply being written keeps it running after the stream reported it done.
        let delivering = steering.handle().delivering();
        steering.handle().running(false);
        assert_eq!(tracker.snapshot(), snapshot);
        drop(delivering);
        assert_eq!(tracker.snapshot(), Snapshot::default());
        drop(steering);
        assert_eq!(tracker.snapshot(), Snapshot::default());
    }

    /// `idle` waits while the request runs, a reply being written included, and
    /// resolves when nothing runs or the request closes.
    #[tokio::test]
    async fn idle_waits_for_the_request_to_stop_running() {
        use futures_util::FutureExt;
        let tracker = Arc::new(InFlight::default());
        let scope = tracker.begin();
        let handle = scope.handle();
        assert!(handle.idle().now_or_never().is_none(), "a new request runs");

        let idle = tokio::spawn({
            let handle = handle.clone();
            async move { handle.idle().await }
        });
        let delivering = handle.delivering();
        handle.running(false);
        tokio::task::yield_now().await;
        assert!(!idle.is_finished(), "a reply is still being written");
        drop(delivering);
        tokio::time::timeout(std::time::Duration::from_secs(5), idle)
            .await
            .expect("the request stopped running")
            .unwrap();
        assert!(handle.idle().now_or_never().is_some());

        handle.running(true);
        let idle = tokio::spawn({
            let handle = handle.clone();
            async move { handle.idle().await }
        });
        tokio::task::yield_now().await;
        assert!(!idle.is_finished());
        drop(scope);
        tokio::time::timeout(std::time::Duration::from_secs(5), idle)
            .await
            .expect("the request closed")
            .unwrap();
        assert!(handle.idle().now_or_never().is_some(), "a closed request is idle");
    }
}
