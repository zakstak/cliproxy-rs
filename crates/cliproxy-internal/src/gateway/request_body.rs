//! Client request bodies with a `Content-Encoding` (Go `handlers.ReadRequestBody`,
//! sdk/api/handlers/request_body.go). Every JSON route that reads a whole body decodes
//! it here before reading any field: Claude Messages and count_tokens, the OpenAI
//! routes and the JSON media routes.
use std::io::Read;

use axum::body::Bytes;
use axum::http::{HeaderMap, header};
use axum::response::Response;

use crate::gateway::respond;

/// [`decode`], with a failure rendered as the `Invalid request: ...` error both the
/// OpenAI and the Claude routes answer.
pub(crate) fn read(headers: &mut HeaderMap, raw: Bytes, limit: Option<u64>) -> Result<Bytes, Box<Response>> {
    decode(headers, raw, limit).map_err(|(status, reason)| {
        Box::new(respond::error_detail(
            status,
            &format!("Invalid request: {reason}"),
            "invalid_request_error",
        ))
    })
}

/// Undoes `Content-Encoding` (`zstd`, `gzip` or `x-gzip`, listed in the order applied,
/// so decoded last first; `identity` is a no-op). Repeated fields form one list, in field
/// order. A body that fails to decode but is
/// valid JSON is used as sent; otherwise the route answers 400. A decoded body over
/// `limit` (`server.max-request-body-bytes`) answers 413 instead. On success the body is
/// plain, so `Content-Encoding` is removed from `headers`: nothing downstream decodes it
/// again or forwards it with the decoded bytes.
// ponytail: decode errors carry the zstd and flate2 crates' reasons, not
// klauspost/compress's or Go's, and the decoded size is bounded by MAX_REQUEST_BYTES (Go
// reads it unbounded without a configured limit).
pub(crate) fn decode(headers: &mut HeaderMap, raw: Bytes, limit: Option<u64>) -> Result<Bytes, (u16, String)> {
    let encoding = headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .collect::<Vec<_>>()
        .join(",")
        .trim()
        .to_owned();
    let body = if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
        raw
    } else {
        match decode_all(&raw, &encoding, limit) {
            Ok(body) => body,
            // Go returns the limit error before its valid-JSON fallback.
            Err(None) => return Err((413, crate::gateway::body_limit::MESSAGE.to_owned())),
            Err(_) if serde_json::from_slice::<serde::de::IgnoredAny>(&raw).is_ok() => raw,
            Err(Some(e)) => return Err((400, e)),
        }
    };
    headers.remove(header::CONTENT_ENCODING);
    Ok(body)
}

/// `Err(None)` when the decoded body passes `limit`.
fn decode_all(raw: &Bytes, encoding: &str, limit: Option<u64>) -> Result<Bytes, Option<String>> {
    let mut body = raw.clone();
    for part in encoding.split(',').rev() {
        body = match part.trim().to_ascii_lowercase().as_str() {
            "" | "identity" => continue,
            "zstd" => {
                let decoder = zstd::stream::read::Decoder::new(&body[..])
                    .map_err(|e| Some(format!("failed to create zstd request decoder: {e}")))?;
                bounded(decoder, "zstd", limit)?
            }
            // Go's gzip reader reads concatenated members as one stream.
            "gzip" | "x-gzip" => bounded(flate2::read::MultiGzDecoder::new(&body[..]), "gzip", limit)?,
            other => return Err(Some(format!("unsupported request content encoding: {other}"))),
        };
    }
    Ok(body)
}

/// Reads `decoder` to its end, stopping one byte past the smaller of `limit` and
/// MAX_REQUEST_BYTES so no stage holds more than that. `Err(None)` past `limit`.
fn bounded(decoder: impl Read, name: &str, limit: Option<u64>) -> Result<Bytes, Option<String>> {
    let fail = |e: std::io::Error| Some(format!("failed to decode {name} request body: {e}"));
    let cap = limit.unwrap_or(u64::MAX).min(crate::gateway::MAX_REQUEST_BYTES as u64);
    let mut out = Vec::new();
    decoder.take(cap + 1).read_to_end(&mut out).map_err(fail)?;
    if limit.is_some_and(|limit| out.len() as u64 > limit) {
        return Err(None);
    }
    if out.len() > crate::gateway::MAX_REQUEST_BYTES {
        return Err(fail(std::io::Error::other("decoded body too large")));
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const JSON: &[u8] = r#"{"model":"m","input":"é 1.50"}"#.as_bytes();

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn encoded(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_ENCODING, value.parse().unwrap());
        headers
    }

    #[test]
    fn supported_codings_decode_to_the_sent_bytes_and_drop_the_header() {
        let zstd = |data: &[u8]| zstd::encode_all(data, 3).unwrap();
        let (head, tail) = JSON.split_at(10);
        let members = [gzip(head), gzip(tail)].concat();
        let cases: [(&str, Vec<u8>); 7] = [
            ("gzip", gzip(JSON)),
            ("x-gzip", gzip(JSON)),
            (" GZIP ", gzip(JSON)),
            ("gzip", members),
            ("zstd", zstd(JSON)),
            // Applied in order: gzip first, then zstd, so zstd is undone first.
            ("gzip, zstd", zstd(&gzip(JSON))),
            ("identity, gzip, identity", gzip(JSON)),
        ];
        for (encoding, body) in cases {
            let mut headers = encoded(encoding);
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            let out = decode(&mut headers, Bytes::from(body), None).unwrap();
            assert_eq!(&out[..], JSON, "{encoding:?}");
            assert!(headers.get(header::CONTENT_ENCODING).is_none(), "{encoding:?}");
            assert_eq!(headers[header::CONTENT_TYPE], "application/json", "{encoding:?}");
        }
    }

    /// Repeated `Content-Encoding` fields are one list in field order (RFC 9110 5.3).
    #[test]
    fn repeated_fields_decode_as_one_list() {
        let zstd_gzip = zstd::encode_all(&gzip(JSON)[..], 3).unwrap();
        let cases: [(&[&str], Vec<u8>); 3] = [
            (&["identity", "gzip"], gzip(JSON)),
            (&["gzip", "identity"], gzip(JSON)),
            (&["gzip", "zstd"], zstd_gzip),
        ];
        for (fields, body) in cases {
            let mut headers = HeaderMap::new();
            for field in fields {
                headers.append(header::CONTENT_ENCODING, field.parse().unwrap());
            }
            let out = decode(&mut headers, Bytes::from(body), None).unwrap();
            assert_eq!(&out[..], JSON, "{fields:?}");
            assert!(headers.get(header::CONTENT_ENCODING).is_none(), "{fields:?}");
        }
    }

    #[test]
    fn plain_bodies_pass_through_unchanged() {
        for headers in [HeaderMap::new(), encoded("identity"), encoded(" ")] {
            let mut headers = headers;
            let raw = Bytes::from_static(JSON);
            let out = decode(&mut headers, raw.clone(), Some(1)).unwrap();
            assert_eq!(out, raw);
            assert!(headers.get(header::CONTENT_ENCODING).is_none());
        }
    }

    /// The configured limit applies to the decoded size: exactly the limit is accepted,
    /// one byte more is Go's 413, before the valid-JSON fallback.
    #[test]
    fn the_configured_limit_bounds_the_decoded_body() {
        let len = JSON.len() as u64;
        for encoding in ["gzip", "x-gzip"] {
            let ok = decode(&mut encoded(encoding), Bytes::from(gzip(JSON)), Some(len));
            assert_eq!(&ok.unwrap()[..], JSON, "{encoding}");
            let mut headers = encoded(encoding);
            let over = decode(&mut headers, Bytes::from(gzip(JSON)), Some(len - 1));
            assert_eq!(over.unwrap_err(), (413, "http: request body too large".to_owned()));
            assert_eq!(
                headers[header::CONTENT_ENCODING],
                encoding,
                "a refused body keeps its header"
            );
        }
        // A stacked coding is bounded too.
        let stacked = zstd::encode_all(&gzip(JSON)[..], 3).unwrap();
        let over = decode(&mut encoded("gzip, zstd"), Bytes::from(stacked), Some(len - 1));
        assert_eq!(over.unwrap_err().0, 413);
    }

    #[test]
    fn undecodable_bodies_fall_back_only_when_they_are_json() {
        // Plain JSON under a wrong or unsupported coding is read as sent.
        for encoding in ["gzip", "x-gzip", "br", "deflate", "zstd"] {
            let mut headers = encoded(encoding);
            let out = decode(&mut headers, Bytes::from_static(JSON), None).unwrap();
            assert_eq!(&out[..], JSON, "{encoding}");
            assert!(headers.get(header::CONTENT_ENCODING).is_none(), "{encoding}");
        }
        let mut truncated = gzip(JSON);
        truncated.truncate(truncated.len() - 4);
        let cases: [(&str, Vec<u8>, &str); 4] = [
            ("gzip", b"not json".to_vec(), "failed to decode gzip request body: "),
            ("gzip", truncated, "failed to decode gzip request body: "),
            ("br", gzip(JSON), "unsupported request content encoding: br"),
            (
                "gzip, compress",
                gzip(JSON),
                "unsupported request content encoding: compress",
            ),
        ];
        for (encoding, body, reason) in cases {
            let (status, message) = decode(&mut encoded(encoding), Bytes::from(body), None).unwrap_err();
            assert_eq!(status, 400, "{encoding}");
            assert!(message.starts_with(reason), "{encoding}: {message}");
        }
    }

    #[test]
    fn failures_render_the_invalid_request_shape() {
        let response = read(&mut encoded("gzip"), Bytes::from_static(b"\x1f\x8b nope"), None).unwrap_err();
        assert_eq!(response.status().as_u16(), 400);
    }
}
