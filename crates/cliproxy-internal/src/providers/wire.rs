//! Ordered HTTP/1 headers for Claude OAuth acquisition (auth/claude/utls_transport.go),
//! written in title case like every HTTP/1.1 header name ([`crate::net`]).
//! The Messages/count_tokens order lives in claude/headers.rs.

pub(crate) const OAUTH_TOKEN: &[&str] = &[
    "Accept",
    "Content-Type",
    "User-Agent",
    "Content-Length",
    "Accept-Encoding",
    "Host",
    "Connection",
];
pub(crate) const OAUTH_INSPECT: &[&str] = &[
    "Accept",
    "Content-Type",
    "Authorization",
    "Cache-Control",
    "User-Agent",
    "Accept-Encoding",
    "Host",
    "Connection",
];
