//! `DELETE /v8/management/routing/session-affinity` (#254, Go CLIProxyAPI 73bd198b): an
//! operator releases the affinity bindings of one explicit session, or every binding of
//! one credential, without changing the routing policy or restarting. Requests in flight
//! keep their credential and cannot bind what was released again; the next request picks
//! by the routing strategy and binds as usual. Home mode does not mount this router.

use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use super::Management;
use super::auth_files::{Query, fail, file_name, lookup, reply};
use crate::config::credentials;
use crate::credential::Credential;
use crate::runtime::scheduler::Release;

/// What to release: one session, or one credential by `auth_index` and/or `name`.
enum Target {
    Session(String),
    Credential { auth_index: String, name: String },
}

/// Go's parameter rules: a parameter counts when present, even empty.
fn target(q: &Query) -> Result<Target, &'static str> {
    let session = q.get("session_id");
    let (auth_index, name) = (q.get("auth_index"), q.get("name"));
    match (session, auth_index.is_some() || name.is_some()) {
        (Some(_), true) => Err("specify either session_id or credential (auth_index/name), not both"),
        (None, false) => Err("session_id, auth_index, or name is required"),
        (Some(raw), false) => match crate::protocol::session::normalize_explicit_id(raw) {
            session if session.is_empty() => Err("invalid session_id"),
            session => Ok(Target::Session(session)),
        },
        (None, true) => {
            let auth_index = auth_index.unwrap_or_default().trim().to_owned();
            let name = name.unwrap_or_default().trim().to_owned();
            if auth_index.is_empty() && name.is_empty() {
                Err("auth_index or name must not be empty")
            } else {
                Ok(Target::Credential { auth_index, name })
            }
        }
    }
}

/// Go `lookupAuth`: by `auth_index` (and, when given, a `name` that is its ID or file
/// name), else by ID and then file name.
fn credential(state: &Management, auth_index: &str, name: &str) -> Option<Arc<Credential>> {
    if auth_index.is_empty() {
        return lookup(state, name, "");
    }
    state.rt.store().snapshot().into_iter().find(|c| {
        credentials::auth_index(c) == auth_index
            && (name.is_empty() || c.id.trim() == name || file_name(c).as_deref() == Some(name))
    })
}

fn released(key: &'static str, value: String, release: Release, active: bool) -> Response {
    reply(
        StatusCode::OK,
        [
            ("status", Value::from("ok")),
            (key, Value::from(value)),
            ("removed", Value::from(release.cache + release.lcp)),
            ("cache_removed", Value::from(release.cache)),
            ("lcp_removed", Value::from(release.lcp)),
            ("active", Value::from(active)),
        ],
    )
}

pub(crate) async fn release(State(state): State<Arc<Management>>, RawQuery(raw): RawQuery) -> Response {
    let target = match target(&Query::parse(raw)) {
        Ok(target) => target,
        Err(message) => return fail(StatusCode::BAD_REQUEST, message),
    };
    // With affinity off nothing is bound; a credential is still looked up (Go).
    let active = state.rt.policy().session_affinity;
    let store = state.rt.store();
    match target {
        Target::Session(session) => {
            let release = if active {
                store.release_session_affinity(&session)
            } else {
                Release::default()
            };
            tracing::info!(
                removed = release.cache,
                "management released the session affinity of one session"
            );
            released("session_id", session, release, active)
        }
        Target::Credential { auth_index, name } => {
            let Some(c) = credential(&state, &auth_index, &name) else {
                return fail(StatusCode::NOT_FOUND, "auth not found");
            };
            let index = credentials::auth_index(&c);
            let release = if active {
                // The credential may have been replaced since the lookup.
                match store.release_credential_affinity(&c.id, &index) {
                    Some(release) => release,
                    None => return fail(StatusCode::NOT_FOUND, "auth not found"),
                }
            } else {
                Release::default()
            };
            tracing::info!(
                auth_index = %index,
                removed = release.cache + release.lcp,
                "management released the session affinity of one credential"
            );
            released("auth_index", index, release, active)
        }
    }
}
