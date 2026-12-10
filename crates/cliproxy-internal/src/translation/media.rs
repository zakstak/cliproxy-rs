//! Media and document parts shared by the request translators (#242, #243).
//!
//! A tool output string is the caller's text. It becomes content parts only in the
//! legacy form older clients used for image results: a JSON array of text and image
//! parts with at least one usable image ([`stringified_image_parts`]). A directory
//! listing or a media record that happens to be JSON stays text.
//!
//! An OpenAI file sent to Claude becomes one of the document sources Anthropic
//! documents (a base64 PDF, plain text or a PDF URL, see
//! <https://platform.claude.com/docs/en/build-with-claude/pdf-support> and
//! <https://platform.claude.com/docs/en/build-with-claude/citations>), or it is reported
//! as unsupported so the caller can refuse the request ([`claude_document`]).

use crate::protocol::json::{self as gj, Kind, Res};
use crate::translation::common::{is_http_url, trim_space};

// ---------------------------------------------------------------------------------------
// Images in tool outputs

/// normalizeChatImageDetail: (detail, ok). Chat Completions has no `original`, so it
/// becomes `high`; an unknown string reads as no detail.
pub(crate) fn image_detail(detail: &Res<'_>) -> (Vec<u8>, bool) {
    if !detail.exists() {
        return (vec![], true);
    }
    if detail.kind != Kind::String {
        return (vec![], false);
    }
    let normalized = trim_space(&detail.s).to_ascii_lowercase();
    match normalized.as_slice() {
        b"auto" | b"low" | b"high" => (normalized, true),
        b"original" => (b"high".to_vec(), true),
        _ => (vec![], true),
    }
}

/// chatToolOutputImageFields: the trimmed URL and the normalized detail of a Chat
/// `image_url` or Responses `input_image` part.
pub(crate) fn image_fields(item: &Res<'_>) -> Option<(Vec<u8>, Vec<u8>)> {
    let (url, detail) = match item.get("type").bytes().as_ref() {
        b"image_url" => (item.get("image_url.url"), item.get("image_url.detail")),
        b"input_image" => (item.get("image_url"), item.get("detail")),
        _ => return None,
    };
    if url.kind != Kind::String {
        return None;
    }
    let url = trim_space(&url.s).to_vec();
    if url.is_empty() {
        return None;
    }
    let (detail, ok) = image_detail(&detail);
    ok.then_some((url, detail))
}

/// An image URL a model can load: a `data:image/...` URL with a payload, or an http(s)
/// URL with a host.
pub(crate) fn usable_image_url(url: &[u8]) -> bool {
    if url.is_empty() || url.iter().any(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')) {
        return false;
    }
    if url.len() >= 5 && url[..5].eq_ignore_ascii_case(b"data:") {
        let rest = &url[5..];
        let Some(comma) = rest.iter().position(|&b| b == b',') else {
            return false;
        };
        if trim_space(&rest[comma + 1..]).is_empty() {
            return false;
        }
        let header = trim_space(&rest[..comma]).to_ascii_lowercase();
        let media = header.split(|&b| b == b';').next().unwrap_or_default();
        return media.len() > b"image/".len() && media.starts_with(b"image/");
    }
    is_http_url(url)
}

/// An image part of a stringified array: usable URL, and a detail Chat knows when one
/// is given.
fn strict_image_part(item: &Res<'_>) -> bool {
    let Some((url, detail)) = image_fields(item) else {
        return false;
    };
    if !usable_image_url(&url) {
        return false;
    }
    let given = match item.get("type").bytes().as_ref() {
        b"image_url" => item.get("image_url.detail"),
        _ => item.get("detail"),
    };
    !(given.exists() && detail.is_empty())
}

/// parseStringifiedChatToolImageParts (CLIProxyAPI 7e251896): the parts of a tool
/// output string that is a JSON array of text and image parts holding at least one
/// usable image. Every other string, valid JSON or not, is ordinary text and stays the
/// caller's string: a directory listing, a file or audio record, a single image object,
/// or an array that mixes in any other element.
pub(crate) fn stringified_image_parts(raw: &[u8]) -> Option<Vec<Res<'static>>> {
    let trimmed = {
        let is_space = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
        let start = raw.iter().position(|b| !is_space(b)).unwrap_or(raw.len());
        let end = raw.iter().rposition(|b| !is_space(b)).map_or(start, |i| i + 1);
        &raw[start..end]
    };
    if trimmed.len() < 2 || trimmed[0] != b'[' || trimmed[trimmed.len() - 1] != b']' || !gj::valid(raw) {
        return None;
    }
    let parsed = gj::parse(raw).into_owned();
    if !parsed.is_array() {
        return None;
    }
    let items = parsed.array();
    let mut has_image = false;
    for item in &items {
        if !item.is_object() {
            return None;
        }
        let kind = item.get("type");
        if kind.kind != Kind::String {
            return None;
        }
        match kind.s.as_ref() {
            b"text" | b"input_text" | b"output_text" => {
                if item.get("text").kind != Kind::String {
                    return None;
                }
            }
            b"image_url" | b"input_image" => {
                if !strict_image_part(item) {
                    return None;
                }
                has_image = true;
            }
            _ => return None,
        }
    }
    has_image.then_some(items)
}

// ---------------------------------------------------------------------------------------
// OpenAI files as Claude documents

/// What an OpenAI file is for Claude.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaudeDocument {
    /// The Claude `document` block.
    Block(Vec<u8>),
    /// Neither inline bytes nor an http(s) URL, such as an OpenAI file ID, which
    /// Anthropic cannot read.
    Missing,
    /// Inline bytes no Claude document source takes; the text names them.
    Unsupported(String),
}

fn generic_media(media: &[u8]) -> bool {
    matches!(media, b"" | b"application/octet-stream" | b"binary/octet-stream")
}

/// The media type a generic file implies: its file name's extension, then the PDF
/// signature (`%PDF-`, `JVBERi0` in base64).
fn inferred_media(filename: &[u8], data: &[u8]) -> Option<&'static [u8]> {
    let name = trim_space(filename).to_ascii_lowercase();
    let extension = name.rsplit(|&b| b == b'.').next().filter(|_| name.contains(&b'.'));
    match extension {
        Some(b"pdf") => return Some(b"application/pdf"),
        Some(b"txt") => return Some(b"text/plain"),
        _ => {}
    }
    data.starts_with(b"JVBERi0").then_some(b"application/pdf")
}

/// Standard base64, padded or not.
fn decode_base64(data: &[u8]) -> Option<Vec<u8>> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    use base64::{Engine as _, alphabet};
    let engine = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    engine.decode(data).ok()
}

/// A Responses `input_file` or Chat `file` as a Claude document: inline PDF bytes as a
/// base64 source, inline `text/plain` bytes decoded to a text source, and an http(s)
/// URL as a URL source (Anthropic fetches it and accepts PDFs). A generic media type is
/// read from the file name or the PDF signature. `file_data` is a base64 data URL or,
/// as Chat documents it, bare base64.
pub(crate) fn claude_document(file_data: &[u8], file_url: &[u8], filename: &[u8]) -> ClaudeDocument {
    let mut data = trim_space(file_data);
    let mut url = trim_space(file_url);
    if data.is_empty() && url.len() >= 5 && url[..5].eq_ignore_ascii_case(b"data:") {
        (data, url) = (url, &[][..]);
    }
    if data.is_empty() {
        if is_http_url(url) {
            let mut block = br#"{"type":"document","source":{"type":"url","url":""}}"#.to_vec();
            gj::set_str(&mut block, "source.url", url);
            return ClaudeDocument::Block(block);
        }
        return ClaudeDocument::Missing;
    }
    let (mut media, payload) = if data.len() >= 5 && data[..5].eq_ignore_ascii_case(b"data:") {
        let rest = &data[5..];
        let Some(comma) = rest.iter().position(|&b| b == b',') else {
            return ClaudeDocument::Unsupported("file whose data URL has no payload".into());
        };
        let payload = trim_space(&rest[comma + 1..]);
        let mut fields = rest[..comma].split(|&b| b == b';');
        let media = trim_space(fields.next().unwrap_or_default()).to_ascii_lowercase();
        if !fields.any(|f| trim_space(f).eq_ignore_ascii_case(b"base64")) {
            return ClaudeDocument::Unsupported("file whose data URL is not base64".into());
        }
        if payload.is_empty() {
            return ClaudeDocument::Unsupported("file whose data URL has no payload".into());
        }
        (media, payload)
    } else {
        (vec![], data)
    };
    if generic_media(&media)
        && let Some(inferred) = inferred_media(filename, payload)
    {
        media = inferred.to_vec();
    }
    match media.as_slice() {
        b"application/pdf" if decode_base64(payload).is_none() => {
            ClaudeDocument::Unsupported("PDF file whose data is not base64".into())
        }
        b"application/pdf" => {
            let mut block =
                br#"{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":""}}"#.to_vec();
            gj::set_str(&mut block, "source.data", payload);
            ClaudeDocument::Block(block)
        }
        b"text/plain" => match decode_base64(payload).filter(|t| !t.is_empty()).map(String::from_utf8) {
            Some(Ok(text)) => {
                let mut block =
                    br#"{"type":"document","source":{"type":"text","media_type":"text/plain","data":""}}"#.to_vec();
                gj::set_str(&mut block, "source.data", text);
                ClaudeDocument::Block(block)
            }
            _ => ClaudeDocument::Unsupported("text/plain file that is not base64 UTF-8 text".into()),
        },
        b"" => ClaudeDocument::Unsupported("file of unknown media type".into()),
        other => ClaudeDocument::Unsupported(format!("file of media type {}", String::from_utf8_lossy(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn bytes(value: &Value) -> Vec<u8> {
        serde_json::to_vec(value).unwrap()
    }

    fn block(document: ClaudeDocument) -> Value {
        match document {
            ClaudeDocument::Block(block) => serde_json::from_slice(&block).unwrap(),
            other => panic!("expected a block, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_json_strings_are_not_image_arrays() {
        for text in [
            json!([{"type":"file","name":".gitignore","path":".gitignore","size":194},{"type":"dir","name":"src","path":"src"}]),
            json!({"type":"input_image","image_url":"https://example.test/photo.png"}),
            json!({"type":"audio","title":"Intro","duration":215}),
            json!([{"type":"file","file_id":"file-abc","filename":"notes.txt"}]),
            json!([{"type":"input_text","text":"only text"}]),
            json!([]),
            json!([{"type":"input_image","image_url":"https://example.test/a.png"},{"type":"file","name":"a"}]),
            json!([{"type":"input_image","image_url":"not a url"}]),
            json!([{"type":"input_image","image_url":"ftp://example.test/a.png"}]),
            json!([{"type":"input_image","image_url":"data:text/plain;base64,aGk="}]),
            json!([{"type":"input_image","image_url":"data:image/png;base64,"}]),
            json!([{"type":"input_image","image_url":"https://example.test/a.png","detail":"ultra"}]),
            json!([{"type":"input_image","image_url":"https://example.test/a.png","detail":3}]),
            json!([{"type":"input_text","text":7},{"type":"input_image","image_url":"https://example.test/a.png"}]),
            json!(["text",{"type":"input_image","image_url":"https://example.test/a.png"}]),
        ] {
            assert!(stringified_image_parts(&bytes(&text)).is_none(), "{text}");
        }
        assert!(stringified_image_parts(b"  [not json]  ").is_none());
        assert!(stringified_image_parts(b"plain words").is_none());
    }

    #[test]
    fn legacy_image_arrays_unwrap() {
        for text in [
            json!([{"type":"input_text","text":"see"},{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo=","detail":"original"}]),
            json!([{"type":"image_url","image_url":{"url":"https://example.test/a.png","detail":"low"}}]),
            json!([{"type":"output_text","text":""},{"type":"input_image","image_url":" https://example.test/a.png "}]),
        ] {
            let parts = stringified_image_parts(&bytes(&text)).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(parts.len(), text.as_array().unwrap().len());
        }
        assert!(
            stringified_image_parts(b"\n [{\"type\":\"input_image\",\"image_url\":\"https://example.test/a.png\"}]\t")
                .is_some()
        );
    }

    #[test]
    fn files_become_documented_claude_sources() {
        let pdf =
            json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0xLjQ="}});
        assert_eq!(
            block(claude_document(b"data:application/pdf;base64,JVBERi0xLjQ=", b"", b"")),
            pdf
        );
        assert_eq!(
            block(claude_document(
                b"data:Application/PDF;name=a.pdf;base64,JVBERi0xLjQ=",
                b"",
                b""
            )),
            pdf
        );
        assert_eq!(block(claude_document(b"JVBERi0xLjQ=", b"", b"")), pdf);
        assert_eq!(
            block(claude_document(
                b"data:application/octet-stream;base64,JVBERi0xLjQ=",
                b"",
                b""
            )),
            pdf
        );
        let pdf_named =
            json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"cGRm"}});
        assert_eq!(block(claude_document(b"cGRm", b"", b"Report.PDF")), pdf_named);
        assert_eq!(
            block(claude_document(b"", b"data:application/pdf;base64,cGRm", b"")),
            pdf_named
        );
        let text = json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello\nworld"}});
        assert_eq!(
            block(claude_document(
                b"data:text/plain;charset=utf-8;base64,aGVsbG8Kd29ybGQ=",
                b"",
                b""
            )),
            text
        );
        assert_eq!(block(claude_document(b"aGVsbG8Kd29ybGQ", b"", b"notes.txt")), text);
        let url = json!({"type":"document","source":{"type":"url","url":"https://example.test/paper.pdf"}});
        assert_eq!(
            block(claude_document(b"", b" https://example.test/paper.pdf ", b"")),
            url
        );
    }

    #[test]
    fn unreadable_files_are_reported() {
        assert_eq!(claude_document(b"", b"", b"a.pdf"), ClaudeDocument::Missing);
        assert_eq!(
            claude_document(b"", b"ftp://example.test/a.pdf", b""),
            ClaudeDocument::Missing
        );
        for (data, filename, want) in [
            (
                &b"data:image/png;base64,iVBORw0KGgo="[..],
                &b""[..],
                "file of media type image/png",
            ),
            (
                b"data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,UEsDBA==",
                b"",
                "file of media type application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (b"UEsDBA==", b"report.docx", "file of unknown media type"),
            (
                b"data:application/pdf,%PDF-1.4",
                b"",
                "file whose data URL is not base64",
            ),
            (
                b"data:application/pdf;base64,",
                b"",
                "file whose data URL has no payload",
            ),
            (
                b"data:text/plain;base64,/w==",
                b"",
                "text/plain file that is not base64 UTF-8 text",
            ),
            (
                b"data:text/plain;base64,!!",
                b"",
                "text/plain file that is not base64 UTF-8 text",
            ),
            (b"%PDF-1.4 raw", b"a.pdf", "PDF file whose data is not base64"),
            (
                b"data:application/pdf;base64,JVBER$i0",
                b"",
                "PDF file whose data is not base64",
            ),
        ] {
            assert_eq!(
                claude_document(data, b"", filename),
                ClaudeDocument::Unsupported(want.into()),
                "{}",
                String::from_utf8_lossy(data)
            );
        }
    }
}
