//! Upstream header assembly (applyClaudeHeadersWithNativeProfile and the ordered
//! HTTP/1.1 writer in helps/utls_client.go).
//!
//! Headers are built with Go `http.Header` semantics (canonical keys, Set/Add/Del)
//! so every rule ports literally, then serialized in the exact wire order: on
//! first-party Anthropic the measured Claude Code order and casing come first and
//! everything else follows net/http's order (Host, User-Agent, Content-Length, then
//! byte-sorted keys).

use crate::text::GoStr;
use http::HeaderMap;

use super::betas::{self, Requested};
use super::detect::{header, header_values};
use super::profile::{self, Profile};
use super::settings::Settings;
use super::signals;
use crate::protocol::rawjson;

/// Go `textproto.CanonicalMIMEHeaderKey`.
pub(crate) fn canonical(name: &str) -> String {
    let valid = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !valid || name.is_empty() {
        return name.to_owned();
    }
    let mut upper = true;
    name.chars()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == '-';
            out
        })
        .collect()
}

/// A Go `http.Header`: canonical key → values, insertion order irrelevant.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoHeader(Vec<(String, Vec<String>)>);

impl GoHeader {
    fn idx(&self, key: &str) -> Option<usize> {
        self.0.iter().position(|(k, _)| k == key)
    }
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let key = canonical(name);
        match self.idx(&key) {
            Some(i) => self.0[i].1 = vec![value.into()],
            None => self.0.push((key, vec![value.into()])),
        }
    }
    pub fn add(&mut self, name: &str, value: impl Into<String>) {
        let key = canonical(name);
        match self.idx(&key) {
            Some(i) => self.0[i].1.push(value.into()),
            None => self.0.push((key, vec![value.into()])),
        }
    }
    pub fn del(&mut self, name: &str) {
        let key = canonical(name);
        self.0.retain(|(k, _)| *k != key);
    }
    pub fn get(&self, name: &str) -> &str {
        self.idx(&canonical(name))
            .and_then(|i| self.0[i].1.first())
            .map(String::as_str)
            .unwrap_or_default()
    }
    /// Raw key rename after assembly (`applyClaudeWireHeaderCasing`).
    fn rename(&mut self, from: &str, to: &str) {
        if let Some(i) = self.idx(from) {
            self.0[i].0 = to.to_owned();
        }
    }
    pub fn entries(&self) -> &[(String, Vec<String>)] {
        &self.0
    }
}

/// `misc.EnsureHeader`: incoming value, else existing, else default.
fn ensure(target: &mut GoHeader, incoming: &HeaderMap, key: &str, default: &str) {
    let value = incoming
        .get(key)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim();
    if !value.is_empty() {
        target.set(key, value);
        return;
    }
    if !target.get(key).trim().is_empty() {
        return;
    }
    if !default.trim().is_empty() {
        target.set(key, default.trim());
    }
}

pub(crate) const MESSAGES_ORDER: &[&str] = &[
    "Accept",
    "Authorization",
    "Content-Type",
    "User-Agent",
    "X-Claude-Code-Session-Id",
    "X-Stainless-Arch",
    "X-Stainless-Lang",
    "X-Stainless-OS",
    "X-Stainless-Package-Version",
    "X-Stainless-Retry-Count",
    "X-Stainless-Runtime",
    "X-Stainless-Runtime-Version",
    "X-Stainless-Timeout",
    "anthropic-beta",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    // API-key credentials: where Claude Code 2.1.325 sends it (testdata/claude_code_2_1_325.json).
    "x-api-key",
    "x-app",
    "x-client-request-id",
    "Connection",
    "Host",
    "Accept-Encoding",
    "Content-Length",
];

/// Wire casing Claude Code uses where Go canonicalization differs; the order list carries
/// it to the wire ([`crate::net::RequestBuilder::header_order`]).
const WIRE_CASING: &[(&str, &str)] = &[
    ("X-Stainless-Os", "X-Stainless-OS"),
    ("Anthropic-Beta", "anthropic-beta"),
    ("Anthropic-Version", "anthropic-version"),
    ("X-Api-Key", "x-api-key"),
    ("X-App", "x-app"),
    ("X-Client-Request-Id", "x-client-request-id"),
    (
        "Anthropic-Dangerous-Direct-Browser-Access",
        "anthropic-dangerous-direct-browser-access",
    ),
];

/// Everything header assembly needs to know about the request.
pub(crate) struct Plan<'a> {
    pub api_key: &'a str,
    /// Bearer vs x-api-key (`claudeCredentialUsesOAuth`).
    pub bearer: bool,
    pub first_party: bool,
    pub count_tokens: bool,
    pub stream: bool,
    pub extra_betas: &'a [String],
    pub body: &'a str,
    pub incoming: &'a HeaderMap,
    pub confirmed: bool,
    pub helper: bool,
    /// `fp.ProfileClaudeCodeCLI || wirePolicy.Cloak`.
    pub cli_fingerprint: bool,
    pub use_oauth_betas: bool,
    pub session_id: &'a str,
    pub settings: &'a Settings,
    pub attributes: &'a std::collections::BTreeMap<String, String>,
    /// `$CPA-SESSION-ID` in custom credential headers: the explicit session only
    /// (`crate::protocol::session::cpa_session_id`), empty when there is none.
    pub cpa_session: &'a str,
    /// The stabilized device profile (`ResolveClaudeDeviceProfileRequired`), resolved
    /// by the caller when stabilization is on and the caller is confirmed Claude Code.
    pub device_profile: Option<Profile>,
    /// The key's cached session ID (`CachedSessionIDRequired`), resolved by the caller
    /// when [`needs_cached_session`] says so.
    pub cached_session_id: &'a str,
}

/// Go `applyClaudeHeaders`: a caller that is neither fingerprinted as Claude Code nor
/// confirmed keeps its own headers, and the builder returns before it reads any
/// identity state.
fn preserves_caller(cli_fingerprint: bool, confirmed: bool) -> bool {
    !cli_fingerprint && !confirmed
}

/// Whether [`build`] reads `cached_session_id`: only past the caller-preserving
/// return, and only without an explicit session. Go looks the cached ID up there, so
/// a passthrough request never touches the session cache or Home KV.
pub(crate) fn needs_cached_session(cli_fingerprint: bool, confirmed: bool, session_id: &str) -> bool {
    !preserves_caller(cli_fingerprint, confirmed) && session_id.trim().is_empty()
}

fn new_request_id() -> String {
    super::session::new_v4()
}

/// `applyClaudeHeadersWithNativeProfile`.
pub(crate) fn build(p: &Plan<'_>) -> GoHeader {
    let mut h = GoHeader::default();
    if !p.api_key.trim().is_empty() {
        if p.first_party && !p.bearer {
            h.set("x-api-key", p.api_key);
        } else {
            h.set("Authorization", format!("Bearer {}", p.api_key));
        }
    }
    h.set("Content-Type", "application/json");
    let preserve_caller = preserves_caller(p.cli_fingerprint, p.confirmed);
    let stabilize = p.settings.header_defaults.stabilize_device_profile;
    let device_profile = p.device_profile.clone();
    let incoming_betas = header_values(p.incoming, "anthropic-beta").join(",").trim().to_owned();
    let requested: Requested = betas::requested(&incoming_betas, p.extra_betas);
    let advisor = requested.contains(betas::ADVISOR_TOOL) || betas::has_advisor_tool(p.body);

    let mut base = incoming_betas.clone();
    if !preserve_caller {
        base = betas::cli(p.body, &requested, p.use_oauth_betas);
        if p.count_tokens {
            base = betas::count_tokens(p.use_oauth_betas);
            if advisor {
                base = betas::with_advisor(&base);
            }
        }
    }
    if p.confirmed && !incoming_betas.is_empty() {
        base = incoming_betas.clone();
        if advisor {
            base = betas::with_advisor(&base);
        }
        if p.use_oauth_betas && !p.helper {
            if p.count_tokens {
                base = betas::with_count_oauth(&base);
            } else {
                let sub = signals::subagent(p.incoming, p.body);
                let probe = signals::probe_or_helper(p.body);
                let sub1h = sub && signals::subagent_requests_1h(p.incoming, p.body);
                base = betas::with_oauth_credential(&base, (!sub || sub1h) && !probe);
            }
        }
    } else if preserve_caller && p.use_oauth_betas {
        base = if p.count_tokens {
            betas::with_count_oauth(&base)
        } else {
            betas::with_oauth_credential(&base, false)
        };
    }
    if preserve_caller && advisor {
        base = betas::with_advisor(&base);
    }
    if !betas::supports_effort(p.body) {
        base = betas::without(&base, betas::EFFORT);
    }
    let mut existing: std::collections::HashSet<String> = base
        .split(',')
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
        .collect();
    let mut append = |base: &mut String, beta: &str| {
        let beta = beta.trim();
        if beta.is_empty() || existing.contains(beta) {
            return;
        }
        if base.trim().is_empty() {
            *base = beta.into();
        } else {
            base.push(',');
            base.push_str(beta);
        }
        existing.insert(beta.into());
    };
    if preserve_caller {
        if rawjson::string(p.body, "speed").trim().go_eq_fold("fast") {
            append(&mut base, betas::FAST_MODE);
        }
        for beta in p.extra_betas {
            append(&mut base, beta);
        }
    } else {
        if !p.confirmed && !incoming_betas.is_empty() {
            for beta in incoming_betas.split(',') {
                let beta = beta.trim();
                if beta.is_empty() || (betas::managed(beta) && p.first_party) {
                    continue;
                }
                append(&mut base, beta);
            }
        }
        if !p.first_party {
            for beta in p.extra_betas {
                append(&mut base, beta);
            }
        }
    }
    let finalize_betas = |base: &str| -> String {
        let mut b = base.to_owned();
        if !betas::supports_effort(p.body) {
            b = betas::without(&b, betas::EFFORT);
        }
        let probe = signals::probe_or_helper(p.body);
        if probe && !p.helper {
            for x in [
                betas::SERVER_SIDE_FALLBACK,
                betas::THINKING_DISPLAY_UPDATES,
                betas::EXTENDED_CACHE_TTL,
            ] {
                b = betas::without(&b, x);
            }
        }
        if rawjson::string(p.body, "thinking.type") == "disabled" {
            b = betas::without(&b, betas::THINKING_DISPLAY_UPDATES);
        }
        if signals::subagent(p.incoming, p.body) && !signals::subagent_requests_1h(p.incoming, p.body) {
            b = betas::without(&b, betas::EXTENDED_CACHE_TTL);
        }
        if !probe && !p.count_tokens && signals::has_1h_ttl(p.body) {
            b = betas::with_extended_ttl(&b);
        }
        let model = rawjson::string(p.body, "model").trim().go_lower();
        if model.contains("haiku") && !rawjson::get(p.body, "fallbacks").exists() && !p.helper {
            b = betas::without(&b, betas::SERVER_SIDE_FALLBACK);
        }
        b
    };
    let apply_betas = |h: &mut GoHeader, b: &str| {
        if b.trim().is_empty() {
            h.del("Anthropic-Beta");
        } else {
            h.set("Anthropic-Beta", b);
        }
    };
    base = finalize_betas(&base);
    apply_betas(&mut h, &base);

    if preserve_caller {
        let (accept, encoding) = if p.stream && !p.first_party {
            ("text/event-stream", "identity")
        } else {
            ("application/json", "gzip, deflate, br, zstd")
        };
        copy_caller_fingerprint(&mut h, p.incoming, p.confirmed);
        ensure(&mut h, p.incoming, "Anthropic-Version", "2023-06-01");
        ensure(&mut h, p.incoming, "Accept", accept);
        ensure(&mut h, p.incoming, "Accept-Encoding", encoding);
        ensure(
            &mut h,
            p.incoming,
            "User-Agent",
            &format!("CLIProxyAPI/{}", crate::providers::claude::PROXY_VERSION),
        );
        apply_betas(&mut h, &base);
        if !p.session_id.trim().is_empty() {
            h.set("X-Claude-Code-Session-Id", p.session_id.trim());
        }
        custom_headers(&mut h, p);
        let restore = |h: &mut GoHeader| {
            for (name, fallback) in [("Accept", accept), ("Accept-Encoding", encoding)] {
                let incoming = p
                    .incoming
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .trim();
                h.set(name, if incoming.is_empty() { fallback } else { incoming });
            }
        };
        if p.first_party {
            apply_betas(&mut h, &base);
            restore(&mut h);
        } else if p.stream {
            restore(&mut h);
        }
        return h;
    }

    let identity = |h: &mut GoHeader, name: &str, fallback: &str| {
        if p.confirmed {
            ensure(h, p.incoming, name, fallback);
        } else {
            h.set(name, fallback);
        }
    };
    identity(&mut h, "Anthropic-Version", "2023-06-01");
    identity(&mut h, "Anthropic-Dangerous-Direct-Browser-Access", "true");
    identity(&mut h, "X-App", "cli");
    identity(&mut h, "X-Stainless-Retry-Count", "0");
    identity(&mut h, "X-Stainless-Runtime", "node");
    identity(&mut h, "X-Stainless-Lang", "js");
    if p.confirmed && header(p.incoming, "x-stainless-async") == "async" {
        h.set("X-Stainless-Async", "async");
    }
    if !p.count_tokens {
        let timeout = &p.settings.header_defaults.timeout;
        identity(
            &mut h,
            "X-Stainless-Timeout",
            if timeout.is_empty() { "600" } else { timeout },
        );
    } else if p.confirmed {
        let t = header(p.incoming, "x-stainless-timeout");
        if !t.is_empty() {
            h.set("X-Stainless-Timeout", t);
        }
    }
    if !p.session_id.trim().is_empty() {
        h.set("X-Claude-Code-Session-Id", p.session_id.trim());
    } else {
        identity(&mut h, "X-Claude-Code-Session-Id", p.cached_session_id);
    }
    for name in [
        "X-Claude-Code-Agent-Id",
        "X-Claude-Code-Parent-Agent-Id",
        "X-Claude-Remote-Container-Id",
        "X-Claude-Remote-Session-Id",
        "X-Client-App",
        "X-Anthropic-Additional-Protection",
    ] {
        let v = header(p.incoming, name);
        if !v.is_empty() {
            h.set(name, v);
        }
    }
    if p.confirmed {
        for name in [
            "X-Claude-Code-Request-Class",
            "X-Claude-Code-Agent-Type",
            "X-Claude-Code-Prev-Tool-Durations",
            "X-Claude-Code-Compaction",
            "X-Claude-Code-Context-Compacted",
        ] {
            let v = header(p.incoming, name);
            if !v.is_empty() {
                h.set(name, v);
            }
        }
    }
    if p.first_party || (p.helper && !header(p.incoming, "x-client-request-id").is_empty()) {
        identity(&mut h, "x-client-request-id", &new_request_id());
    }
    h.set("Connection", "keep-alive");
    let transport = |h: &mut GoHeader| {
        if p.helper {
            identity(h, "Accept", "application/json");
            identity(h, "Accept-Encoding", "gzip, deflate, br, zstd");
        } else if p.stream && !p.first_party {
            h.set("Accept", "text/event-stream");
            h.set("Accept-Encoding", "identity");
        } else {
            h.set("Accept", "application/json");
            h.set("Accept-Encoding", "gzip, deflate, br, zstd");
        }
    };
    transport(&mut h);
    let set_profile = |h: &mut GoHeader, d: &Profile| {
        h.set("User-Agent", &d.user_agent);
        h.set("X-Stainless-Package-Version", &d.package_version);
        h.set("X-Stainless-Runtime-Version", &d.runtime_version);
        h.set("X-Stainless-Os", &d.os);
        h.set("X-Stainless-Arch", &d.arch);
    };
    match device_profile {
        Some(d) => set_profile(&mut h, &d),
        None if stabilize => set_profile(&mut h, &Profile::default_for(p.settings)),
        None => legacy_device_headers(&mut h, p),
    }
    custom_headers(&mut h, p);
    if p.first_party {
        h.set("Anthropic-Beta", base.as_str());
        transport(&mut h);
    } else if p.stream {
        transport(&mut h);
    }
    h
}

/// `ApplyClaudeLegacyDeviceHeaders` (device-profile stabilization off, the default).
fn legacy_device_headers(h: &mut GoHeader, p: &Plan<'_>) {
    let d = Profile::default_for(p.settings);
    if p.confirmed {
        let mut ensure_valid = |name: &str, fallback: &str, valid: &dyn Fn(&str) -> bool| {
            let current = h.get(name).trim().to_owned();
            if !current.is_empty() && valid(&current) {
                return;
            }
            let incoming = p
                .incoming
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .trim();
            if !incoming.is_empty() && valid(incoming) {
                h.set(name, incoming);
            } else {
                h.set(name, fallback);
            }
        };
        let ua = p
            .incoming
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .trim();
        // A forwarded native release keeps its own well-formed SDK and runtime versions,
        // so they match its User-Agent (docs/DIFFERENCES-FROM-GO.md); otherwise Go's
        // baseline values. This path runs only without a stabilized profile.
        let own = profile::plausible_user_agent(ua, p.settings);
        ensure_valid("X-Stainless-Runtime-Version", &d.runtime_version, &|v| {
            v == d.runtime_version || (own && profile::runtime_version_ok(v))
        });
        ensure_valid("X-Stainless-Package-Version", &d.package_version, &|v| {
            v == d.package_version || (own && profile::package_version_ok(v))
        });
        ensure_valid("X-Stainless-Os", &profile::host_os(), &|_| true);
        ensure_valid("X-Stainless-Arch", &profile::host_arch(), &|_| true);
        if profile::plausible_user_agent(ua, p.settings) {
            h.set("User-Agent", ua);
            return;
        }
    }
    h.set("X-Stainless-Runtime-Version", &d.runtime_version);
    h.set("X-Stainless-Package-Version", &d.package_version);
    h.set("X-Stainless-Os", &d.os);
    h.set("X-Stainless-Arch", &d.arch);
    h.set("User-Agent", &d.user_agent);
}

/// `copyClaudeCallerFingerprintHeaders`.
fn copy_caller_fingerprint(h: &mut GoHeader, incoming: &HeaderMap, confirmed: bool) {
    for name in incoming.keys() {
        let n = name.as_str();
        let fingerprint = matches!(
            n,
            "accept"
                | "accept-encoding"
                | "user-agent"
                | "x-app"
                | "x-client-request-id"
                | "x-client-app"
                | "x-anthropic-additional-protection"
        ) || n.starts_with("anthropic-")
            || n.starts_with("x-stainless-")
            || n.starts_with("x-claude-code-")
            || n.starts_with("x-claude-remote-");
        if !fingerprint || (!confirmed && (n.starts_with("x-claude-code-") || n.starts_with("x-claude-remote-"))) {
            continue;
        }
        h.del(n);
        for value in incoming.get_all(name).iter().filter_map(|v| v.to_str().ok()) {
            h.add(n, value);
        }
    }
}

/// `util.ApplyCustomHeadersFromAttrs` through the shared `crate::protocol::headers`.
fn custom_headers(h: &mut GoHeader, p: &Plan<'_>) {
    let session = Some(p.cpa_session).filter(|s| !s.is_empty());
    for (name, value) in crate::protocol::headers::custom_headers(p.attributes, p.incoming, session) {
        h.set(&name, value);
    }
}

/// Final `(name, value)` pairs in wire order and casing, excluding Content-Length,
/// which the transport writes at the position given by `order`.
pub(crate) fn wire(mut h: GoHeader, first_party: bool, count_tokens: bool) -> (Vec<(String, String)>, Vec<String>) {
    if first_party {
        for (from, to) in WIRE_CASING {
            h.rename(from, to);
        }
    }
    // net/http: Host, User-Agent, Content-Length, then byte-sorted remaining keys.
    let mut keys: Vec<&(String, Vec<String>)> = h.entries().iter().filter(|(k, _)| k != "User-Agent").collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    let mut natural: Vec<String> = vec!["Host".into()];
    if !h.get("User-Agent").is_empty() {
        natural.push("User-Agent".into());
    }
    natural.push("Content-Length".into());
    natural.extend(keys.iter().map(|(k, _)| k.clone()));
    let order: Vec<String> = if first_party {
        let listed: Vec<&str> = MESSAGES_ORDER
            .iter()
            .copied()
            .filter(|n| !(count_tokens && *n == "X-Stainless-Timeout"))
            .collect();
        let present = |n: &str| natural.iter().any(|x| x.eq_ignore_ascii_case(n));
        let mut order: Vec<String> = listed.iter().filter(|n| present(n)).map(|n| (*n).to_owned()).collect();
        order.extend(
            natural
                .iter()
                .filter(|x| !listed.iter().any(|n| n.eq_ignore_ascii_case(x)))
                .cloned(),
        );
        order
    } else {
        natural
    };
    let mut pairs = Vec::new();
    for name in &order {
        // Host appears only when a custom header set it (Go mirrors it into req.Host).
        if name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if let Some((_, values)) = h.entries().iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
            for v in values {
                pairs.push((name.clone(), v.clone()));
            }
        }
    }
    (pairs, order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_spelling_does_not_change_http_field_identity() {
        for name in ["x-stainless-os", "anthropic-BETA", "x_y"] {
            assert_eq!(
                http::HeaderName::from_bytes(canonical(name).as_bytes()).unwrap(),
                http::HeaderName::from_bytes(name.as_bytes()).unwrap()
            );
        }
    }

    #[test]
    fn passthrough_does_not_read_cached_session_identity() {
        // Neither fingerprinted nor confirmed: the builder returns before it reads
        // the cached session, so the caller must not look it up.
        assert!(!needs_cached_session(false, false, ""));
        assert!(needs_cached_session(true, false, ""));
        assert!(needs_cached_session(false, true, " "));
        assert!(!needs_cached_session(true, true, "explicit-session"));
    }

    /// A cloaked request carries Claude Code 2.1.325's header order and identity values,
    /// in API-key and OAuth modes (testdata/claude_code_2_1_325.json). The capture went
    /// to a loopback base URL and has no x-client-request-id, and its X-Stainless-OS and
    /// -Arch describe the capture host, so those are not compared; Anthropic-Beta is
    /// pinned by the betas capture test.
    #[test]
    fn cloaked_headers_follow_claude_code_2_1_325_capture() {
        let doc = include_str!("testdata/claude_code_2_1_325.json");
        let settings = Settings::default();
        let attributes = Default::default();
        let incoming = HeaderMap::new();
        for index in [0, 6] {
            let capture = rawjson::get(doc, &format!("captures.{index}"));
            let name = capture.get("name").str().to_owned();
            let captured: Vec<(String, String)> = capture
                .get("headers")
                .array()
                .iter()
                .map(|h| (h.get("0").str().to_owned(), h.get("1").str().to_owned()))
                .collect();
            let bearer = captured.iter().any(|(k, _)| k == "Authorization");
            let body = capture.get("body");
            let h = build(&Plan {
                api_key: "fake-credential",
                bearer,
                first_party: true,
                count_tokens: false,
                stream: true,
                extra_betas: &[],
                body: body.json(),
                incoming: &incoming,
                confirmed: false,
                helper: false,
                cli_fingerprint: true,
                use_oauth_betas: bearer,
                session_id: "00000000-0000-4000-8000-000000000325",
                settings: &settings,
                attributes: &attributes,
                cpa_session: "",
                device_profile: None,
                cached_session_id: "",
            });
            let (pairs, order) = wire(h, true, false);
            let order: Vec<&str> = order
                .iter()
                .map(String::as_str)
                .filter(|n| *n != "x-client-request-id")
                .collect();
            let want: Vec<&str> = captured.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(order, want, "{name}: wire order and casing");
            for (k, v) in &captured {
                if matches!(
                    k.as_str(),
                    "Authorization"
                        | "x-api-key"
                        | "X-Stainless-OS"
                        | "X-Stainless-Arch"
                        | "anthropic-beta"
                        | "Connection"
                        | "Host"
                        | "Content-Length"
                ) {
                    continue;
                }
                let ours = pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
                assert_eq!(ours, Some(v.as_str()), "{name}: {k}");
            }
        }
    }

    /// Native Claude Code 2.1.325 with default settings: detection confirms the captured
    /// request, and its own identity headers and Anthropic-Beta list go upstream as sent,
    /// with the credential's key in place of the caller's.
    #[test]
    fn native_claude_code_2_1_325_keeps_its_headers() {
        let doc = include_str!("testdata/claude_code_2_1_325.json");
        let settings = Settings::default();
        let attributes = Default::default();
        let capture = rawjson::get(doc, "captures.0");
        let captured: Vec<(String, String)> = capture
            .get("headers")
            .array()
            .iter()
            .map(|h| (h.get("0").str().to_owned(), h.get("1").str().to_owned()))
            .collect();
        let incoming: HeaderMap = captured
            .iter()
            .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
            .collect();
        let body = capture.get("body");
        let detection = super::super::detect::detect(&incoming, body.json(), false, &settings);
        assert!(detection.confirmed && !detection.helper_profile);
        let h = build(&Plan {
            api_key: "sk-ant-api03-credential",
            bearer: false,
            first_party: true,
            count_tokens: false,
            stream: true,
            extra_betas: &[],
            body: body.json(),
            incoming: &incoming,
            confirmed: true,
            helper: false,
            cli_fingerprint: true,
            use_oauth_betas: false,
            session_id: "00000000-0000-4000-8000-000000000325",
            settings: &settings,
            attributes: &attributes,
            cpa_session: "",
            device_profile: None,
            cached_session_id: "",
        });
        let (pairs, _) = wire(h, true, false);
        let ours = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        for (k, v) in &captured {
            match k.as_str() {
                "Connection" | "Host" | "Content-Length" => {}
                "x-api-key" => assert_eq!(ours(k), Some("sk-ant-api03-credential")),
                _ => assert_eq!(ours(k), Some(v.as_str()), "{k}"),
            }
        }
    }

    #[test]
    fn unconfirmed_oauth_uses_upstream_credentials_and_isolates_caller_identity() {
        let settings = Settings::default();
        let incoming: HeaderMap = [
            ("authorization", "Bearer fixture-client-key"),
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("x-claude-code-session-id", "11111111-2222-4333-8444-555555555555"),
        ]
        .into_iter()
        .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
        .collect();
        let attributes = Default::default();
        let body = r#"{"model":"claude-sonnet-4-6","diagnostics":{"previous_message_id":null}}"#;
        let h = build(&Plan {
            api_key: "sk-ant-oat01-FAKE",
            bearer: true,
            first_party: true,
            count_tokens: false,
            stream: false,
            extra_betas: &[],
            body,
            incoming: &incoming,
            confirmed: false,
            helper: false,
            cli_fingerprint: true,
            use_oauth_betas: true,
            session_id: "dd01238e-cdb5-5572-8f27-a28d98fe9075",
            settings: &settings,
            attributes: &attributes,
            cpa_session: "",
            device_profile: None,
            cached_session_id: "",
        });
        let (pairs, _) = wire(h, true, false);
        let headers: HeaderMap = pairs
            .iter()
            .map(|(name, value)| {
                (
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    http::HeaderValue::from_str(value).unwrap(),
                )
            })
            .collect();
        assert_eq!(headers["authorization"], "Bearer sk-ant-oat01-FAKE");
        assert!(!headers.contains_key("x-api-key"));
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(
            headers["x-claude-code-session-id"],
            "dd01238e-cdb5-5572-8f27-a28d98fe9075"
        );
        assert_eq!(headers["user-agent"], super::super::profile::BASELINE.user_agent);
        assert!(uuid::Uuid::parse_str(headers["x-client-request-id"].to_str().unwrap()).is_ok());
        assert!(pairs.iter().all(|(_, value)| !value.contains("fixture-client-key")));
        assert!(
            pairs
                .iter()
                .all(|(_, value)| !value.contains("11111111-2222-4333-8444-555555555555"))
        );
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    /// The upstream `User-Agent` and Stainless versions for a confirmed caller sending
    /// `user_agent` with its own SDK and runtime versions.
    fn sent(user_agent: &str) -> (String, String, String) {
        let settings = Settings::default();
        let incoming: HeaderMap = [
            ("user-agent", user_agent),
            ("x-stainless-package-version", "0.120.4"),
            ("x-stainless-runtime-version", "v27.0.1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
        .collect();
        let attributes = Default::default();
        let h = build(&Plan {
            api_key: "sk-ant-oat01-FAKE",
            bearer: true,
            first_party: true,
            count_tokens: false,
            stream: false,
            extra_betas: &[],
            body: r#"{"model":"claude-sonnet-4-6"}"#,
            incoming: &incoming,
            confirmed: true,
            helper: false,
            cli_fingerprint: true,
            use_oauth_betas: true,
            session_id: "dd01238e-cdb5-5572-8f27-a28d98fe9075",
            settings: &settings,
            attributes: &attributes,
            cpa_session: "",
            device_profile: None,
            cached_session_id: "",
        });
        let (pairs, _) = wire(h, true, false);
        let get = |n: &str| pairs.iter().find(|(k, _)| k == n).unwrap().1.clone();
        (
            get("User-Agent"),
            get("X-Stainless-Package-Version"),
            get("X-Stainless-Runtime-Version"),
        )
    }

    #[test]
    fn newer_native_releases_keep_their_own_versions() {
        // A newer minor release is forwarded with its own SDK and runtime versions.
        assert_eq!(
            sent("claude-cli/2.2.3 (external, cli)"),
            (
                "claude-cli/2.2.3 (external, cli)".into(),
                "0.120.4".into(),
                "v27.0.1".into()
            )
        );
        // So does a release between the floor and the baseline: it is not cloaked as
        // the newer baseline.
        assert_eq!(
            sent("claude-cli/2.1.280 (external, cli)"),
            (
                "claude-cli/2.1.280 (external, cli)".into(),
                "0.120.4".into(),
                "v27.0.1".into()
            )
        );
        // So does the baseline release itself, for example on another Node (Go pins the
        // baseline values).
        assert_eq!(
            sent("claude-cli/2.1.325 (external, cli)"),
            (
                "claude-cli/2.1.325 (external, cli)".into(),
                "0.120.4".into(),
                "v27.0.1".into()
            )
        );
        // Another major, or a release below the floor, gets the whole baseline identity.
        for refused in ["claude-cli/3.0.0 (external, cli)", "claude-cli/2.1.220 (external, cli)"] {
            assert_eq!(
                sent(refused),
                (
                    "claude-cli/2.1.325 (external, cli)".into(),
                    "0.128.0".into(),
                    "v26.12.1".into()
                ),
                "{refused}"
            );
        }
    }

    /// The cloaked Messages request goes out with Claude Code 2.1.325's header names as
    /// spelled in its capture, mixed case included (`anthropic-beta` next to
    /// `X-Stainless-OS`), in the capture's order, on the raw HTTP/1.1 wire.
    #[tokio::test]
    async fn cloaked_headers_reach_the_wire_in_claude_code_spelling_and_order() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let doc = include_str!("testdata/claude_code_2_1_325.json");
        let settings = Settings::default();
        let attributes = Default::default();
        let incoming = HeaderMap::new();
        let capture = rawjson::get(doc, "captures.0");
        let captured: Vec<String> = capture
            .get("headers")
            .array()
            .iter()
            .map(|h| h.get("0").str().to_owned())
            .collect();
        let bearer = captured.iter().any(|k| k == "Authorization");
        let body = capture.get("body");
        let h = build(&Plan {
            api_key: "fake-credential",
            bearer,
            first_party: true,
            count_tokens: false,
            stream: true,
            extra_betas: &[],
            body: body.json(),
            incoming: &incoming,
            confirmed: false,
            helper: false,
            cli_fingerprint: true,
            use_oauth_betas: bearer,
            session_id: "00000000-0000-4000-8000-000000000325",
            settings: &settings,
            attributes: &attributes,
            cpa_session: "",
            device_profile: None,
            cached_session_id: "",
        });
        let (pairs, order) = wire(h, true, false);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut io = tokio::io::BufReader::new(tcp);
            let mut names = Vec::new();
            let mut length = 0;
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
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            names
        });
        let mut headers = crate::providers::proxy::GoHeaders::new();
        for (name, value) in &pairs {
            headers.add_raw(name, value.as_str());
        }
        let client = crate::net::Client::new();
        let route = |_: &url::Url| {
            Ok(crate::providers::proxy::Route {
                client: client.clone(),
                order: Some(order.clone()),
            })
        };
        let body = body.json().to_owned();
        crate::providers::proxy::send_routed(
            &route,
            &format!("http://{addr}/v1/messages?beta=true"),
            headers,
            bytes::Bytes::from(body),
            None,
            None,
        )
        .await
        .unwrap();
        let on_wire = server.await.unwrap();
        // Every listed name present on this request, in the listed order and spelling.
        let sent: Vec<&str> = order
            .iter()
            .map(String::as_str)
            .filter(|n| matches!(*n, "Host" | "Content-Length") || pairs.iter().any(|(k, _)| k == n))
            .collect();
        assert_eq!(on_wire, sent);
        // And that is the capture's spelling and order, for the names both carry.
        let common: Vec<&String> = captured.iter().filter(|n| on_wire.contains(n)).collect();
        let ours: Vec<&String> = on_wire.iter().filter(|n| captured.contains(n)).collect();
        assert_eq!(ours, common);
        for spelling in [
            "anthropic-beta",
            "anthropic-version",
            "X-Stainless-OS",
            "x-app",
            "User-Agent",
        ] {
            assert!(on_wire.iter().any(|n| n == spelling), "{spelling}: {on_wire:?}");
        }
    }
}
