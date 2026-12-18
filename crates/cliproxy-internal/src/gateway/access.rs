//! Client-key auth, matching CLIProxyAPI's config access provider
//! (internal/access/config_access/provider.go, sdk/access/manager.go).
//!
//! Candidates, in order: `Authorization` (bearer token or the raw value), `X-Goog-Api-Key`,
//! `X-Api-Key`, then the first `key` and `auth_token` query values. Comparison is on raw
//! bytes, like Go strings. With no keys configured the provider is unregistered. Go is
//! then open to everyone; cliproxy-rs serves local clients only unless
//! `access.allow-open-access` is set or Home checks each request ([`local_only`],
//! [`refuse_nonlocal`], docs/DIFFERENCES-FROM-GO.md "Keyless proxy").

use crate::protocol::json_output::Object;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use crate::execution::Caller;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Uri, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::runtime::Runtime;

/// The access provider identifier Go reports for a configured client key.
pub(crate) const CONFIG_PROVIDER: &str = "config-inline";

/// Why [`check`] refused a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denied {
    /// Go's 401: a missing or wrong client key.
    Key(&'static str),
    /// 403: no client keys, and the keyless local-only mode refuses this client.
    NotLocal(&'static str),
}

impl Denied {
    pub(crate) fn status(self) -> u16 {
        match self {
            Self::Key(_) => 401,
            Self::NotLocal(_) => 403,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Key(message) | Self::NotLocal(message) => message,
        }
    }
}

/// Go `sdkaccess.Manager.Authenticate` with the config access provider, the only one:
/// `Ok(None)` when no client keys are configured (Go's manager returns no result and
/// sets nothing), else the accepted caller or Go's 401 message. Without client keys,
/// the keyless local-only mode refuses what `nonlocal` names ([`refuse_request`]). One
/// config snapshot decides both, so a reload cannot pair one config's keys with
/// another's local-only rule.
pub(crate) fn check(
    rt: &Runtime,
    headers: &HeaderMap,
    query: &str,
    nonlocal: impl FnOnce() -> Option<&'static str>,
) -> Result<Option<Caller>, Denied> {
    let config = rt.config();
    if config.api_keys.is_empty() {
        return match local_only(rt, &config).then(nonlocal).flatten() {
            Some(message) => Err(Denied::NotLocal(message)),
            None => Ok(None),
        };
    }
    authenticate(&config.api_keys, headers, query)
        .map(|caller| {
            Some(Caller {
                provider: CONFIG_PROVIDER.to_owned(),
                ..caller
            })
        })
        .map_err(Denied::Key)
}

/// Go `AuthMiddleware` over the configured client keys. Request capture reads the body
/// of an admitted request only ([`crate::gateway::request_logging::authenticated_body`]).
/// Without client keys, a request [`refuse_request`] names is refused with 403.
pub async fn require_client_key(State(rt): State<Arc<Runtime>>, mut req: Request, next: Next) -> Response {
    let query = req.uri().query().unwrap_or_default();
    let caller = match check(&rt, req.headers(), query, || refuse_request(&req)) {
        Ok(Some(caller)) => caller,
        Ok(None) => Caller {
            principal: String::new(),
            source: "",
            provider: String::new(),
        },
        // gin `AbortWithStatusJSON(status, gin.H{"error": msg})`.
        Err(denied) => {
            let body = Object::new().str("error", denied.message()).finish_string();
            return crate::gateway::respond::gin_json(denied.status(), body);
        }
    };
    req.extensions_mut().insert(caller);
    if req.method() == axum::http::Method::POST
        && let Some(busy) = super::overload::check(&rt.config())
    {
        let anthropic = matches!(req.uri().path(), "/v1/messages" | "/v1/messages/count_tokens");
        super::request_logging::skip_unadmitted(&req);
        return busy.http(anthropic);
    }
    match crate::gateway::request_logging::authenticated_body(req).await {
        Ok(req) => next.run(req).await,
        Err(response) => *response,
    }
}

/// Headers a reverse proxy or tunnel adds. A loopback peer that sends one is relaying
/// another machine's request.
const FORWARDING: [&str; 4] = ["forwarded", "x-forwarded-for", "x-real-ip", "cf-connecting-ip"];

const FROM_ANOTHER_MACHINE: &str = "no client keys are configured, so only clients on this machine may use the proxy";
const ADDRESSED_ELSEWHERE: &str =
    "no client keys are configured, so only requests addressed to localhost or a loopback address are served";
const FROM_A_WEBSITE: &str = "no client keys are configured, so requests from other websites are refused";

/// The keyless local-only mode under `cfg`: no client keys, no
/// `access.allow-open-access`, and not Home mode, where Home checks every request's key
/// (its config never carries `access.api-keys`).
pub(crate) fn local_only(rt: &Runtime, cfg: &crate::config::Config) -> bool {
    cfg.api_keys.is_empty() && !cfg.allow_open_access() && rt.remote_dispatch().is_none()
}

/// [`refuse_nonlocal`] for a request as the listener delivered it.
pub(crate) fn refuse_request(req: &Request) -> Option<&'static str> {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    refuse_nonlocal(peer, req.headers(), req.uri())
}

/// Why a keyless local-only proxy refuses a request, if it does: the peer is not a
/// loopback address or relays another one through forwarding headers, the request is
/// addressed to a name other than localhost (a page on a domain that resolves to
/// 127.0.0.1), or a browser sent it from another site.
pub(crate) fn refuse_nonlocal(peer: Option<SocketAddr>, headers: &HeaderMap, uri: &Uri) -> Option<&'static str> {
    // ponytail: the listener records every peer; only in-process callers (tests and the
    // TUI's direct calls) have none and count as local. Fail closed here once every
    // in-process router sets a peer.
    if !peer.is_none_or(|p| loopback(p.ip())) || FORWARDING.iter().any(|h| headers.contains_key(*h)) {
        return Some(FROM_ANOTHER_MACHINE);
    }
    // The name the request is addressed to: `Host`, or the HTTP/2 authority. A request
    // with neither (HTTP/1.0) carries no name a browser could have resolved.
    let name = match headers.get(header::HOST) {
        Some(value) => Some(value.to_str().ok()),
        None => uri.authority().map(|a| Some(a.as_str())),
    };
    if let Some(name) = name
        && !name
            .and_then(split_authority)
            .is_some_and(|(host, _)| loopback_host(host))
    {
        return Some(ADDRESSED_ELSEWHERE);
    }
    let foreign = headers
        .get(header::ORIGIN)
        .is_some_and(|o| !loopback_origin(o.as_bytes()));
    (cross_site(headers) || foreign).then_some(FROM_A_WEBSITE)
}

/// 127.0.0.0/8, `::1` and IPv4-mapped loopback (a dual-stack listener's IPv4 peers).
fn loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// A browser marks a request from another site: `Sec-Fetch-Site` `cross-site`, or
/// `same-site` (another port or subdomain of the same site). Fetch Metadata values are
/// lower-case tokens; other case is compared as ASCII.
pub(crate) fn cross_site(headers: &HeaderMap) -> bool {
    headers.get("sec-fetch-site").is_some_and(|v| {
        let v = v.as_bytes();
        v.eq_ignore_ascii_case(b"cross-site") || v.eq_ignore_ascii_case(b"same-site")
    })
}

/// An `Origin` of http(s) on `localhost`, a `.localhost` name or a loopback address.
pub(crate) fn loopback_origin(origin: &[u8]) -> bool {
    origin_authority(origin).is_some_and(|(_, host, _)| loopback_host(host))
}

/// `localhost`, a `.localhost` name (RFC 6761 reserves both for loopback) or a loopback
/// IP literal (IPv6 in brackets), decided without a DNS lookup. Host names are ASCII
/// protocol tokens here, so the comparison is ASCII case-insensitive.
fn loopback_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    let ip = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<Ipv6Addr>().map(IpAddr::V6).ok(),
        None => host.parse::<Ipv4Addr>().map(IpAddr::V4).ok(),
    };
    ip.is_some_and(loopback)
}

/// Whether an `Origin` names the request's own host: its `Host` (or HTTP/2 authority),
/// or the first `X-Forwarded-Host` a reverse proxy set, with the scheme's default port
/// filled in. A browser cannot add `X-Forwarded-Host` to a cross-site request without a
/// preflight, which management routes never grant.
pub(crate) fn same_origin(origin: &[u8], headers: &HeaderMap, uri: &Uri) -> bool {
    let Some((https, host, port)) = origin_authority(origin) else {
        return false;
    };
    let forwarded = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim);
    let own = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()));
    let default = if https { 443 } else { 80 };
    [own, forwarded].into_iter().flatten().any(|authority| {
        split_authority(authority)
            .is_some_and(|(h, p)| h.eq_ignore_ascii_case(host) && p.unwrap_or(default) == port.unwrap_or(default))
    })
}

/// `scheme://host[:port]` with an http or https scheme: (https, host, port). Anything
/// else, `null` included, is `None`.
fn origin_authority(origin: &[u8]) -> Option<(bool, &str, Option<u16>)> {
    let origin = std::str::from_utf8(origin).ok()?;
    let (https, rest) = match origin.split_once("://")? {
        (scheme, rest) if scheme.eq_ignore_ascii_case("http") => (false, rest),
        (scheme, rest) if scheme.eq_ignore_ascii_case("https") => (true, rest),
        _ => return None,
    };
    let (host, port) = split_authority(rest)?;
    Some((https, host, port))
}

/// `host[:port]`, with an IPv6 host kept in its brackets. Paths, queries, fragments and
/// user info are refused.
fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty() || authority.contains(['/', '@', '?', '#']) {
        return None;
    }
    let (host, port) = match authority.rfind(':') {
        Some(i) if !authority[i..].contains(']') => (&authority[..i], Some(authority[i + 1..].parse().ok()?)),
        _ => (authority, None),
    };
    (!host.is_empty()).then_some((host, port))
}

pub(crate) fn authenticate(keys: &[String], headers: &HeaderMap, query: &str) -> Result<Caller, &'static str> {
    if keys.is_empty() {
        return Ok(Caller {
            principal: String::new(),
            source: "",
            provider: String::new(),
        });
    }
    let header = |name: &str| headers.get(name).map(|v| v.as_bytes()).unwrap_or_default();
    let authorization = header("authorization");
    let query_key = query_get(query, "key").unwrap_or_default();
    let query_token = query_get(query, "auth_token").unwrap_or_default();
    let bearer = bearer(authorization);
    let candidates: [(&[u8], &'static str); 5] = [
        (bearer, "authorization"),
        (header("x-goog-api-key"), "x-goog-api-key"),
        (header("x-api-key"), "x-api-key"),
        (&query_key, "query-key"),
        (&query_token, "query-auth-token"),
    ];
    // "Missing" is judged on the raw values, so `Authorization: Bearer ` is invalid, not missing.
    if authorization.is_empty() && candidates[1..].iter().all(|(v, _)| v.is_empty()) {
        return Err("Missing API key");
    }
    candidates
        .into_iter()
        .filter(|(value, _)| !value.is_empty())
        .find_map(|(value, source)| {
            keys.iter().find(|k| k.as_bytes() == value).map(|k| Caller {
                principal: k.clone(),
                source,
                provider: String::new(),
            })
        })
        .ok_or("Invalid API key")
}

/// Go's extractBearerToken: "Bearer x" yields "x"; anything else is used verbatim.
fn bearer(header: &[u8]) -> &[u8] {
    match header.iter().position(|&b| b == b' ') {
        Some(i) if header[..i].eq_ignore_ascii_case(b"bearer") => header[i + 1..].trim_ascii(),
        _ => header,
    }
}

/// `url.ParseQuery(q).Get(name)`: the first value whose decoded name matches. Pairs with
/// a `;` or a malformed escape in the name or value are skipped, as Go does.
pub(crate) fn query_get(query: &str, name: &str) -> Option<Vec<u8>> {
    query_values(query, &[name]).next()
}

/// Every value whose decoded name is one of `names`, in query order, skipping the pairs
/// [`query_get`] skips.
pub(crate) fn query_values<'a>(query: &'a str, names: &'a [&'a str]) -> impl Iterator<Item = Vec<u8>> + 'a {
    query
        .split('&')
        .filter(|p| !p.is_empty() && !p.contains(';'))
        .filter_map(move |pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let (k, v) = (unescape(k)?, unescape(v)?);
            names.iter().any(|name| k == name.as_bytes()).then_some(v)
        })
}

/// The error `url.ParseQuery(query)` returns, if any: a `;` in any pair outranks the
/// first malformed escape, and more than 10,000 pairs fail before parsing.
pub(crate) fn query_error(query: &[u8]) -> Option<String> {
    if query.iter().filter(|&&b| b == b'&').count() >= 10_000 {
        return Some("number of URL query parameters exceeded limit".into());
    }
    let mut err = None;
    for pair in query.split(|&b| b == b'&') {
        if pair.contains(&b';') {
            return Some("invalid semicolon separator in query".into());
        }
        if err.is_none() {
            let (key, value) = match pair.iter().position(|&b| b == b'=') {
                Some(i) => (&pair[..i], &pair[i + 1..]),
                None => (pair, &[][..]),
            };
            err = escape_error(key).or_else(|| escape_error(value));
        }
    }
    err
}

/// Go's `url.EscapeError` for the first `%` without two hex digits: up to three bytes
/// from it, quoted.
fn escape_error(s: &[u8]) -> Option<String> {
    let hex = |i: usize| s.get(i + 1..i + 3).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit));
    let i = (0..s.len()).find(|&i| s[i] == b'%' && !hex(i))?;
    let end = s.len().min(i + 3);
    Some(format!("invalid URL escape {}", crate::text::quote(&s[i..end])))
}

/// Go's QueryUnescape: `+` is a space, `%XX` must be two hex digits, any bytes allowed.
pub(crate) fn unescape(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
                out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with(keys: &[&str], query: &str, headers: &[(&'static str, &str)]) -> Result<Caller, &'static str> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.insert(*k, v.parse().unwrap());
        }
        let keys: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
        authenticate(&keys, &map, query)
    }

    fn auth(query: &str, headers: &[(&'static str, &str)]) -> Result<Caller, &'static str> {
        auth_with(&["good"], query, headers)
    }

    #[test]
    // Product policy: Query credentials preserve raw bytes, first-value precedence and existing authentication sources; malformed pairs never become a valid key.
    fn query_credentials_decode_form_bytes_and_keep_first_value() {
        let get = |q, n| query_get(q, n).map(|v| String::from_utf8(v).unwrap());
        assert_eq!(
            get("key=wrong&key=good", "key").as_deref(),
            Some("wrong"),
            "first value wins"
        );
        assert_eq!(get("%6bey=good", "key").as_deref(), Some("good"), "names are decoded");
        assert_eq!(
            get("key=%zz&key=good", "key").as_deref(),
            Some("good"),
            "malformed pair skipped"
        );
        assert_eq!(
            get("key=a;b&key=good", "key").as_deref(),
            Some("good"),
            "semicolon pair skipped"
        );
        assert_eq!(get("key=a+b%2Bc", "key").as_deref(), Some("a b+c"));
        assert_eq!(get("key", "key").as_deref(), Some(""));
        assert_eq!(
            query_get("key=%FF&key=good", "key"),
            Some(vec![0xFF]),
            "invalid UTF-8 still wins first"
        );
    }

    #[test]
    // Product policy: Query credentials preserve raw bytes, first-value precedence and existing authentication sources; malformed pairs never become a valid key.
    fn authentication_sources_distinguish_missing_and_invalid_credentials() {
        assert_eq!(auth("key=wrong&key=good", &[]), Err("Invalid API key"));
        assert_eq!(auth("key=%FF&key=good", &[]), Err("Invalid API key"));
        assert_eq!(auth("%6bey=good", &[]).unwrap().source, "query-key");
        assert_eq!(auth("", &[]), Err("Missing API key"));
        assert_eq!(auth("", &[("authorization", "Bearer ")]), Err("Invalid API key"));
        assert_eq!(auth("", &[("authorization", "good")]).unwrap().source, "authorization");
        let caller = auth("", &[("x-api-key", "nope"), ("x-goog-api-key", "good")]).unwrap();
        assert_eq!((caller.principal.as_str(), caller.source), ("good", "x-goog-api-key"));
        assert_eq!(auth_with(&[], "", &[]).unwrap().principal, "", "no keys means open");
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(*k, v.parse().unwrap());
        }
        map
    }

    #[test]
    fn loopback_names_are_decided_without_dns() {
        for host in [
            "localhost",
            "LocalHost",
            "localhost.",
            "app.localhost",
            "127.0.0.1",
            "127.9.9.9",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(loopback_host(host), "{host}");
        }
        for host in [
            "localhost.example",
            "127.0.0.1.nip.io",
            "0.0.0.0",
            "10.0.0.1",
            "[::]",
            "::1",
            "[2001:db8::1]",
            "",
        ] {
            assert!(!loopback_host(host), "{host}");
        }
    }

    #[test]
    fn authorities_and_origins_parse_strictly() {
        assert_eq!(split_authority("localhost:8317"), Some(("localhost", Some(8317))));
        assert_eq!(split_authority("[::1]:8317"), Some(("[::1]", Some(8317))));
        assert_eq!(split_authority("[::1]"), Some(("[::1]", None)));
        for bad in ["", ":80", "a:b", "a:99999", "u@localhost", "localhost/x", "localhost?x"] {
            assert_eq!(split_authority(bad), None, "{bad}");
        }
        assert!(loopback_origin(b"http://localhost:5173"));
        assert!(loopback_origin(b"HTTPS://127.0.0.1"));
        for bad in [
            &b"null"[..],
            b"app://localhost",
            b"http://evil.example",
            b"localhost",
            b"\xff",
        ] {
            assert!(!loopback_origin(bad), "{bad:?}");
        }
    }

    #[test]
    fn same_origin_compares_host_and_default_ports() {
        let uri = Uri::default();
        let own = headers(&[("host", "proxy.example")]);
        assert!(same_origin(b"http://proxy.example", &own, &uri));
        assert!(same_origin(b"http://PROXY.example:80", &own, &uri));
        // A Host without a port takes the Origin scheme's default.
        assert!(same_origin(b"https://proxy.example", &own, &uri));
        let plain = headers(&[("host", "proxy.example:80")]);
        assert!(!same_origin(b"https://proxy.example", &plain, &uri), "443 is not 80");
        assert!(!same_origin(b"http://proxy.example:8080", &own, &uri));
        assert!(!same_origin(b"null", &own, &uri));
        let forwarded = headers(&[("host", "127.0.0.1:8317"), ("x-forwarded-host", "dash.example, other")]);
        assert!(same_origin(b"https://dash.example", &forwarded, &uri));
        assert!(
            !same_origin(b"https://other", &forwarded, &uri),
            "first X-Forwarded-Host only"
        );
        let h2 = Uri::from_static("https://dash.example:8443/v8/management");
        assert!(same_origin(b"https://dash.example:8443", &HeaderMap::new(), &h2));
    }

    #[test]
    fn nonlocal_requests_name_their_reason() {
        let uri = Uri::default();
        let peer = |s: &str| Some(s.parse::<SocketAddr>().unwrap());
        let local = headers(&[("host", "localhost:8317")]);
        assert_eq!(refuse_nonlocal(peer("127.0.0.1:1"), &local, &uri), None);
        assert_eq!(refuse_nonlocal(None, &local, &uri), None, "in-process callers");
        assert_eq!(
            refuse_nonlocal(peer("[::1]:1"), &HeaderMap::new(), &uri),
            None,
            "HTTP/1.0"
        );
        assert_eq!(
            refuse_nonlocal(peer("192.0.2.1:1"), &local, &uri),
            Some(FROM_ANOTHER_MACHINE)
        );
        let relayed = headers(&[("host", "localhost"), ("x-real-ip", "192.0.2.1")]);
        assert_eq!(
            refuse_nonlocal(peer("127.0.0.1:1"), &relayed, &uri),
            Some(FROM_ANOTHER_MACHINE)
        );
        let named = headers(&[("host", "rebound.example")]);
        assert_eq!(
            refuse_nonlocal(peer("127.0.0.1:1"), &named, &uri),
            Some(ADDRESSED_ELSEWHERE)
        );
        let h2 = Uri::from_static("http://rebound.example/v1/models");
        assert_eq!(
            refuse_nonlocal(peer("127.0.0.1:1"), &HeaderMap::new(), &h2),
            Some(ADDRESSED_ELSEWHERE)
        );
        for site in [
            headers(&[("host", "localhost"), ("origin", "https://evil.example")]),
            headers(&[("host", "localhost"), ("sec-fetch-site", "Cross-Site")]),
            headers(&[("host", "localhost"), ("sec-fetch-site", "same-site")]),
        ] {
            assert_eq!(refuse_nonlocal(peer("127.0.0.1:1"), &site, &uri), Some(FROM_A_WEBSITE));
        }
        let own = headers(&[
            ("host", "localhost"),
            ("origin", "http://localhost"),
            ("sec-fetch-site", "same-origin"),
        ]);
        assert_eq!(refuse_nonlocal(peer("127.0.0.1:1"), &own, &uri), None);
    }

    #[test]
    fn replacement_char_key_does_not_match_raw_ff() {
        assert_eq!(auth_with(&["a\u{FFFD}"], "key=a%FF", &[]), Err("Invalid API key"));
        assert_eq!(
            auth_with(&["a\u{FFFD}"], "key=a%EF%BF%BD", &[]).unwrap().principal,
            "a\u{FFFD}"
        );
    }
}
