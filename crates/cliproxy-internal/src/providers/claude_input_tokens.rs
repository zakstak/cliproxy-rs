//! The Claude `message_start` input-token estimate every non-Claude upstream applies for
//! Claude clients (helps/claude_input_tokens.go).

use crate::format::Format;
use crate::protocol::json::{self as gj, Kind};
use crate::text::trim_space;
use bytes::Bytes;

/// `ClaudeInputTokenState`: for Claude clients of a non-Claude upstream, the first
/// `message_start` without input tokens gets the O200kBase estimate of the client's
/// original request.
pub(crate) struct ClaudeInputTokens {
    original: Bytes,
    handled: bool,
}

impl ClaudeInputTokens {
    pub(crate) fn new(source: Format, upstream: Format, response: Format, original: Bytes) -> Self {
        let enabled = source == Format::Claude && upstream != Format::Claude && response == Format::Claude;
        Self {
            original,
            handled: !enabled,
        }
    }

    /// `state.apply`: patches the first chunk holding a `message_start` event.
    pub(crate) fn apply(&mut self, chunks: &mut [Bytes]) {
        if self.handled {
            return;
        }
        for chunk in chunks.iter_mut() {
            if let Some(updated) = self.apply_chunk(chunk) {
                self.handled = true;
                if let Some(updated) = updated {
                    *chunk = Bytes::from(updated);
                }
                return;
            }
        }
    }

    /// `None` when the chunk has no `message_start`; `Some(None)` when it has one that
    /// stays unchanged.
    fn apply_chunk(&self, chunk: &[u8]) -> Option<Option<Vec<u8>>> {
        let mut line_start = 0;
        while line_start < chunk.len() {
            let line_end = chunk[line_start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(chunk.len(), |i| line_start + i);
            let mut content_end = line_end;
            if content_end > line_start && chunk[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            let line = &chunk[line_start..content_end];
            let left = line
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t'))
                .unwrap_or(line.len());
            if line[left..].starts_with(b"data:") {
                let mut payload_offset = left + 5;
                while payload_offset < line.len() && matches!(line[payload_offset], b' ' | b'\t') {
                    payload_offset += 1;
                }
                let mut payload_end = line.len();
                while payload_end > payload_offset && matches!(line[payload_end - 1], b' ' | b'\t') {
                    payload_end -= 1;
                }
                let payload = &line[payload_offset..payload_end];
                if *gj::get(payload, "type").bytes() == *b"message_start" {
                    let input = gj::get(payload, "message.usage.input_tokens");
                    if input.exists() && input.int() != 0 {
                        return Some(None);
                    }
                    let count = match claude_input_tokens(&self.original) {
                        Some(count) if count != 0 => count,
                        _ => return Some(None),
                    };
                    let Ok(updated) = gj::try_set_raw(payload, "message.usage.input_tokens", count.to_string()) else {
                        return Some(None);
                    };
                    let start = line_start + payload_offset;
                    let stop = line_start + payload_end;
                    let mut out = Vec::with_capacity(chunk.len() + updated.len());
                    out.extend_from_slice(&chunk[..start]);
                    out.extend_from_slice(&updated);
                    out.extend_from_slice(&chunk[stop..]);
                    return Some(Some(out));
                }
            }
            if line_end == chunk.len() {
                break;
            }
            line_start = line_end + 1;
        }
        None
    }
}

/// `CountClaudeInputTokens`: O200kBase tokens of the request's text segments joined by
/// newlines; `None` when the request is not JSON (Go logs and leaves the event as is).
pub(crate) fn claude_input_tokens(payload: &[u8]) -> Option<i64> {
    if trim_space(payload).is_empty() {
        return Some(0);
    }
    if !gj::valid(payload) {
        return None;
    }
    let root = gj::parse(payload);
    let mut segments: Vec<String> = Vec::new();
    let system = root.get("system");
    if system.kind == Kind::String {
        push(&mut segments, &system.str());
    } else if system.is_array() {
        for part in system.array() {
            if part.kind == Kind::String {
                push(&mut segments, &part.str());
            } else if *part.get("type").bytes() == *b"text" {
                push(&mut segments, &part.get("text").str());
            }
        }
    }
    let messages = root.get("messages");
    if messages.is_array() {
        for message in messages.array() {
            push(&mut segments, &message.get("role").str());
            content_segments(&message.get("content"), &mut segments);
        }
    }
    let tools = root.get("tools");
    if tools.is_array() {
        for tool in tools.array() {
            for field in ["type", "name", "description"] {
                push(&mut segments, &tool.get(field).str());
            }
            push_json(&mut segments, &tool.get("input_schema"));
        }
    }
    let choice = root.get("tool_choice");
    if choice.exists() {
        if choice.kind == Kind::String {
            push(&mut segments, &choice.str());
        } else {
            push(&mut segments, &choice.get("type").str());
            push(&mut segments, &choice.get("name").str());
        }
    }
    push_json(&mut segments, &root.get("output_config.format.schema"));
    if segments.is_empty() {
        return Some(0);
    }
    let encoder = crate::providers::tokenizer::encoder(crate::providers::tokenizer::Encoding::O200kBase).ok()?;
    Some(encoder.encode_ordinary(&segments.join("\n")).len() as i64)
}

fn content_segments(content: &gj::Res<'_>, segments: &mut Vec<String>) {
    if !content.exists() {
        return;
    }
    if content.kind == Kind::String {
        push(segments, &content.str());
        return;
    }
    if content.is_array() {
        for part in content.array() {
            content_segments(&part, segments);
        }
        return;
    }
    if !content.is_object() {
        return;
    }
    let text = |path: &str| content.get(path).str().into_owned();
    match &*content.get("type").bytes() {
        b"text" => push(segments, &text("text")),
        b"thinking" => push(segments, &text("thinking")),
        b"document" => {
            let source = content.get("source");
            if *source.get("type").bytes() == *b"text" {
                push(segments, &text("title"));
                push(segments, &text("context"));
                push(segments, &source.get("data").str());
                push(segments, &source.get("content").str());
            }
        }
        b"tool_use" | b"server_tool_use" | b"mcp_tool_use" => {
            push(segments, &text("id"));
            push(segments, &text("name"));
            push_json(segments, &content.get("input"));
        }
        b"tool_result"
        | b"mcp_tool_result"
        | b"web_search_tool_result"
        | b"web_fetch_tool_result"
        | b"code_execution_tool_result"
        | b"bash_code_execution_tool_result"
        | b"text_editor_code_execution_tool_result" => {
            push(segments, &text("tool_use_id"));
            push(segments, &text("tool_call_id"));
            content_segments(&content.get("content"), segments);
        }
        b"web_search_result" | b"search_result" => {
            let source = content.get("source");
            if source.kind == Kind::String {
                push(segments, &source.str());
            }
            for field in ["title", "url", "page_age"] {
                push(segments, &text(field));
            }
            content_segments(&content.get("content"), segments);
        }
        b"web_fetch_result" => {
            push(segments, &text("url"));
            push(segments, &text("retrieved_at"));
            content_segments(&content.get("content"), segments);
        }
        b"code_execution_result" | b"bash_code_execution_result" | b"text_editor_code_execution_result" => {
            for field in ["stdout", "stderr", "return_code"] {
                push(segments, &text(field));
            }
            content_segments(&content.get("content"), segments);
            content_segments(&content.get("output"), segments);
        }
        b"tool_reference" => push(segments, &text("tool_name")),
        b"image" | b"input_audio" | b"audio" | b"video" | b"redacted_thinking" => {}
        b"" => push_json(segments, content),
        _ => push(segments, &text("text")),
    }
}

/// `appendClaudeTokenString`.
fn push(segments: &mut Vec<String>, value: &str) {
    let trimmed = value.trim_matches(|c: char| c.is_whitespace());
    if !trimmed.is_empty() {
        segments.push(trimmed.to_owned());
    }
}

/// `appendClaudeTokenJSON`: strings as text, other values compacted (raw on failure).
fn push_json(segments: &mut Vec<String>, value: &gj::Res<'_>) {
    if !value.exists() {
        return;
    }
    if value.kind == Kind::String {
        push(segments, &value.str());
        return;
    }
    let raw = trim_space(value.raw());
    if raw.is_empty() {
        return;
    }
    let text = if gj::valid(raw) {
        gj::compact(raw, false)
    } else {
        raw.to_vec()
    };
    push(segments, &String::from_utf8_lossy(&text));
}

#[cfg(test)]
mod tests {
    use super::claude_input_tokens;

    #[test]
    fn the_output_schema_is_counted() {
        let body = |config: &str| {
            let body = format!(r#"{{"messages":[{{"role":"user","content":"Hi"}}],"output_config":{config}}}"#);
            claude_input_tokens(body.as_bytes()).unwrap()
        };
        let schema = r#"{"type":"object","properties":{"summary":{"type":"string"}}}"#;
        let with_schema = body(&format!(r#"{{"format":{{"type":"json_schema","schema":{schema}}}}}"#));
        assert!(with_schema > body(r#"{"effort":"high"}"#) + 5);
    }
}
