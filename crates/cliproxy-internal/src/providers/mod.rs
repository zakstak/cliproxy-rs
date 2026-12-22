//! Upstream executors. One module per provider; each owns its wire format, auth headers
//! and HTTP client profile. [`Executors`] dispatches on `Credential::provider`.
//!
//! Each call gets the config snapshot current when the request started, so a hot reload
//! never changes behaviour halfway through one execution.
//!
//! Credential preparation (token refresh, device identity creation) is a two-step
//! contract so the runtime can single-flight it: [`Executors::readiness`] is a cheap
//! check, and [`Executors::prepare`] does the work and returns a [`MetadataPatch`] that
//! the runtime commits. Executors never write credential files themselves.
//!
//! [`Readiness`] separates the two reasons Go prepares a credential. Requests block only
//! on [`Readiness::PrepareNow`] (Go `RequestAuthPreparer`: Claude identity, Meta API-key
//! mint). Token refresh is
//! [`Readiness::RefreshSoon`]: the
//! background loop refreshes inside the provider's refresh lead while requests keep
//! using the current token, and an upstream 401 triggers one refresh-and-retry (Go
//! `tryRefreshAfterUnauthorized`). An already expired token is still `RefreshSoon`:
//! Go sends it and recovers on 401.

mod cancel;
pub mod claude;
mod claude_input_tokens;
pub mod claude_login;
pub mod codex;
mod codex_ambiguous;
mod codex_capture;
#[cfg(any(test, feature = "test-support"))]
pub mod codex_contract;
pub mod codex_event;
pub mod codex_identity;
pub mod codex_images;
mod codex_json;
pub mod codex_live;
pub mod codex_oauth;
pub mod codex_quota;
pub mod codex_refresh;
mod codex_request;
mod codex_response;
mod codex_retry;
pub(crate) mod codex_secret;
pub mod codex_siwc;
pub mod codex_siwc_bind;
mod codex_sse;
mod codex_terminal;
#[cfg(test)]
mod codex_testkit;
mod codex_tls;
mod codex_tokens;
mod codex_ws;
mod compaction_capsule;
#[cfg(test)]
mod device_fixture;
mod go_std;
mod helpers;
pub(crate) use helpers::last_refresh;
mod home_replay;
pub(crate) mod login;
pub mod meta;
pub mod meta_auth;
mod meta_codex;
mod meta_identity;
mod meta_wire;
pub mod multipart;
pub mod oauth;
mod openai_http;
mod openai_payload;
mod payload_barrier;
pub mod proxy;
mod quota;
#[cfg(test)]
mod reasoning_testkit;
mod replay;
#[cfg(feature = "test-support")]
pub mod test_support;
#[cfg(any(test, feature = "test-support"))]
mod test_tls;
mod tls;
mod tokenizer;
mod tokens;
mod upstream;
#[cfg(test)]
mod usage_testkit;
mod wire;
mod ws_cause;
mod ws_observation;
pub mod xai;
pub mod xai_auth;
mod xai_replay;
mod xai_request;
mod xai_response;
mod xai_sse;
pub mod xai_url;
mod xai_ws;

use crate::config::Config;
use crate::credential::{Credential, MetadataPatch};
use crate::execution::{ExecError, ExecRequest, ExecResponse, ExecSession, FailureScope};

pub use xai_ws::websockets_enabled;

/// What a credential needs before or around use. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Usable as is; nothing to refresh.
    Ready,
    /// Usable now; the background refresh loop should prepare it.
    RefreshSoon,
    /// Unusable until prepared; requests wait on the single-flighted preparation.
    PrepareNow,
}

pub struct Executors {
    pub claude: claude::ClaudeExecutor,
    pub codex: codex::CodexExecutor,
    /// Meta Muse device logins and API keys.
    pub meta: meta::MetaExecutor,
    /// Grok (xAI) OAuth logins and API keys.
    pub xai: xai::XaiExecutor,
}

/// The built-in upstream providers. Every other provider name has no executor: its
/// credentials never enter selection.
pub const PROVIDERS: [&str; 4] = ["claude", "codex", meta::PROVIDER, xai::PROVIDER];

/// The losses of the upstream sockets the executors hold for one downstream session
/// ([`Executors::session_losses`]). Each socket's loss is taken once: a loss the handler
/// let pass while a turn moved to another socket never fires again, and the new socket's
/// own loss still does.
pub struct SessionLosses {
    codex: codex::SessionLosses,
    xai: codex::SessionLosses,
}

impl SessionLosses {
    /// Resolves with the next socket loss not taken yet, and takes it; pending while no
    /// socket is lost. Cancel safe.
    pub async fn next(&mut self) -> codex::TakenLoss {
        tokio::select! {
            error = self.codex.next() => error,
            error = self.xai.next() => error,
        }
    }

    /// The Codex session's losses, sharing what this subscription took.
    pub fn codex(&self) -> &codex::SessionLosses {
        &self.codex
    }
}

impl crate::runtime::quota::QuotaSource for claude::ClaudeExecutor {
    fn quota_snapshot(&self, credential_id: &str) -> Option<crate::runtime::quota::Snapshot> {
        self.quota().snapshot(credential_id)
    }
}

impl crate::runtime::quota::QuotaSource for codex::CodexExecutor {
    fn quota_snapshot(&self, credential_id: &str) -> Option<crate::runtime::quota::Snapshot> {
        self.quota().snapshot(credential_id)
    }
}

impl Executors {
    pub(crate) fn quota_source(&self, provider: &str) -> Option<&dyn crate::runtime::quota::QuotaSource> {
        match provider {
            "claude" => Some(&self.claude),
            "codex" => Some(&self.codex),
            _ => None,
        }
    }

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        match credential.provider.as_str() {
            "claude" => self.claude.execute(credential, req, cfg).await,
            "codex" => self.codex.execute(credential, req, cfg).await,
            meta::PROVIDER => self.meta.execute(credential, req, cfg).await,
            xai::PROVIDER => self.xai.execute(credential, req, cfg, false).await,
            other => Err(no_executor(other)),
        }
    }

    /// The Images API (`/v1/images/generations`, `/v1/images/edits`) for providers that
    /// serve it directly. `request_path` is the inbound route; `req.stream` asks for the
    /// upstream event stream passed through raw.
    ///
    /// `on_format` hears the `response_format` an xAI credential's payload rules settled
    /// on; the Codex adapter keeps its own contract and never calls it.
    pub async fn images(
        &self,
        credential: &Credential,
        req: ExecRequest,
        request_path: &str,
        cfg: &Config,
        on_format: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> Result<ExecResponse, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.images(credential, req, request_path, cfg).await,
            xai::PROVIDER => self.xai.images(credential, req, request_path, cfg, on_format).await,
            other => Err(no_executor(other)),
        }
    }

    /// The Videos API (`/v1/videos*`, `/openai/v1/videos*`) for providers that serve it.
    /// `request_path` is the inbound route; a route other than generations, edits or
    /// extensions polls the job named by the body's `request_id`.
    pub async fn videos(
        &self,
        credential: &Credential,
        req: ExecRequest,
        request_path: &str,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        match credential.provider.as_str() {
            xai::PROVIDER => self.xai.videos(credential, req, request_path, cfg).await,
            other => Err(no_executor(other)),
        }
    }

    /// The OpenAI speech routes (`/v1/audio/speech`, `/v1/tts`): Go's `openai-speech`
    /// source, which only the xAI executor serves.
    pub async fn speech(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        match credential.provider.as_str() {
            xai::PROVIDER => self.xai.speech(credential, req, cfg).await,
            other => Err(no_executor(other)),
        }
    }

    /// One turn of a downstream Responses WebSocket session. Codex and xAI credentials
    /// with `websockets` keep a pooled upstream socket per session; every other credential
    /// runs an ordinary execution and cannot continue upstream state, so a continuation
    /// turn fails with [`ExecError::replay_required`].
    pub async fn execute_in_session(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        session: &ExecSession,
    ) -> Result<ExecResponse, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.execute_in_session(credential, req, cfg, session).await,
            xai::PROVIDER => self.xai.execute_in_session(credential, req, cfg, session).await,
            _ if session.continuation => Err(ExecError::replay_required()),
            _ => self.execute(credential, req, cfg).await,
        }
    }

    /// Whether `credential` keeps upstream conversation state on a session socket, so
    /// the next turn may be sent as an incremental continuation.
    pub fn session_upstream(&self, credential: &Credential) -> bool {
        match credential.provider.as_str() {
            "codex" => codex::CodexExecutor::upstream_websocket(credential),
            xai::PROVIDER => xai::XaiExecutor::session_upstream(credential),
            _ => false,
        }
    }

    /// A new attempt of session `id` starts, whatever credential and transport it uses.
    /// It owns no socket until it acquires one, so a loss stands in for its failure only
    /// once it served on that socket. A pool that holds no live socket gives up the loss
    /// of its last one: that socket failed an earlier attempt, which the turn already
    /// dealt with, so a late notice from its reader reports nothing. A live socket keeps
    /// its own loss: it may still serve this attempt or a later turn.
    pub fn session_attempt(&self, id: &str) {
        self.codex.begin_session_attempt(id);
        self.xai.begin_session_attempt(id);
    }

    /// The losses of the upstream sockets the executors hold for session `id`.
    pub fn session_losses(&self, id: &str) -> SessionLosses {
        SessionLosses {
            codex: self.codex.session_losses(id),
            xai: self.xai.session_losses(id),
        }
    }

    /// Releases everything executors hold for session `id`.
    pub fn close_session(&self, id: &str) {
        self.codex.close_session(id);
        self.xai.close_session(id);
    }

    /// Go `CloseCodexWebsocketSessionsForAuthID` and `CloseXAIWebsocketSessionsForAuthID`
    /// for the credential store: given a removed credential's id, ends only the upstream
    /// WebSocket sessions that credential serves.
    pub fn credential_session_closer(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let codex = self.codex.ws.clone();
        let xai = self.xai.ws.clone();
        move |id| {
            codex.close_credential(id);
            xai.close_credential(id);
        }
    }

    /// Whether an executor serves this provider. Credentials of other providers never
    /// enter selection (Go skips auths whose executor is not registered).
    pub fn supports(&self, provider: &str) -> bool {
        PROVIDERS.contains(&provider)
    }

    /// Go `authHasRefreshCredential`: whether an upstream 401 on `credential` should be
    /// followed by one forced [`Self::prepare`] and a retry (Go
    /// `tryRefreshAfterUnauthorized`). A refresh token qualifies for every provider;
    /// Meta re-mints its API key from its device token. Providers that recover from a
    /// 401 another way add an arm here.
    pub fn has_refresh_credential(&self, credential: &Credential) -> bool {
        let filled = |v: Option<&str>| v.is_some_and(|v| !v.trim().is_empty());
        if filled(credential.str("refresh_token")) || filled(credential.str("refreshToken")) {
            return true;
        }
        // Go `CodexSIWCNeedsRefresh`'s hasRefresh: a `siwc` refresh token and client ID.
        // ponytail: Go asks it of every provider; Codex only until the Claude replay.
        if credential.provider == "codex" && codex_siwc::refresh_due(credential, chrono::Utc::now()).is_some() {
            return true;
        }
        credential.provider.trim().eq_ignore_ascii_case("meta")
            && (filled(credential.str("dca_token"))
                || filled(credential.attributes.get("dca_token").map(String::as_str)))
    }

    /// Whether `credential` needs preparation, and whether requests must wait for it.
    /// Must be cheap and side-effect free. Providers without request-time preparation
    /// report `RefreshSoon` whenever `needs_prepare` holds.
    pub fn readiness(&self, credential: &Credential, cfg: &Config) -> Readiness {
        if !self.needs_prepare(credential, cfg) {
            return Readiness::Ready;
        }
        match credential.provider.as_str() {
            "claude" if oauth::needs_identity(credential) => Readiness::PrepareNow,
            meta::PROVIDER if self.meta.must_mint(credential) => Readiness::PrepareNow,
            _ => Readiness::RefreshSoon,
        }
    }

    /// Whether `credential` needs any preparation (`readiness` is not `Ready`). Must be
    /// cheap and side-effect free. Providers implement this; the runtime reads
    /// [`Self::readiness`].
    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    /// [`Self::needs_prepare`] as of `now`. Once true it stays true as time passes until
    /// the credential is prepared: every provider compares an expiry or a last refresh
    /// with the clock.
    pub fn needs_prepare_at(&self, credential: &Credential, cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        match credential.provider.as_str() {
            "claude" => self.claude.needs_prepare_at(credential, cfg, now),
            "codex" => self.codex.needs_prepare_at(credential, cfg, now),
            meta::PROVIDER => self.meta.needs_prepare_at(credential, cfg, now),
            xai::PROVIDER => self.xai.needs_prepare_at(credential, cfg, now),
            _ => false,
        }
    }

    /// The earliest time within `horizon` of `now` at which `credential` needs
    /// preparation (`now` if it already does), to one second. Bisects
    /// [`Self::needs_prepare_at`], so every provider's own rule decides; about a dozen
    /// cheap evaluations for a credential that comes due inside the horizon, one for
    /// the rest.
    pub fn prepare_due(
        &self,
        credential: &Credential,
        cfg: &Config,
        now: chrono::DateTime<chrono::Utc>,
        horizon: chrono::Duration,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        if self.needs_prepare_at(credential, cfg, now) {
            return Some(now);
        }
        let (mut lo, mut hi) = (now, now + horizon);
        if !self.needs_prepare_at(credential, cfg, hi) {
            return None;
        }
        while hi - lo > chrono::Duration::seconds(1) {
            let mid = lo + (hi - lo) / 2;
            if self.needs_prepare_at(credential, cfg, mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some(hi)
    }

    /// [`Self::prepare`] for a credential whose access token an upstream rejected, or a
    /// management refresh: Codex refreshes even when not due (Go marks the token rejected
    /// or forces the refresh). Other providers prepare as usual; most of them (Claude
    /// once its identity is known, Meta) refresh whenever asked.
    pub async fn prepare_forced(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.refresh_now(credential, cfg).await,
            _ => self.prepare(credential, cfg).await,
        }
    }

    /// [`Self::prepare_forced`] for a management refresh (Go `IsForceRefreshContext`):
    /// Codex refreshes every token partition that can refresh.
    pub async fn prepare_management(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.refresh_all(credential, cfg).await,
            _ => self.prepare_forced(credential, cfg).await,
        }
    }

    /// Prepares `credential` and returns the metadata change to commit.
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "claude" => self.claude.prepare(credential, cfg).await,
            "codex" => self.codex.prepare(credential, cfg).await,
            meta::PROVIDER => self.meta.prepare(credential, cfg).await,
            xai::PROVIDER => self.xai.prepare(credential, cfg).await,
            other => Err(no_executor(other)),
        }
    }
}

fn no_executor(provider: &str) -> ExecError {
    ExecError::local(
        500,
        FailureScope::Credential,
        format!("no executor for provider {provider:?}"),
    )
}

#[cfg(test)]
mod readiness_tests {
    use super::{Executors, Readiness, claude};
    use crate::config::Config;
    use crate::credential::Credential;
    use std::path::Path;

    fn credential(metadata: serde_json::Value) -> Credential {
        Credential::from_file(
            Path::new("/auth"),
            Path::new("/auth/a.json"),
            metadata.as_object().unwrap().clone(),
        )
        .unwrap()
    }

    fn rfc3339(offset: chrono::Duration) -> String {
        (chrono::Utc::now() + offset).to_rfc3339()
    }

    /// Requests block only on Go `ShouldPrepareRequestAuth` (Claude: an OAuth token
    /// without a canonical device pool or account UUID). Expiry, even past expiry, is a
    /// background refresh.
    #[test]
    fn only_missing_identity_blocks_requests() {
        let executors = Executors {
            claude: claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            meta: Default::default(),
            xai: Default::default(),
        };
        let cfg = Config::default();
        let pool = serde_json::json!(["a".repeat(64)]);
        let identified = |expired: String| {
            credential(serde_json::json!({
                "type": "claude",
                "access_token": "sk-ant-oat01-fake",
                "refresh_token": "fake-refresh",
                "claude_device_ids": pool,
                "account_uuid": "fake-account",
                "expired": expired,
            }))
        };
        let cases = [
            (identified(rfc3339(chrono::Duration::days(2))), Readiness::Ready),
            (identified(rfc3339(chrono::Duration::hours(1))), Readiness::RefreshSoon),
            (identified(rfc3339(-chrono::Duration::hours(1))), Readiness::RefreshSoon),
            (
                credential(serde_json::json!({
                    "type": "claude",
                    "access_token": "sk-ant-oat01-fake",
                    "refresh_token": "fake-refresh",
                    "expired": rfc3339(-chrono::Duration::hours(1)),
                })),
                Readiness::PrepareNow,
            ),
            (
                credential(serde_json::json!({"type": "claude", "access_token": "sk-ant-api03-fake"})),
                Readiness::Ready,
            ),
        ];
        for (i, (c, expected)) in cases.iter().enumerate() {
            assert_eq!(executors.readiness(c, &cfg), *expected, "case {i}");
        }
    }

    /// The refresh loop sleeps until `prepare_due`: each provider's own lead before
    /// expiry (Claude 4 h), to the second, `now` once due, and nothing past
    /// the horizon.
    #[test]
    fn prepare_due_finds_each_providers_deadline() {
        let executors = Executors {
            claude: claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            meta: Default::default(),
            xai: Default::default(),
        };
        let cfg = Config::default();
        let now = chrono::Utc::now();
        let horizon = chrono::Duration::hours(1);
        let with_expiry = |provider: &str, expiry: chrono::DateTime<chrono::Utc>| {
            credential(serde_json::json!({
                "type": provider,
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": expiry.to_rfc3339(),
            }))
        };
        let near = |got: Option<chrono::DateTime<chrono::Utc>>, want: chrono::DateTime<chrono::Utc>| {
            let got = got.expect("due inside the horizon");
            assert!((got - want).num_milliseconds().abs() <= 1000, "{got} vs {want}");
        };
        let offset = chrono::Duration::seconds(1337);
        let claude = with_expiry("claude", now + chrono::Duration::hours(4) + offset);
        near(executors.prepare_due(&claude, &cfg, now, horizon), now + offset);
        let due = with_expiry("claude", now - chrono::Duration::hours(1));
        assert_eq!(executors.prepare_due(&due, &cfg, now, horizon), Some(now));
        let later = with_expiry("claude", now + chrono::Duration::hours(6));
        assert_eq!(executors.prepare_due(&later, &cfg, now, horizon), None);
        let api_key = credential(serde_json::json!({"type": "claude", "access_token": "sk-ant-api03-fake"}));
        assert_eq!(executors.prepare_due(&api_key, &cfg, now, horizon), None);
    }

    /// Only the owning provider can use a refresh credential.
    #[test]
    fn refresh_credentials_are_provider_scoped() {
        let executors = Executors {
            claude: claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            meta: Default::default(),
            xai: Default::default(),
        };
        let has = |m: serde_json::Value| executors.has_refresh_credential(&credential(m));
        assert!(has(serde_json::json!({"type": "claude", "refresh_token": "fake"})));
        assert!(has(serde_json::json!({"type": "xai", "refreshToken": "fake"})));
        assert!(!has(serde_json::json!({"type": "claude", "refresh_token": "  "})));
        // A Sign in with ChatGPT partition needs its refresh token and client ID.
        assert!(has(
            serde_json::json!({"type": "codex", "siwc": {"refresh_token": "fake", "client_id": "c"}})
        ));
        assert!(!has(
            serde_json::json!({"type": "codex", "siwc": {"refresh_token": "fake"}})
        ));
        assert!(
            !has(serde_json::json!({"type": "claude", "siwc": {"refresh_token": "fake", "client_id": "c"}})),
            "SIWC is Codex's"
        );
        assert!(has(serde_json::json!({"type": "meta", "dca_token": "fake"})));
        assert!(
            !has(serde_json::json!({"type": "claude", "dca_token": "fake"})),
            "dca_token is Meta's"
        );
        let mut meta = credential(serde_json::json!({"type": "meta"}));
        assert!(!executors.has_refresh_credential(&meta));
        meta.attributes.insert("dca_token".into(), "fake".into());
        assert!(executors.has_refresh_credential(&meta));
    }
}
