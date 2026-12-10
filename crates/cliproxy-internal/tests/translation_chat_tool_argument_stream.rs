//! Claude tool calls streamed to Chat Completions clients (#240).
//!
//! OpenAI streams a tool call as one delta that opens it (`index`, `id`, `type`,
//! `function.name`, empty `function.arguments`) followed by argument fragments that
//! carry only `index` and `function.arguments`; the client joins the fragments per
//! `index` (OpenAI's "Streaming" guide for function calling). Claude streams a
//! `tool_use` block as `content_block_start`, `input_json_delta` fragments and
//! `content_block_stop`, keyed by block `index` (Anthropic's "Streaming messages").
//! The translator forwards each fragment as it arrives, except for a tool whose
//! property keys were renamed for Claude (#77): its arguments arrive restored, in one
//! fragment at block stop, and a cut-off stream never shows its Claude-side keys.
use cliproxy_internal::format::Format;
use cliproxy_internal::translation::{ResponseCtx, pair};
use serde_json::{Value, json};

fn ctx(request: &[u8]) -> ResponseCtx<'_> {
    ResponseCtx {
        model: "claude-test",
        original_request: request,
        translated_request: b"{}",
        tool_search: false,
    }
}

/// The Chat chunks a Claude stream of `events` becomes, in order. `finish` runs only for
/// a stream the upstream ended.
fn chat_chunks(request: &Value, events: &[Value], ended: bool) -> Vec<Value> {
    let request = request.to_string();
    let pair = pair(Format::OpenAI, Format::Claude).unwrap();
    let mut s = (pair.stream)(&ctx(request.as_bytes()));
    let mut out = vec![];
    for event in events {
        let sse = format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
        out.extend(s.event(sse.as_bytes()).unwrap());
    }
    if ended {
        out.extend(s.finish().unwrap());
    }
    let text: String = out.iter().map(|c| String::from_utf8_lossy(c).into_owned()).collect();
    text.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

/// Each chunk's single tool-call delta, if it has one.
fn tool_deltas(chunks: &[Value]) -> Vec<Value> {
    chunks
        .iter()
        .filter_map(|c| {
            let calls = c["choices"][0]["delta"]["tool_calls"].as_array()?;
            assert_eq!(calls.len(), 1, "{c}");
            Some(calls[0].clone())
        })
        .collect()
}

/// The arguments the client joins for tool-call `index`.
fn joined(deltas: &[Value], index: i64) -> String {
    deltas
        .iter()
        .filter(|d| d["index"] == index)
        .filter_map(|d| d["function"]["arguments"].as_str())
        .collect()
}

fn message_start() -> Value {
    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}})
}

fn tool_start(index: i64, id: &str, name: &str) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})
}

fn fragment(index: i64, partial: &str) -> Value {
    json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":partial}})
}

fn block_stop(index: i64) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn tool_use_end() -> [Value; 2] {
    [
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":9}}),
        json!({"type":"message_stop"}),
    ]
}

/// The opening delta OpenAI documents: identity, type, name and empty arguments.
fn opening(index: i64, id: &str, name: &str) -> Value {
    json!({"index":index,"id":id,"type":"function","function":{"name":name,"arguments":""}})
}

fn argument(index: i64, arguments: &str) -> Value {
    json!({"index":index,"function":{"arguments":arguments}})
}

fn plain_request() -> Value {
    json!({"stream":true,"tools":[
        {"type":"function","function":{"name":"read","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}},
        {"type":"function","function":{"name":"list","parameters":{"type":"object","properties":{"dir":{"type":"string"}}}}}
    ]})
}

/// `not[labels]` is outside Claude's property-key pattern, so the request names it
/// `not_labels_` and the call is restored to the client's key.
fn renamed_request() -> Value {
    json!({"stream":true,"tools":[
        {"type":"function","function":{"name":"search","parameters":{"type":"object","properties":{
            "not[labels]":{"type":"string"},"state":{"type":"string"}}}}},
        {"type":"function","function":{"name":"read","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}
    ]})
}

#[test]
fn arguments_stream_in_order_after_the_opening_delta() {
    // Text, then a call whose fragments include an escape split across fragments'
    // values, then the stop.
    let mut events = vec![
        message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Reading."}}),
        block_stop(0),
        tool_start(1, "toolu_r", "read"),
        fragment(1, ""),
        fragment(1, "{\"path\": \"a\\\"b"),
        fragment(1, "\\u00e9.txt\"}"),
        block_stop(1),
    ];
    events.extend(tool_use_end());
    let chunks = chat_chunks(&plain_request(), &events, true);

    let kinds: Vec<&str> = chunks
        .iter()
        .filter_map(|c| {
            let delta = &c["choices"][0]["delta"];
            if delta["content"].is_string() {
                Some("text")
            } else if delta["tool_calls"].is_array() {
                Some("tool")
            } else if c["choices"][0]["finish_reason"].is_string() {
                Some("finish")
            } else {
                None
            }
        })
        .collect();
    assert_eq!(kinds, ["text", "tool", "tool", "tool", "finish"], "{chunks:#?}");
    // The empty first fragment is not forwarded; each other fragment is its own delta,
    // and nothing follows the last one at block stop.
    assert_eq!(
        tool_deltas(&chunks),
        [
            opening(0, "toolu_r", "read"),
            argument(0, "{\"path\": \"a\\\"b"),
            argument(0, "\\u00e9.txt\"}"),
        ]
    );
    assert_eq!(joined(&tool_deltas(&chunks), 0), "{\"path\": \"a\\\"b\\u00e9.txt\"}");
    let finish: Vec<&Value> = chunks.iter().map(|c| &c["choices"][0]["finish_reason"]).collect();
    assert_eq!(finish.iter().filter(|f| f.is_string()).count(), 1);
    assert_eq!(*finish.iter().find(|f| f.is_string()).unwrap(), "tool_calls");
}

#[test]
fn interleaved_calls_keep_their_own_index() {
    let mut events = vec![
        message_start(),
        tool_start(0, "toolu_r", "read"),
        tool_start(1, "toolu_l", "list"),
        fragment(1, "{\"dir\":"),
        fragment(0, "{\"path\":"),
        fragment(1, "\"src\"}"),
        fragment(0, "\"x\"}"),
        block_stop(1),
        block_stop(0),
    ];
    events.extend(tool_use_end());
    let deltas = tool_deltas(&chat_chunks(&plain_request(), &events, true));
    assert_eq!(
        deltas,
        [
            opening(0, "toolu_r", "read"),
            opening(1, "toolu_l", "list"),
            argument(1, "{\"dir\":"),
            argument(0, "{\"path\":"),
            argument(1, "\"src\"}"),
            argument(0, "\"x\"}"),
        ]
    );
}

#[test]
fn a_call_without_arguments_gets_an_empty_object_at_block_stop() {
    for fragments in [vec![], vec![fragment(0, "")]] {
        let mut events = vec![message_start(), tool_start(0, "toolu_r", "read")];
        events.extend(fragments);
        events.push(block_stop(0));
        events.extend(tool_use_end());
        let deltas = tool_deltas(&chat_chunks(&plain_request(), &events, true));
        assert_eq!(deltas, [opening(0, "toolu_r", "read"), argument(0, "{}")]);
    }
}

#[test]
fn a_renamed_tool_arrives_restored_at_block_stop() {
    // `read` keeps streaming while `search`, whose key was renamed, waits for its stop.
    let mut events = vec![
        message_start(),
        tool_start(0, "toolu_s", "search"),
        fragment(0, "{\"not_labels_\":"),
        tool_start(1, "toolu_r", "read"),
        fragment(1, "{\"path\":\"x\"}"),
        fragment(0, " \"bug\", \"state\": \"opened\"}"),
        block_stop(1),
        block_stop(0),
    ];
    events.extend(tool_use_end());
    let deltas = tool_deltas(&chat_chunks(&renamed_request(), &events, true));
    assert_eq!(deltas.len(), 4, "{deltas:#?}");
    assert_eq!(deltas[0], opening(0, "toolu_s", "search"));
    assert_eq!(deltas[1], opening(1, "toolu_r", "read"));
    assert_eq!(deltas[2], argument(1, "{\"path\":\"x\"}"));
    assert_eq!(deltas[3]["index"], 0);
    assert_eq!(deltas[3].as_object().unwrap().len(), 2, "{}", deltas[3]);
    let search: Value = serde_json::from_str(&joined(&deltas, 0)).unwrap();
    assert_eq!(search, json!({"not[labels]":"bug","state":"opened"}));
}

#[test]
fn a_renamed_tool_without_arguments_gets_an_empty_object() {
    let mut events = vec![message_start(), tool_start(0, "toolu_s", "search"), block_stop(0)];
    events.extend(tool_use_end());
    let deltas = tool_deltas(&chat_chunks(&renamed_request(), &events, true));
    assert_eq!(deltas, [opening(0, "toolu_s", "search"), argument(0, "{}")]);
}

#[test]
fn a_cut_off_stream_keeps_what_was_sent_and_never_shows_claude_keys() {
    // The upstream stops mid-call: no block stop, message_delta or message_stop.
    let events = vec![
        message_start(),
        tool_start(0, "toolu_r", "read"),
        fragment(0, "{\"path\":"),
        tool_start(1, "toolu_s", "search"),
        fragment(1, "{\"not_labels_\":\"bug\""),
    ];
    let chunks = chat_chunks(&renamed_request(), &events, false);
    let deltas = tool_deltas(&chunks);
    assert_eq!(
        deltas,
        [
            opening(0, "toolu_r", "read"),
            argument(0, "{\"path\":"),
            opening(1, "toolu_s", "search"),
        ]
    );
    assert!(
        chunks.iter().all(|c| c["choices"][0]["finish_reason"].is_null()),
        "{chunks:#?}"
    );
    assert!(!serde_json::to_string(&chunks).unwrap().contains("not_labels_"));
}
