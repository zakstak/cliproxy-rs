//! Custom-origin count_tokens: Go's O200kBase estimate, without generation cloaking.

use crate::execution::{ExecError, FailureScope};
use bytes::Bytes;
use serde_json::Value;

pub(crate) fn first_party(base: &str) -> bool {
    let authority = base
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
    if authority.is_none_or(|s| s.contains('@')) {
        return false;
    }
    url::Url::parse(base.trim()).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.anthropic.com")
            && url.port().is_none_or(|port| port == 443)
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// The origin a local count stands in for, which decides the message roles it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Anthropic's own origin: a count without a key still checks Anthropic's
    /// Messages roles, `user` and `assistant`.
    Anthropic,
    /// A custom base URL: Messages forwards in-place `role: system` turns to it
    /// unchanged, so its local count accepts and counts them too (Go 91dedfc5).
    Custom,
}

impl Origin {
    pub(crate) fn of(first_party: bool) -> Self {
        if first_party { Self::Anthropic } else { Self::Custom }
    }

    fn accepts(self, role: Option<&str>) -> bool {
        matches!(
            (self, role),
            (_, Some("user" | "assistant")) | (Self::Custom, Some("system"))
        )
    }

    fn role_error(self) -> &'static str {
        match self {
            Self::Anthropic => "Claude token count request message role must be user or assistant",
            Self::Custom => "Claude token count request message role must be user, assistant, or system",
        }
    }
}

/// Validates the message shapes a token count needs and estimates its tokens. A count
/// is a stateless estimate of the request as sent, so it checks no generation rule:
/// a partial tool history (a `tool_result` whose `tool_use` is not in the request, or
/// a `tool_use` still waiting for its result) counts as written.
pub(crate) fn count(body: &[u8], origin: Origin) -> Result<Bytes, ExecError> {
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid("invalid Claude token count request JSON"))?;
    if !root.is_object() {
        return Err(invalid("Claude token count request must be a JSON object"));
    }
    let messages = root["messages"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| invalid("Claude token count request messages must be a non-empty array"))?;
    for message in messages {
        if !message.is_object() {
            return Err(invalid("Claude token count request messages must contain objects"));
        }
        if !origin.accepts(message["role"].as_str()) {
            return Err(invalid(origin.role_error()));
        }
        if !message["content"].is_string() {
            let content = message["content"]
                .as_array()
                .ok_or_else(|| invalid("Claude token count request message content must be a string or array"))?;
            if content
                .iter()
                .any(|v| !v.is_object() || v["type"].as_str().is_none_or(str::is_empty))
            {
                return Err(invalid(
                    "Claude token count request content blocks must be typed objects",
                ));
            }
        }
    }
    let mut segments = Vec::new();
    let system = &root["system"];
    if system.is_string() {
        text(&mut segments, system);
    } else if let Some(parts) = system.as_array() {
        for part in parts {
            if part.is_string() {
                text(&mut segments, part);
            } else if part["type"] == "text" {
                text(&mut segments, &part["text"]);
            }
        }
    }
    for message in messages {
        text(&mut segments, &message["role"]);
        content(&mut segments, &message["content"]);
    }
    if let Some(tools) = root["tools"].as_array() {
        for tool in tools {
            fields(&mut segments, tool, &["type", "name", "description"]);
            compact(&mut segments, tool.get("input_schema"));
        }
    }
    let choice = &root["tool_choice"];
    if choice.is_string() {
        text(&mut segments, choice);
    } else {
        fields(&mut segments, choice, &["type", "name"]);
    }
    compact(&mut segments, root["output_config"]["format"].get("schema"));
    let encoder = crate::providers::tokenizer::encoder(crate::providers::tokenizer::Encoding::O200kBase)
        .map_err(|_| ExecError::local(500, FailureScope::Request, "cannot initialize O200kBase tokenizer"))?;
    let count = encoder.encode_ordinary(&segments.join("\n")).len();
    Ok(Bytes::from(format!(r#"{{"input_tokens":{count}}}"#)))
}

fn content(segments: &mut Vec<String>, value: &Value) {
    if value.is_string() {
        text(segments, value);
        return;
    }
    if let Some(parts) = value.as_array() {
        for part in parts {
            content(segments, part);
        }
        return;
    }
    if !value.is_object() {
        return;
    }
    match value["type"].as_str().unwrap_or_default() {
        "text" => text(segments, &value["text"]),
        "thinking" => text(segments, &value["thinking"]),
        "document" if value["source"]["type"] == "text" => {
            fields(segments, value, &["title", "context"]);
            fields(segments, &value["source"], &["data", "content"]);
        }
        "document" | "image" | "input_audio" | "audio" | "video" | "redacted_thinking" => {}
        "tool_use" | "server_tool_use" | "mcp_tool_use" => {
            fields(segments, value, &["id", "name"]);
            compact(segments, value.get("input"));
        }
        "tool_result"
        | "mcp_tool_result"
        | "web_search_tool_result"
        | "web_fetch_tool_result"
        | "code_execution_tool_result"
        | "bash_code_execution_tool_result"
        | "text_editor_code_execution_tool_result" => {
            fields(segments, value, &["tool_use_id", "tool_call_id"]);
            content(segments, &value["content"]);
        }
        "web_search_result" | "search_result" => {
            fields(segments, value, &["source", "title", "url", "page_age"]);
            content(segments, &value["content"]);
        }
        "web_fetch_result" => {
            fields(segments, value, &["url", "retrieved_at"]);
            content(segments, &value["content"]);
        }
        "code_execution_result" | "bash_code_execution_result" | "text_editor_code_execution_result" => {
            fields(segments, value, &["stdout", "stderr"]);
            if let Some(number) = value.get("return_code").filter(|v| !v.is_null()) {
                let number = if number.is_string() {
                    number.as_str().unwrap().to_owned()
                } else {
                    number.to_string()
                };
                if !number.trim().is_empty() {
                    segments.push(number.trim().into());
                }
            }
            content(segments, &value["content"]);
            content(segments, &value["output"]);
        }
        "tool_reference" => text(segments, &value["tool_name"]),
        "" => compact(segments, Some(value)),
        _ => text(segments, &value["text"]),
    }
}

fn fields(segments: &mut Vec<String>, value: &Value, names: &[&str]) {
    for name in names {
        text(segments, &value[*name]);
    }
}
fn text(segments: &mut Vec<String>, value: &Value) {
    if let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        segments.push(text.into());
    }
}
fn compact(segments: &mut Vec<String>, value: Option<&Value>) {
    if let Some(value) = value {
        if value.is_string() {
            text(segments, value);
        } else {
            segments.push(value.to_string());
        }
    }
}
fn invalid(message: &str) -> ExecError {
    ExecError::local(400, FailureScope::Request, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_first_party_origin_counts_upstream() {
        for url in [
            "https://api.anthropic.com",
            "HTTPS://API.ANTHROPIC.COM:443/",
            "https://api.anthropic.com/v1",
        ] {
            assert!(first_party(url), "{url}");
        }
        for url in [
            "http://api.anthropic.com",
            "https://api.anthropic.com:444",
            "https://@api.anthropic.com",
            "https://fake@api.anthropic.com",
            "https://api.anthropic.com.example",
            "http://127.0.0.1:9",
            "bad URL",
        ] {
            assert!(!first_party(url), "{url}");
        }
    }

    #[test]
    fn estimate_matches_independent_o200k_counts_and_excludes_images_and_controls() {
        // Expectations from Python tiktoken's O200kBase over Go's documented segment order.
        let body = br#"{"system":"System text.","messages":[{"role":"user","content":[{"type":"text","text":"User text."},{"type":"image","source":{"data":"ignored-large-binary"}},{"type":"redacted_thinking","data":"ignored"}]}],"tools":[{"name":"lookup","description":"Looks up data.","input_schema":{ "type": "object" }}],"metadata":{"ignored":123},"max_tokens":9999}"#;
        assert_eq!(
            count(body, Origin::Anthropic).unwrap(),
            br#"{"input_tokens":19}"#.as_slice()
        );
        assert_eq!(
            count(
                br#"{"messages":[{"role":"user","content":"Hello."}]}"#,
                Origin::Anthropic
            )
            .unwrap(),
            br#"{"input_tokens":4}"#.as_slice()
        );
        let tools = br#"{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"Thinking text."},{"type":"tool_use","id":"call_1","name":"lookup","input":{"query":"Rust"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"Found it."}]}]}"#;
        assert_eq!(
            count(tools, Origin::Anthropic).unwrap(),
            br#"{"input_tokens":25}"#.as_slice()
        );
    }

    #[test]
    fn count_validation_is_request_scoped() {
        for body in [
            "invalid",
            "[]",
            r#"{"messages":[]}"#,
            r#"{"messages":[{"role":"system","content":"x"}]}"#,
            r#"{"messages":[{"role":"user","content":42}]}"#,
            r#"{"messages":[{"role":"user","content":[{}]}]}"#,
        ] {
            let error = count(body.as_bytes(), Origin::Anthropic).unwrap_err();
            assert_eq!((error.status, error.scope), (400, FailureScope::Request));
        }
    }

    #[test]
    fn the_output_schema_is_counted() {
        let body = br#"{"messages":[{"role":"user","content":"Hi"}],"output_config":{"effort":"high","format":{"type":"json_schema","schema":{"type": "object"}}}}"#;
        assert_eq!(
            count(body, Origin::Custom).unwrap(),
            expected(&["user", "Hi", r#"{"type":"object"}"#])
        );
    }

    /// O200kBase tokens of hand-written segments in the documented order (system,
    /// then each message's role and content, tool IDs, names and compact input), so
    /// the expectation does not come from the segment walk under test.
    fn expected(segments: &[&str]) -> Bytes {
        let encoder = crate::providers::tokenizer::encoder(crate::providers::tokenizer::Encoding::O200kBase).unwrap();
        let tokens = encoder.encode_ordinary(&segments.join("\n")).len();
        Bytes::from(format!(r#"{{"input_tokens":{tokens}}}"#))
    }

    fn refusal(body: &str, origin: Origin) -> String {
        let error = count(body.as_bytes(), origin).unwrap_err();
        assert_eq!((error.status, error.scope), (400, FailureScope::Request), "{body}");
        String::from_utf8(error.body.to_vec()).unwrap()
    }

    /// Go 91dedfc5: a custom origin receives in-place `role: system` turns from
    /// Messages, so its count accepts and counts them; Anthropic's origin keeps its
    /// two roles, and both keep the content checks.
    #[test]
    fn system_turns_count_only_for_a_custom_origin() {
        let string = r#"{"system":"top","messages":[{"role":"user","content":"one"},{"role":"system","content":"count me"},{"role":"assistant","content":"two"}]}"#;
        let blocks = r#"{"system":"top","messages":[{"role":"user","content":"one"},{"role":"system","content":[{"type":"text","text":"count me too"}]},{"role":"assistant","content":"two"}]}"#;
        assert_eq!(
            count(string.as_bytes(), Origin::Custom).unwrap(),
            expected(&["top", "user", "one", "system", "count me", "assistant", "two"])
        );
        assert_eq!(
            count(blocks.as_bytes(), Origin::Custom).unwrap(),
            expected(&["top", "user", "one", "system", "count me too", "assistant", "two"])
        );
        for body in [string, blocks] {
            assert_eq!(
                refusal(body, Origin::Anthropic),
                "Claude token count request message role must be user or assistant"
            );
        }
        for (body, message) in [
            (
                r#"{"messages":[{"role":"tool","content":"hello"}]}"#,
                "Claude token count request message role must be user, assistant, or system",
            ),
            (
                r#"{"messages":[{"role":"System","content":"hello"}]}"#,
                "Claude token count request message role must be user, assistant, or system",
            ),
            (
                r#"{"messages":[{"content":"hello"}]}"#,
                "Claude token count request message role must be user, assistant, or system",
            ),
            (
                r#"{"messages":[{"role":"user","content":"one"},{"role":"system","content":42}]}"#,
                "Claude token count request message content must be a string or array",
            ),
            (
                r#"{"messages":[{"role":"user","content":"one"},{"role":"system","content":[{"text":"missing type"}]}]}"#,
                "Claude token count request content blocks must be typed objects",
            ),
            (
                r#"{"messages":[]}"#,
                "Claude token count request messages must be a non-empty array",
            ),
        ] {
            assert_eq!(refusal(body, Origin::Custom), message);
        }
    }

    /// A count estimates the request as written: a fragment of a tool exchange is not
    /// refused, completed or rewritten, on either origin.
    #[test]
    fn partial_tool_histories_count_as_written() {
        let cases: [(&str, &[&str]); 4] = [
            // A result whose call is not in the request.
            (
                r#"{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_9","content":"Partial output."}]}]}"#,
                &["user", "call_9", "Partial output."],
            ),
            // A call still waiting for its result ends the request.
            (
                r#"{"messages":[{"role":"user","content":"Read it."},{"role":"assistant","content":[{"type":"tool_use","id":"call_7","name":"read_file","input":{"path":"a.txt"}}]}]}"#,
                &[
                    "user",
                    "Read it.",
                    "assistant",
                    "call_7",
                    "read_file",
                    r#"{"path":"a.txt"}"#,
                ],
            ),
            // A call the next user turn does not answer.
            (
                r#"{"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"lookup","input":{}}]},{"role":"user","content":"Never mind."}]}"#,
                &["assistant", "call_1", "lookup", "{}", "user", "Never mind."],
            ),
            // A result answering a call other than the one before it.
            (
                r#"{"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"call_a","name":"lookup","input":{"q":1}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_b","content":[{"type":"text","text":"Other result."}]}]}]}"#,
                &[
                    "assistant",
                    "call_a",
                    "lookup",
                    r#"{"q":1}"#,
                    "user",
                    "call_b",
                    "Other result.",
                ],
            ),
        ];
        for (body, segments) in cases {
            for origin in [Origin::Anthropic, Origin::Custom] {
                assert_eq!(count(body.as_bytes(), origin).unwrap(), expected(segments), "{body}");
            }
        }
    }
}
