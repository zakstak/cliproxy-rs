//! Dashboard sessions. Signing in checks the management key with the Management API's own
//! rules ([`crate::gateway::management::Management::authenticate_key_against`]:
//! availability, remote policy, secret, lockout). A success creates a random 256-bit
//! session id kept only in this process's memory, bound to the key that was checked, with
//! an idle and an absolute expiry and a per-session CSRF token. The cookie is `HttpOnly`,
//! `SameSite=Strict`, `Secure` over TLS (here or at a trusted proxy), and carries no
//! `Path`, so browsers scope it to the directory of the sign-in URL: the dashboard, under
//! whatever prefix a reverse proxy adds. Changing the management key revokes every
//! session. Neither the key nor the session id is logged, put in a URL or rendered.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, header};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::diff::Draft;

/// A session ends after this long without a request.
pub(crate) const IDLE: Duration = Duration::from_secs(30 * 60);
/// A session ends this long after sign-in, however active.
pub(crate) const ABSOLUTE: Duration = Duration::from_secs(12 * 3600);
/// Sessions kept at most; signing in past it ends the least recently used one.
const MAX_SESSIONS: usize = 64;

pub(crate) const COOKIE: &str = "cliproxy_dashboard";
pub(crate) const THEME_COOKIE: &str = "cliproxy_theme";

/// 32 random bytes as hex.
pub(crate) fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(id: &str) -> [u8; 32] {
    Sha256::digest(id.as_bytes()).into()
}

/// What sessions are bound to: the configured management secret (its stored hash).
pub(crate) fn key_fingerprint(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// A one-shot message for the next page: a success toast or a failure alert.
#[derive(Clone, Debug)]
pub(crate) struct Flash {
    pub text: String,
    pub bad: bool,
}

/// A sign-in this session started (`/oauth/auth-url`), until it is closed. Kept under a
/// random id of its own: the OAuth `state` lets anyone holding it end the sign-in
/// through the keyless callback, so it never appears in a dashboard URL, where access
/// logs would record it.
#[derive(Clone, Debug)]
pub(crate) struct Login {
    /// The server's OAuth session state.
    pub state: String,
    pub provider: String,
    /// `(file name, auth index)` of the account signed in again.
    pub target: Option<(String, String)>,
    pub url: String,
    pub user_code: String,
    pub device: bool,
    pub expires_at: i64,
    /// Credential names before the sign-in started, to find the new one.
    pub before: Vec<String>,
    pub done: Option<LoginEnd>,
}

#[derive(Clone, Debug)]
pub(crate) enum LoginEnd {
    /// The new or renewed account's key, when it could be found.
    Saved(Option<String>),
    Failed(String),
}

/// A config editor's state besides its draft text.
#[derive(Clone, Debug)]
pub(crate) enum Phase {
    Edit,
    Review,
    Conflict { latest: String, at: i64 },
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Editor {
    pub draft: Draft,
    pub phase: Phase,
    pub invalid: String,
    /// Text a stale tab sent after the draft had changed: shown back, never saved.
    pub recovered: Option<String>,
}

/// Everything a session keeps besides its secrets. Short critical sections only: never
/// held across an await.
#[derive(Default)]
pub(crate) struct SessionState {
    pub flash: Option<Flash>,
    pub editors: BTreeMap<String, Editor>,
    pub logins: HashMap<String, Login>,
    /// The client key the first-run test request succeeded with.
    pub setup_key_hash: Option<String>,
    pub setup_verified: bool,
    /// The outcome of the last batch action on Accounts, with the keys that failed.
    pub batch: Option<(String, bool, Vec<String>)>,
    /// The last update check: the latest version or why it failed.
    pub update: Option<Result<String, String>>,
    /// The proxy address Tools shows, set only through its CSRF-protected form.
    pub tools_address: Option<String>,
    /// First-run setup was shown in this session (no accounts were configured), so it
    /// stays until verified or skipped.
    pub setup_started: bool,
    /// Usage's last good period totals, kept through a passing history error.
    pub usage: Option<super::usage::UsageRead>,
}

pub(crate) struct Session {
    pub csrf: String,
    /// The fingerprint of the management key the sign-in checked. The session is valid
    /// only while the runtime's current key has the same fingerprint.
    key: [u8; 32],
    created: Instant,
    last_seen: Mutex<Instant>,
    pub state: Mutex<SessionState>,
    /// Serializes live reads, so polls of one session never overlap.
    pub watch: tokio::sync::Mutex<super::activity::Watch>,
    pub log: tokio::sync::Mutex<super::activity::LogBuffer>,
}

impl Session {
    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(crate) fn flash(&self, text: impl Into<String>, bad: bool) {
        self.state().flash = Some(Flash { text: text.into(), bad });
    }
    /// Whether `token` is this session's CSRF token, compared in constant time.
    pub(crate) fn csrf_ok(&self, token: &str) -> bool {
        !token.is_empty() && bool::from(self.csrf.as_bytes().ct_eq(token.as_bytes()))
    }
}

/// The sessions of this process. The dashboard stores no key state of its own: each
/// session carries the fingerprint of the key that authenticated it, and every check
/// compares that with the key the runtime holds now, read through `current` while the
/// sessions lock is held. Config publication (management writes, the file watcher,
/// Home, startup) is therefore the only writer of the key a session is checked
/// against, and a caller holding an older config snapshot can neither mint a session
/// under a rotated-away key nor revoke the sessions of the new one.
#[derive(Default)]
pub(crate) struct Sessions {
    by_digest: Mutex<HashMap<[u8; 32], Arc<Session>>>,
}

impl Sessions {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], Arc<Session>>> {
        self.by_digest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the sessions of another key, and expired ones. Called after each config
    /// publication; only an optimization, as [`Self::get`] compares on every request.
    pub(crate) fn prune(&self, current: impl FnOnce() -> [u8; 32]) {
        let mut map = self.map();
        let key = current();
        let now = Instant::now();
        map.retain(|_, s| s.key == key && live(s, now));
    }

    /// A new session for a key checked against a config whose secret has fingerprint
    /// `authenticated`. `None` when the runtime's key is no longer that one: a sign-in
    /// that raced a rotation gets nothing. If the rotation lands after the insertion,
    /// the session is dead on its next use, because [`Self::get`] compares again.
    pub(crate) fn create(
        &self,
        authenticated: [u8; 32],
        current: impl FnOnce() -> [u8; 32],
    ) -> Option<(String, Arc<Session>)> {
        let mut map = self.map();
        if current() != authenticated {
            return None;
        }
        let now = Instant::now();
        let id = random_token();
        let session = Arc::new(Session {
            csrf: random_token(),
            key: authenticated,
            created: now,
            last_seen: Mutex::new(now),
            state: Mutex::default(),
            watch: tokio::sync::Mutex::default(),
            log: tokio::sync::Mutex::default(),
        });
        map.retain(|_, s| live(s, now));
        if map.len() >= MAX_SESSIONS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, s)| *s.last_seen.lock().unwrap_or_else(PoisonError::into_inner))
                .map(|(k, _)| *k)
        {
            map.remove(&oldest);
        }
        map.insert(digest(&id), session.clone());
        Some((id, session))
    }

    /// The live session `id` names under the runtime's current key, touched. An
    /// expired session is removed; one of another key is refused but left for
    /// [`Self::prune`], so a reader can never delete sessions it does not own.
    pub(crate) fn get(&self, id: &str, current: impl FnOnce() -> [u8; 32]) -> Option<Arc<Session>> {
        let key = digest(id);
        let now = Instant::now();
        let mut map = self.map();
        let session = map.get(&key)?.clone();
        if !live(&session, now) {
            map.remove(&key);
            return None;
        }
        if session.key != current() {
            return None;
        }
        *session.last_seen.lock().unwrap_or_else(PoisonError::into_inner) = now;
        Some(session)
    }

    pub(crate) fn remove(&self, id: &str) {
        self.map().remove(&digest(id));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map().len()
    }
}

fn live(s: &Session, now: Instant) -> bool {
    let seen = *s.last_seen.lock().unwrap_or_else(PoisonError::into_inner);
    now.saturating_duration_since(s.created) < ABSOLUTE && now.saturating_duration_since(seen) < IDLE
}

/// The value of cookie `name` in the request, if any.
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim())
}

/// The session cookie. No `Path`: the browser scopes it to the sign-in URL's directory.
pub(crate) fn session_cookie(id: &str, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::try_from(format!("{COOKIE}={id}; HttpOnly; SameSite=Strict{secure}"))
        .expect("hex is a valid cookie value")
}

/// Removes the session cookie, under the same default scope.
pub(crate) fn expired_cookie(secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::try_from(format!(
        "{COOKIE}=; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; SameSite=Strict{secure}"
    ))
    .expect("a valid cookie")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_expire_and_follow_the_key() {
        let sessions = Sessions::default();
        let a = key_fingerprint("a");
        let (id, s) = sessions.create(a, || a).unwrap();
        assert_eq!(id.len(), 64);
        assert_eq!(s.csrf.len(), 64);
        assert!(sessions.get(&id, || a).is_some());
        assert!(s.csrf_ok(&s.csrf.clone()) && !s.csrf_ok("") && !s.csrf_ok("x"));
        *s.last_seen.lock().unwrap() = Instant::now() - IDLE - Duration::from_secs(1);
        assert!(sessions.get(&id, || a).is_none(), "idle expiry");
        let (id, _) = sessions.create(a, || a).unwrap();
        assert!(
            sessions.get(&id, || key_fingerprint("b")).is_none(),
            "a new key ends it"
        );
        sessions.prune(|| key_fingerprint("b"));
        assert_eq!(sessions.len(), 0);
    }

    /// Every interleaving of a sign-in that checked the old key, a rotation, and readers
    /// holding either snapshot: only the runtime's current key decides, and nobody but
    /// that decides it.
    #[test]
    fn stale_snapshots_neither_mint_nor_revoke_sessions() {
        let (old, new) = (key_fingerprint("old"), key_fingerprint("new"));
        let runtime = std::cell::Cell::new(old);
        let now = || runtime.get();
        let sessions = Sessions::default();
        let (before, _) = sessions.create(old, now).unwrap();
        // The rotation is published.
        runtime.set(new);
        // A sign-in that checked the old key, finishing after the rotation: refused.
        assert!(sessions.create(old, now).is_none());
        assert!(sessions.get(&before, now).is_none(), "the old key's session is dead");
        let (after, _) = sessions.create(new, now).unwrap();
        // A sign-in whose check passed under the old key and that read the old snapshot
        // again cannot slip through either: the comparison reads the runtime, not it.
        assert!(sessions.create(old, now).is_none());
        // Readers (gates, get) only compare: the new session survives any of them.
        for _ in 0..3 {
            assert!(sessions.get(&after, now).is_some());
        }
        // A rotation published after a sign-in's insertion ends that session at once.
        let (late, _) = sessions.create(new, now).unwrap();
        runtime.set(key_fingerprint("newer"));
        assert!(sessions.get(&late, now).is_none());
        assert!(sessions.get(&after, now).is_none());
        // Rotating back revives nothing that was pruned, and prune keeps current ones.
        sessions.prune(now);
        assert_eq!(sessions.len(), 0);
        let (fresh, _) = sessions.create(key_fingerprint("newer"), now).unwrap();
        sessions.prune(now);
        assert!(sessions.get(&fresh, now).is_some());
    }

    #[test]
    fn sessions_end_at_their_absolute_expiry_however_active() {
        let now = Instant::now();
        let session = |created: Instant| Session {
            csrf: random_token(),
            key: [0; 32],
            created,
            last_seen: Mutex::new(now),
            state: Mutex::default(),
            watch: tokio::sync::Mutex::default(),
            log: tokio::sync::Mutex::default(),
        };
        assert!(live(&session(now - ABSOLUTE + Duration::from_secs(60)), now));
        assert!(
            !live(&session(now - ABSOLUTE), now),
            "active, but signed in 12 hours ago"
        );
        assert!(!live(&session(now), now + IDLE), "idle for 30 minutes");
    }

    #[test]
    fn cookies_carry_the_expected_flags() {
        let c = session_cookie("abc", true);
        assert_eq!(c, "cliproxy_dashboard=abc; HttpOnly; SameSite=Strict; Secure");
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; cliproxy_dashboard=xyz"));
        assert_eq!(cookie(&h, COOKIE), Some("xyz"));
    }
}
