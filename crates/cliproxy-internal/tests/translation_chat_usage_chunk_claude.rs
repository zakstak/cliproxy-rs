//! A Chat Completions stream's usage-only chunks, translated for a Claude Messages
//! client (#241).
//!
//! With `stream_options.include_usage`, OpenAI sends usage in a chunk whose `choices`
//! is empty, after the chunk that carries `finish_reason` ("Streaming" in OpenAI's Chat
//! Completions reference). Other servers also send usage-only chunks mid-stream. Only
//! the one after a finish reason ends the Claude message (`message_delta`, then
//! `message_stop`); an earlier one reports usage so far, and the content after it still
//! reaches the client. `[DONE]` ends a stream that has no trailing usage, and a stream
//! cut off before either is left without `message_stop`.
//!
//! No retained provider sends Chat Completions upstream (#49), so this pins the
//! registered `(Claude, OpenAI)` pair itself.
use cliproxy_internal::format::Format;
use cliproxy_internal::translation::{ResponseCtx, pair};
use serde_json::{Value, json};

const REQUEST: &[u8] = br#"{"stream":true,"tools":[{"name":"read","input_schema":{"type":"object"}}]}"#;

/// The Claude events `chunks` become, as (event name, data). `None` is `[DONE]`.
fn claude_events(chunks: &[Option<Value>]) -> Vec<(String, Value)> {
    let pair = pair(Format::Claude, Format::OpenAI).unwrap();
    let mut s = (pair.stream)(&ResponseCtx {
        model: "gpt-test",
        original_request: REQUEST,
        translated_request: b"{}",
        tool_search: false,
    });
    let mut out = vec![];
    for chunk in chunks {
        let line = match chunk {
            Some(chunk) => format!("data: {chunk}\n\n"),
            None => "data: [DONE]\n\n".to_owned(),
        };
        out.extend(s.event(line.as_bytes()).unwrap());
    }
    out.extend(s.finish().unwrap());
    let text: String = out.iter().map(|c| String::from_utf8_lossy(c).into_owned()).collect();
    let mut events = vec![];
    let mut name = String::new();
    for line in text.lines() {
        if let Some(n) = line.strip_prefix("event: ") {
            name = n.to_owned();
        } else if let Some(data) = line.strip_prefix("data: ") {
            events.push((name.clone(), serde_json::from_str(data).unwrap()));
        }
    }
    events
}

fn chunk(delta: Value, finish: Option<&str>) -> Option<Value> {
    Some(
        json!({"id":"chatcmpl-1","object":"chat.completion.chunk","model":"gpt-test",
        "choices":[{"index":0,"delta":delta,"finish_reason":finish}]}),
    )
}

fn usage(prompt: i64, completion: i64) -> Option<Value> {
    Some(
        json!({"id":"chatcmpl-1","object":"chat.completion.chunk","model":"gpt-test","choices":[],
        "usage":{"prompt_tokens":prompt,"completion_tokens":completion,"total_tokens":prompt + completion}}),
    )
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(n, _)| n.as_str()).collect()
}

fn count(events: &[(String, Value)], name: &str) -> usize {
    events.iter().filter(|(n, _)| n == name).count()
}

fn text(events: &[(String, Value)]) -> String {
    events.iter().filter_map(|(_, e)| e["delta"]["text"].as_str()).collect()
}

fn message_delta(events: &[(String, Value)]) -> &Value {
    let deltas: Vec<&Value> = events
        .iter()
        .filter(|(n, _)| n == "message_delta")
        .map(|(_, e)| e)
        .collect();
    assert_eq!(deltas.len(), 1, "{events:#?}");
    deltas[0]
}

#[test]
fn usage_before_the_finish_reason_does_not_end_the_message() {
    let events = claude_events(&[
        chunk(json!({"role":"assistant","content":"Hello"}), None),
        usage(10, 1),
        chunk(json!({"content":" world"}), None),
        chunk(json!({}), Some("stop")),
        usage(12, 4),
        None,
    ]);
    assert_eq!(
        names(&events),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    assert_eq!(text(&events), "Hello world");
    let delta = message_delta(&events);
    assert_eq!(delta["delta"]["stop_reason"], "end_turn");
    // The trailing usage, not the mid-stream one, is the message's.
    assert_eq!(delta["usage"], json!({"input_tokens":12,"output_tokens":4}));
}

#[test]
fn a_tool_call_after_mid_stream_usage_is_kept() {
    let events = claude_events(&[
        chunk(json!({"role":"assistant","content":"Let me look."}), None),
        usage(10, 2),
        chunk(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":""}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"a\"}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        usage(10, 7),
        None,
    ]);
    let tool = events
        .iter()
        .find(|(n, e)| n == "content_block_start" && e["content_block"]["type"] == "tool_use")
        .map(|(_, e)| e)
        .unwrap_or_else(|| panic!("{events:#?}"));
    assert_eq!(tool["content_block"]["id"], "call_1");
    assert_eq!(tool["content_block"]["name"], "read");
    let input: String = events
        .iter()
        .filter_map(|(_, e)| e["delta"]["partial_json"].as_str())
        .collect();
    assert_eq!(serde_json::from_str::<Value>(&input).unwrap(), json!({"path":"a"}));
    let delta = message_delta(&events);
    assert_eq!(delta["delta"]["stop_reason"], "tool_use");
    assert_eq!(delta["usage"], json!({"input_tokens":10,"output_tokens":7}));
    assert_eq!(count(&events, "message_stop"), 1);
    assert_eq!(names(&events).last(), Some(&"message_stop"));
}

#[test]
fn trailing_usage_after_the_finish_reason_ends_the_message_once() {
    let mut chunks = vec![
        chunk(json!({"role":"assistant","content":"Hi"}), None),
        chunk(json!({}), Some("length")),
        usage(3, 2),
    ];
    // The trailing usage ends the message by itself, before any [DONE].
    let ended = claude_events(&chunks);
    assert_eq!(names(&ended).last(), Some(&"message_stop"), "{ended:#?}");
    let delta = message_delta(&ended);
    assert_eq!(delta["delta"]["stop_reason"], "max_tokens");
    assert_eq!(delta["usage"], json!({"input_tokens":3,"output_tokens":2}));
    // A repeated usage chunk and [DONE] add nothing after it.
    chunks.extend([usage(3, 2), None]);
    assert_eq!(claude_events(&chunks), ended);
}

#[test]
fn done_ends_a_stream_whose_only_usage_came_mid_stream() {
    let events = claude_events(&[
        chunk(json!({"role":"assistant","content":"Hi"}), None),
        usage(5, 1),
        chunk(json!({"content":"!"}), Some("stop")),
        None,
    ]);
    assert_eq!(text(&events), "Hi!");
    let delta = message_delta(&events);
    assert_eq!(delta["delta"]["stop_reason"], "end_turn");
    assert_eq!(delta["usage"], json!({"input_tokens":5,"output_tokens":1}));
    assert_eq!(count(&events, "message_stop"), 1);
}

#[test]
fn a_stream_cut_off_after_mid_stream_usage_does_not_stop_the_message() {
    // No finish reason and no [DONE]: the message stays incomplete.
    let events = claude_events(&[
        chunk(json!({"role":"assistant","content":"partial"}), None),
        usage(10, 5),
    ]);
    assert_eq!(text(&events), "partial");
    assert_eq!(count(&events, "message_delta"), 0, "{events:#?}");
    assert_eq!(count(&events, "message_stop"), 0);
}
