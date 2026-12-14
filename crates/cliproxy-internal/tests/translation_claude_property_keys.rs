//! Tool property keys Claude rejects on the translated routes into Claude (#77).
//!
//! Claude refuses a request whose tool `input_schema` declares a property key outside
//! `^[a-zA-Z0-9_.-]{1,64}$` (`400 tools.N.custom.input_schema.properties: Property keys
//! should match pattern ...`). Codex sends GitLab MCP tools with keys such as
//! `not[labels]` on every turn, so one such tool fails the whole conversation. The
//! Responses and Chat Completions translators rename each rejected key in the schema
//! they send and in replayed tool calls, and restore the client's keys in the tool calls
//! Claude returns, buffered and streamed.
use cliproxy_internal::format::Format;
use cliproxy_internal::translation::{RequestCtx, ResponseCtx, pair, translate_request};
use serde_json::{Value, json};

const CTX: RequestCtx<'static> = RequestCtx {
    registry: None,
    model: "claude-opus-5-5",
    stream: true,
    tool_search: false,
    system_turns: false,
};

fn accepted(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Every key of every `properties` object in `schema`, in any position.
fn property_keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "properties"
                    && let Some(props) = child.as_object()
                {
                    out.extend(props.keys().cloned());
                }
                property_keys(child, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|i| property_keys(i, out)),
        _ => {}
    }
}

/// The GitLab-style schema from router-for-me/CLIProxyAPI#7389, with nesting.
fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "not[labels]": {"type": "string", "description": "Exclude labels"},
            "labels": {"type": "string"},
            "filter": {
                "type": "object",
                "properties": {"author username": {"type": "string"}, "state": {"type": "string"}},
                "required": ["author username"]
            },
            "pages": {"type": "array", "items": {"type": "object", "properties": {"page[size]": {"type": "integer"}}}}
        },
        "required": ["not[labels]"]
    })
}

fn responses_request() -> Vec<u8> {
    json!({
        "model": "claude-opus-5-5",
        "stream": true,
        "tools": [
            {"type": "function", "name": "list_merge_requests", "parameters": schema()},
            {"type": "function", "name": "plain", "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}
        ],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "list_merge_requests",
             "arguments": "{\"not[labels]\":\"bug\",\"labels\":\"x\",\"filter\":{\"author username\":\"zak\"},\"pages\":[{\"page[size]\":5}]}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "[]"}
        ]
    })
    .to_string()
    .into_bytes()
}

fn chat_request() -> Vec<u8> {
    json!({
        "model": "claude-opus-5-5",
        "stream": true,
        "tools": [{"type": "function", "function": {"name": "list_merge_requests", "parameters": schema()}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "list_merge_requests", "arguments": "{\"not[labels]\":\"bug\",\"filter\":{\"author username\":\"zak\"}}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "[]"}
        ]
    })
    .to_string()
    .into_bytes()
}

fn translate(client: Format, body: &[u8]) -> Value {
    let out = translate_request(client, Format::Claude, &CTX, body).unwrap();
    serde_json::from_slice(&out).unwrap()
}

fn claude_tool<'a>(out: &'a Value, name: &str) -> &'a Value {
    out["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap()
}

fn tool_use_input(out: &Value) -> &Value {
    out["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_use")
        .map(|b| &b["input"])
        .unwrap()
}

fn assert_renamed_schema(out: &Value) {
    let schema = &claude_tool(out, "list_merge_requests")["input_schema"];
    let mut keys = vec![];
    property_keys(schema, &mut keys);
    assert!(keys.iter().all(|k| accepted(k)), "{keys:?} in {schema}");
    assert_eq!(schema["properties"]["not_labels_"]["description"], "Exclude labels");
    assert_eq!(schema["properties"]["labels"], json!({"type": "string"}));
    assert_eq!(schema["required"], json!(["not_labels_"]));
    let filter = &schema["properties"]["filter"];
    assert_eq!(filter["properties"]["author_username"], json!({"type": "string"}));
    assert_eq!(filter["required"], json!(["author_username"]));
    assert_eq!(
        schema["properties"]["pages"]["items"]["properties"]["page_size_"],
        json!({"type": "integer"})
    );
}

#[test]
fn responses_request_renames_rejected_keys_in_schema_and_history() {
    let out = translate(Format::OpenAIResponse, &responses_request());
    assert_renamed_schema(&out);
    // A tool Claude accepts keeps its schema.
    assert_eq!(
        claude_tool(&out, "plain")["input_schema"],
        json!({"type": "object", "properties": {"q": {"type": "string"}}})
    );
    assert_eq!(
        tool_use_input(&out),
        &json!({"not_labels_": "bug", "labels": "x", "filter": {"author_username": "zak"}, "pages": [{"page_size_": 5}]})
    );
}

#[test]
fn chat_request_renames_rejected_keys_in_schema_and_history() {
    let out = translate(Format::OpenAI, &chat_request());
    assert_renamed_schema(&out);
    assert_eq!(
        tool_use_input(&out),
        &json!({"not_labels_": "bug", "filter": {"author_username": "zak"}})
    );
}

#[test]
fn renamed_keys_avoid_every_declared_key() {
    let body = json!({
        "model": "m",
        "tools": [{"type": "function", "name": "t", "parameters": {"type": "object", "properties": {
            "a[b]": {"type": "string"},
            "a_b_": {"type": "string"},
            "nested": {"type": "object", "properties": {"a_b__2": {"type": "string"}, "a(b)": {"type": "string"}}}
        }}}],
        "input": "hi"
    })
    .to_string();
    let out = translate(Format::OpenAIResponse, body.as_bytes());
    let schema = &claude_tool(&out, "t")["input_schema"];
    let mut keys = vec![];
    property_keys(schema, &mut keys);
    keys.sort();
    // a[b] and a(b) both sanitize to a_b_, which is declared, as is a_b__2.
    assert_eq!(keys, ["a_b_", "a_b__2", "a_b__3", "a_b__4", "nested"], "{schema}");
    assert!(keys.iter().all(|k| accepted(k)));

    // The client sees exactly its own keys back.
    let claude = claude_answer(
        json!({"a_b__3": 1, "a_b_": 2, "nested": {"a_b__2": 3, "a_b__4": 4}}),
        "t",
    );
    let answer = non_stream(Format::OpenAIResponse, body.as_bytes(), &claude);
    let args = parse_args(&responses_function_call(&answer)["arguments"]);
    assert_eq!(args, json!({"a[b]": 1, "a_b_": 2, "nested": {"a_b__2": 3, "a(b)": 4}}));
}

#[test]
fn long_and_non_ascii_keys_become_valid() {
    let long = "x".repeat(70);
    let body = json!({
        "model": "m",
        "tools": [{"type": "function", "name": "t", "parameters": {"type": "object", "properties": {
            long.clone(): {"type": "string"}, "": {"type": "string"}, "größe": {"type": "string"}
        }}}],
        "input": "hi"
    })
    .to_string();
    let out = translate(Format::OpenAIResponse, body.as_bytes());
    let mut keys = vec![];
    property_keys(&claude_tool(&out, "t")["input_schema"], &mut keys);
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|k| accepted(k)), "{keys:?}");
}

// --- responses ---

fn response_ctx(request: &[u8]) -> ResponseCtx<'_> {
    ResponseCtx {
        model: "claude-opus-5-5",
        original_request: request,
        translated_request: b"{}",
        tool_search: false,
    }
}

/// A Claude answer that calls `name` with `input`, streamed in fragments that split the
/// renamed keys.
fn claude_events(input: &Value, name: &str) -> Vec<Value> {
    claude_text_events(&input.to_string(), name)
}

/// [`claude_events`] for arguments spelled as `text`.
fn claude_text_events(text: &str, name: &str) -> Vec<Value> {
    let (a, b) = text.split_at(text.len() / 2);
    let (a1, a2) = a.split_at(a.len() / 2);
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"m","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":name,"input":{}}}),
    ];
    for part in [a1, a2, b] {
        events.push(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":part}}),
        );
    }
    events.extend([
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}),
        json!({"type":"message_stop"}),
    ]);
    events
}

fn sse(events: &[Value]) -> Vec<Vec<u8>> {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()).into_bytes())
        .collect()
}

fn claude_answer(input: Value, name: &str) -> Vec<u8> {
    sse(&claude_events(&input, name)).concat()
}

fn stream(client: Format, request: &[u8], events: &[Value]) -> Vec<Value> {
    let pair = pair(client, Format::Claude).unwrap();
    let mut s = (pair.stream)(&response_ctx(request));
    let mut chunks = vec![];
    for event in sse(events) {
        chunks.extend(s.event(&event).unwrap());
    }
    chunks.extend(s.finish().unwrap());
    let text: String = chunks.iter().map(|c| String::from_utf8_lossy(c).into_owned()).collect();
    text.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

fn non_stream(client: Format, request: &[u8], body: &[u8]) -> Value {
    let pair = pair(client, Format::Claude).unwrap();
    serde_json::from_slice(&(pair.non_stream)(&response_ctx(request), body).unwrap()).unwrap()
}

fn responses_function_call(body: &Value) -> &Value {
    body["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap()
}

fn renamed_input() -> Value {
    json!({"not_labels_": "bug", "filter": {"author_username": "zak", "state": "opened"}, "pages": [{"page_size_": 5}], "note": "not_labels_"})
}

fn restored_input() -> Value {
    json!({"not[labels]": "bug", "filter": {"author username": "zak", "state": "opened"}, "pages": [{"page[size]": 5}], "note": "not_labels_"})
}

fn parse_args(raw: &Value) -> Value {
    serde_json::from_str(raw.as_str().unwrap()).unwrap()
}

#[test]
fn responses_buffered_call_restores_client_keys() {
    let body = non_stream(
        Format::OpenAIResponse,
        &responses_request(),
        &claude_answer(renamed_input(), "list_merge_requests"),
    );
    let item = responses_function_call(&body);
    assert_eq!(item["name"], "list_merge_requests");
    assert_eq!(parse_args(&item["arguments"]), restored_input(), "{body}");
}

#[test]
fn responses_stream_restores_client_keys() {
    let events = stream(
        Format::OpenAIResponse,
        &responses_request(),
        &claude_events(&renamed_input(), "list_merge_requests"),
    );
    let deltas: String = events
        .iter()
        .filter(|e| e["type"] == "response.function_call_arguments.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&deltas).unwrap(),
        restored_input(),
        "{events:?}"
    );
    let done = events
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.done")
        .unwrap();
    assert_eq!(parse_args(&done["arguments"]), restored_input());
    let item = events
        .iter()
        .find(|e| e["type"] == "response.output_item.done")
        .unwrap();
    assert_eq!(parse_args(&item["item"]["arguments"]), restored_input());
    let completed = events.iter().find(|e| e["type"] == "response.completed").unwrap();
    assert_eq!(
        parse_args(&responses_function_call(&completed["response"])["arguments"]),
        restored_input()
    );
}

#[test]
fn responses_stream_keeps_incremental_deltas_for_accepted_tools() {
    let input = json!({"q": "abc"});
    let events = stream(
        Format::OpenAIResponse,
        &responses_request(),
        &claude_events(&input, "plain"),
    );
    let deltas: Vec<&str> = events
        .iter()
        .filter(|e| e["type"] == "response.function_call_arguments.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas.len(), 3, "{deltas:?}");
    assert_eq!(deltas.concat(), input.to_string());
}

fn chat_call(chunks: &[Value]) -> (String, String) {
    let mut name = String::new();
    let mut args = String::new();
    for chunk in chunks {
        for call in chunk["choices"][0]["delta"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            name += call["function"]["name"].as_str().unwrap_or_default();
            args += call["function"]["arguments"].as_str().unwrap_or_default();
        }
    }
    (name, args)
}

#[test]
fn chat_stream_and_buffered_calls_restore_client_keys() {
    let chunks = stream(
        Format::OpenAI,
        &chat_request(),
        &claude_events(&renamed_input(), "list_merge_requests"),
    );
    let (name, args) = chat_call(&chunks);
    assert_eq!(name, "list_merge_requests");
    assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), restored_input());

    let body = non_stream(
        Format::OpenAI,
        &chat_request(),
        &claude_answer(renamed_input(), "list_merge_requests"),
    );
    let call = &body["choices"][0]["message"]["tool_calls"][0];
    assert_eq!(parse_args(&call["function"]["arguments"]), restored_input(), "{body}");
}

/// Codex declares MCP tools as namespace children and replays their calls with the
/// namespace.
#[test]
fn responses_namespaced_mcp_tool_round_trips() {
    let request = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "namespace", "name": "mcp__gitlab__", "tools": [
            {"type": "function", "name": "list_merge_requests", "parameters": schema()}
        ]}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "namespace": "mcp__gitlab__", "name": "list_merge_requests",
             "arguments": "{\"not[labels]\":\"bug\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "[]"}
        ]
    })
    .to_string()
    .into_bytes();
    let out = translate(Format::OpenAIResponse, &request);
    let tool = &out["tools"][0];
    let claude_name = tool["name"].as_str().unwrap().to_owned();
    assert_eq!(tool["input_schema"]["required"], json!(["not_labels_"]), "{tool}");
    assert_eq!(tool_use_input(&out), &json!({"not_labels_": "bug"}));

    let body = non_stream(
        Format::OpenAIResponse,
        &request,
        &claude_answer(renamed_input(), &claude_name),
    );
    let item = responses_function_call(&body);
    assert_eq!(item["namespace"], "mcp__gitlab__", "{item}");
    assert_eq!(item["name"], "list_merge_requests");
    assert_eq!(parse_args(&item["arguments"]), restored_input());
}

/// Valid arguments with leading whitespace are restored on every path.
#[test]
fn whitespace_before_arguments_does_not_skip_restoration() {
    let text = format!(" \n{}", renamed_input());
    let events = claude_text_events(&text, "list_merge_requests");
    let body = sse(&events).concat();

    let answer = non_stream(Format::OpenAIResponse, &responses_request(), &body);
    assert_eq!(
        parse_args(&responses_function_call(&answer)["arguments"]),
        restored_input()
    );
    let streamed = stream(Format::OpenAIResponse, &responses_request(), &events);
    let done = streamed
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.done")
        .unwrap();
    assert_eq!(parse_args(&done["arguments"]), restored_input());

    let answer = non_stream(Format::OpenAI, &chat_request(), &body);
    let call = &answer["choices"][0]["message"]["tool_calls"][0];
    assert_eq!(parse_args(&call["function"]["arguments"]), restored_input());
    let (_, args) = chat_call(&stream(Format::OpenAI, &chat_request(), &events));
    assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), restored_input());
}

// --- free-form data (#195) ---

/// The issue's schema: a declared key Claude rejects next to a free-form map, plus a
/// discriminated union whose `b` branch makes `event.body` free-form. (A union at the
/// schema root is folded into its properties before renaming.)
fn opaque_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x y": {"type": "string"},
            "data": {"type": "object", "additionalProperties": true},
            "event": {
                "type": "object",
                "properties": {"kind": {"type": "string"}, "body": {"type": "object"}},
                "oneOf": [
                    {"properties": {"kind": {"const": "a"}, "body": {"properties": {"x y": {"type": "integer"}}}}},
                    {"properties": {"kind": {"const": "b"}, "body": {"additionalProperties": true}}}
                ]
            }
        }
    })
}

/// Arguments in the client's spelling, and in Claude's: only declared positions differ.
fn opaque_client_args() -> Value {
    json!({"x y": "declared", "data": {"x y": "kept", "x_y": "opaque", "n": [{"x_y": 1}]}, "event": {"kind": "b", "body": {"x_y": "opaque"}}})
}

fn opaque_claude_args() -> Value {
    json!({"x_y": "declared", "data": {"x y": "kept", "x_y": "opaque", "n": [{"x_y": 1}]}, "event": {"kind": "b", "body": {"x_y": "opaque"}}})
}

fn opaque_branch_a() -> (Value, Value) {
    (
        json!({"event": {"kind": "a", "body": {"x y": 1}}, "data": {"x_y": 2}}),
        json!({"event": {"kind": "a", "body": {"x_y": 1}}, "data": {"x_y": 2}}),
    )
}

fn opaque_chat_request(history: &Value) -> Vec<u8> {
    json!({
        "model": "claude-opus-5-5",
        "stream": true,
        "tools": [{"type": "function", "function": {"name": "f", "parameters": opaque_schema()}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "f", "arguments": history.to_string()}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]
    })
    .to_string()
    .into_bytes()
}

fn opaque_responses_request(history: &Value) -> Vec<u8> {
    json!({
        "model": "claude-opus-5-5",
        "stream": true,
        "tools": [{"type": "function", "name": "f", "parameters": opaque_schema()}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": history.to_string()},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]
    })
    .to_string()
    .into_bytes()
}

/// The arguments each translated client receives for a Claude call with `input`:
/// Chat buffered, Chat streamed, Responses buffered, Responses streamed.
fn client_arguments(input: &Value) -> Vec<(&'static str, Value)> {
    let chat = opaque_chat_request(&json!({}));
    let responses = opaque_responses_request(&json!({}));
    let events = claude_events(input, "f");
    let body = sse(&events).concat();

    let answer = non_stream(Format::OpenAI, &chat, &body);
    let chat_buffered = parse_args(&answer["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]);
    let (_, args) = chat_call(&stream(Format::OpenAI, &chat, &events));
    let chat_streamed = serde_json::from_str(&args).unwrap();

    let answer = non_stream(Format::OpenAIResponse, &responses, &body);
    let responses_buffered = parse_args(&responses_function_call(&answer)["arguments"]);
    let streamed = stream(Format::OpenAIResponse, &responses, &events);
    let done = streamed
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.done")
        .unwrap();
    let responses_streamed = parse_args(&done["arguments"]);
    let deltas: String = streamed
        .iter()
        .filter(|e| e["type"] == "response.function_call_arguments.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    let responses_deltas = serde_json::from_str(&deltas).unwrap();

    vec![
        ("chat buffered", chat_buffered),
        ("chat streamed", chat_streamed),
        ("responses buffered", responses_buffered),
        ("responses streamed", responses_streamed),
        ("responses deltas", responses_deltas),
    ]
}

#[test]
fn returned_calls_keep_free_form_keys() {
    for (path, args) in client_arguments(&opaque_claude_args()) {
        assert_eq!(args, opaque_client_args(), "{path}");
    }
    let (client, claude) = opaque_branch_a();
    for (path, args) in client_arguments(&claude) {
        assert_eq!(args, client, "{path}");
    }
}

#[test]
fn replayed_calls_keep_free_form_keys() {
    let (client, claude) = opaque_branch_a();
    for (history, expected) in [(opaque_client_args(), opaque_claude_args()), (client, claude)] {
        let out = translate(Format::OpenAI, &opaque_chat_request(&history));
        assert_eq!(tool_use_input(&out), &expected, "chat");
        let out = translate(Format::OpenAIResponse, &opaque_responses_request(&history));
        assert_eq!(tool_use_input(&out), &expected, "responses");
    }
}

/// Keys under a local `$ref` are declared where the reference points them, as before.
#[test]
fn referenced_definitions_still_rename_arguments() {
    let request = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "parameters": {
            "type": "object",
            "$defs": {"page": {"type": "object", "properties": {"page[size]": {"type": "integer"}}}},
            "properties": {"pages": {"type": "array", "items": {"$ref": "#/$defs/page"}}}
        }}}],
        "messages": [{"role": "user", "content": "hi"}]
    })
    .to_string();
    let answer = non_stream(
        Format::OpenAI,
        request.as_bytes(),
        &claude_answer(json!({"pages": [{"page_size_": 5}]}), "f"),
    );
    let args = parse_args(&answer["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]);
    assert_eq!(args, json!({"pages": [{"page[size]": 5}]}));
}

/// A local `$ref` into a renamed property still resolves after the rename (#196).
/// `~1` is the JSON Pointer escape for `/`.
#[test]
fn local_refs_into_renamed_properties_still_resolve() {
    let parameters = json!({"type": "object", "properties": {
        "x/y": {"type": "string"},
        "copy": {"$ref": "#/properties/x~1y"},
        "defs": {"$ref": "#/$defs/x~1y"}
    }, "$defs": {"x/y": {"type": "integer"}}});
    let responses = json!({"model": "m", "input": "hi",
        "tools": [{"type": "function", "name": "t", "parameters": parameters}]})
    .to_string();
    let chat = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "t", "parameters": parameters}}]})
    .to_string();
    for (client, body) in [(Format::OpenAIResponse, responses), (Format::OpenAI, chat)] {
        let out = translate(client, body.as_bytes());
        let schema = &claude_tool(&out, "t")["input_schema"];
        let copy = schema["properties"]["copy"]["$ref"].as_str().unwrap();
        assert_eq!(copy, "#/properties/x_y", "{client:?}: {schema}");
        assert_eq!(schema.pointer(&copy[1..]), Some(&json!({"type": "string"})));
        // `$defs` names are not property keys, so that reference keeps its bytes.
        let defs = schema["properties"]["defs"]["$ref"].as_str().unwrap();
        assert_eq!(defs, "#/$defs/x~1y");
        assert_eq!(schema.pointer(&defs[1..]), Some(&json!({"type": "integer"})));
    }
}

/// A reference into an embedded `$id` resource from another schema node resolves the
/// resource's URI against the document's base and still resolves after the rename.
#[test]
fn refs_into_embedded_resources_still_resolve() {
    let parameters = json!({"$id": "https://example.com/root.json",
    "$defs": {"child": {"$id": "child.json", "properties": {"x/y": {"type": "string"}}}},
    "properties": {
        "copy": {"$ref": "child.json#/properties/x~1y"},
        "external": {"$ref": "https://other.example/child.json#/properties/x~1y"},
        "anchor": {"$ref": "child.json#x"}
    }});
    let responses = json!({"model": "m", "input": "hi",
        "tools": [{"type": "function", "name": "t", "parameters": parameters}]})
    .to_string();
    let chat = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "t", "parameters": parameters}}]})
    .to_string();
    for (client, body) in [(Format::OpenAIResponse, responses), (Format::OpenAI, chat)] {
        let out = translate(client, body.as_bytes());
        let schema = &claude_tool(&out, "t")["input_schema"];
        let props = &schema["properties"];
        assert_eq!(
            props["copy"]["$ref"], "child.json#/properties/x_y",
            "{client:?}: {schema}"
        );
        assert_eq!(
            schema["$defs"]["child"].pointer("/properties/x_y"),
            Some(&json!({"type": "string"}))
        );
        assert_eq!(
            props["external"]["$ref"],
            "https://other.example/child.json#/properties/x~1y"
        );
        assert_eq!(props["anchor"]["$ref"], "child.json#x");
    }
}

/// Chat and Responses requests declaring tool `f` with `parameters` and replaying one
/// call with `history`.
fn requests(parameters: &Value, history: &Value) -> [(Format, Vec<u8>); 2] {
    let chat = json!({"model": "claude-opus-5-5", "stream": true,
    "tools": [{"type": "function", "function": {"name": "f", "parameters": parameters}}],
    "messages": [
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
         "function": {"name": "f", "arguments": history.to_string()}}]},
        {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
    ]});
    let responses = json!({"model": "claude-opus-5-5", "stream": true,
    "tools": [{"type": "function", "name": "f", "parameters": parameters}],
    "input": [
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
        {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": history.to_string()},
        {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
    ]});
    [
        (Format::OpenAI, chat.to_string().into_bytes()),
        (Format::OpenAIResponse, responses.to_string().into_bytes()),
    ]
}

/// Replayed `client` arguments reach Claude as `claude`, and a Claude call with `claude`
/// reaches each client, buffered and streamed, as `client`.
fn assert_maps(parameters: &Value, client: &Value, claude: &Value) {
    let events = claude_events(claude, "f");
    let body = sse(&events).concat();
    for (format, request) in requests(parameters, client) {
        assert_eq!(
            tool_use_input(&translate(format, &request)),
            claude,
            "{format:?} history"
        );
        let (buffered, streamed) = match format {
            Format::OpenAI => {
                let answer = non_stream(format, &request, &body);
                let (_, args) = chat_call(&stream(format, &request, &events));
                (
                    parse_args(&answer["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]),
                    serde_json::from_str(&args).unwrap(),
                )
            }
            _ => {
                let answer = non_stream(format, &request, &body);
                let streamed = stream(format, &request, &events);
                let done = streamed
                    .iter()
                    .find(|e| e["type"] == "response.function_call_arguments.done")
                    .unwrap();
                (
                    parse_args(&responses_function_call(&answer)["arguments"]),
                    parse_args(&done["arguments"]),
                )
            }
        };
        assert_eq!(&buffered, client, "{format:?} buffered");
        assert_eq!(&streamed, client, "{format:?} streamed");
    }
}

/// Arguments under a reference to a static anchor, or to an embedded `$id` resource, are
/// renamed where the target declares them (#196).
#[test]
fn references_by_anchor_and_id_rename_arguments() {
    let anchored = json!({"$defs": {"item": {"$anchor": "item", "type": "object",
        "properties": {"x y": {"type": "string"}}}},
        "type": "object", "properties": {"copy": {"$ref": "#item"}}});
    assert_maps(
        &anchored,
        &json!({"copy": {"x y": "a"}}),
        &json!({"copy": {"x_y": "a"}}),
    );
    let embedded = json!({"$id": "https://example.com/root.json",
        "$defs": {"child": {"$id": "child.json", "type": "object", "properties": {"x/y": {"type": "string"}}}},
        "type": "object", "properties": {"copy": {"$ref": "child.json"}, "other": {"$ref": "other.json"}}});
    assert_maps(
        &embedded,
        &json!({"copy": {"x/y": "a"}, "other": {"x/y": "b"}}),
        &json!({"copy": {"x_y": "a"}, "other": {"x/y": "b"}}),
    );
}

/// A schema that may resolve a reference through dynamic scope is declined as a whole.
#[test]
fn dynamic_scope_schemas_are_left_as_sent() {
    assert_left_as_sent(
        json!({"$dynamicAnchor": "node", "type": "object", "properties": {
            "a b": {"type": "string"}, "kids": {"type": "array", "items": {"$dynamicRef": "#node"}}}}),
        json!({"a b": "x", "kids": [{"a b": "y"}]}),
    );
    assert_left_as_sent(
        json!({"$recursiveAnchor": true, "type": "object", "properties": {
            "a b": {"type": "string"}, "kids": {"type": "array", "items": {"$recursiveRef": "#"}}}}),
        json!({"a b": "x", "kids": [{"a b": "y"}]}),
    );
}

/// A schema past the subschema cap (512) is declined as a whole: the schema, replayed
/// arguments and returned arguments all keep the client's spelling, never a mix.
#[test]
fn schemas_past_the_node_cap_are_left_as_sent() {
    let branches = vec![json!({"additionalProperties": {}}); 300];
    let schema = json!({"type": "object", "properties": {"p": {"properties": {"x y": {}}, "allOf": branches}}});
    let args = json!({"p": {"x y": 1, "x_y": 2}});
    let chat = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "parameters": schema}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "f", "arguments": args.to_string()}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]
    })
    .to_string();
    let responses = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "name": "f", "parameters": schema}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": args.to_string()},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]
    })
    .to_string();
    for (format, body) in [(Format::OpenAI, &chat), (Format::OpenAIResponse, &responses)] {
        let out = translate(format, body.as_bytes());
        let sent = &claude_tool(&out, "f")["input_schema"];
        assert_eq!(sent["properties"]["p"]["properties"], json!({"x y": {}}), "{format:?}");
        assert_eq!(tool_use_input(&out), &args, "{format:?}");
    }
    let answer = claude_answer(args.clone(), "f");
    let body = non_stream(Format::OpenAI, chat.as_bytes(), &answer);
    assert_eq!(
        parse_args(&body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]),
        args
    );
    let body = non_stream(Format::OpenAIResponse, responses.as_bytes(), &answer);
    assert_eq!(parse_args(&responses_function_call(&body)["arguments"]), args);
}

/// A pattern that would match the generated name but not the client's key
/// (`^x_y$`) declines the tool as a whole, on both formats: renaming `x y` would put
/// `{"free":1}` under that pattern's `required`/`additionalProperties: false`.
#[test]
fn patterns_that_change_applicability_leave_the_tool_as_sent() {
    let schema = json!({"type": "object", "properties": {"p": {
        "properties": {"x y": {"type": "object"}},
        "patternProperties": {"^x_y$": {"properties": {"a b": {}}, "required": ["a b"], "additionalProperties": false}}
    }}});
    let args = json!({"p": {"x y": {"free": 1}}});
    let chat = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "parameters": schema}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "f", "arguments": args.to_string()}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]
    })
    .to_string();
    let responses = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "name": "f", "parameters": schema}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": args.to_string()},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]
    })
    .to_string();
    for (format, body) in [(Format::OpenAI, &chat), (Format::OpenAIResponse, &responses)] {
        let out = translate(format, body.as_bytes());
        let sent = &claude_tool(&out, "f")["input_schema"];
        assert_eq!(sent["properties"]["p"], schema["properties"]["p"], "{format:?}");
        assert_eq!(tool_use_input(&out), &args, "{format:?}");
    }
    let answer = claude_answer(args.clone(), "f");
    let body = non_stream(Format::OpenAI, chat.as_bytes(), &answer);
    assert_eq!(
        parse_args(&body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]),
        args
    );
    let body = non_stream(Format::OpenAIResponse, responses.as_bytes(), &answer);
    assert_eq!(parse_args(&responses_function_call(&body)["arguments"]), args);
}

/// A declined tool: on Chat and Responses, the schema Claude receives, the replayed
/// arguments and the returned arguments all keep the client's spelling.
fn assert_left_as_sent(schema: Value, args: Value) {
    let chat = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "parameters": schema}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "f", "arguments": args.to_string()}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]
    })
    .to_string();
    let responses = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "name": "f", "parameters": schema}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": args.to_string()},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]
    })
    .to_string();
    for (format, body) in [(Format::OpenAI, &chat), (Format::OpenAIResponse, &responses)] {
        let out = translate(format, body.as_bytes());
        let sent = &claude_tool(&out, "f")["input_schema"];
        assert_eq!(sent["properties"], schema["properties"], "{format:?}");
        assert_eq!(tool_use_input(&out), &args, "{format:?}");
    }
    let answer = claude_answer(args.clone(), "f");
    let body = non_stream(Format::OpenAI, chat.as_bytes(), &answer);
    assert_eq!(
        parse_args(&body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]),
        args
    );
    let body = non_stream(Format::OpenAIResponse, responses.as_bytes(), &answer);
    assert_eq!(parse_args(&responses_function_call(&body)["arguments"]), args);
}

/// `[{"kind key":"a"},{"kind key":"b"}]` is valid under `maxContains: 1`; renaming the
/// key only in the matching element would let the other match too.
#[test]
fn contains_naming_a_renamed_key_leaves_the_tool_as_sent() {
    assert_left_as_sent(
        json!({"type": "object", "properties": {"list": {"type": "array", "maxContains": 1,
            "contains": {"properties": {"kind key": {"const": "a"}}}}}}),
        json!({"list": [{"kind key": "a"}, {"kind key": "b"}]}),
    );
}

/// `propertyNames` is kept as written, so `x_y` would fail `^x y$`.
#[test]
fn property_names_beside_a_renamed_key_leave_the_tool_as_sent() {
    assert_left_as_sent(
        json!({"type": "object", "properties": {"p": {"properties": {"x y": {}},
            "propertyNames": {"pattern": "^x y$"}}}}),
        json!({"p": {"x y": 1}}),
    );
    // Through an `allOf` sibling that constrains the same member.
    assert_left_as_sent(
        json!({"type": "object", "properties": {"payload": {
            "properties": {"p": {"properties": {"x y": {}}}},
            "allOf": [{"properties": {"p": {"propertyNames": {"pattern": "^x y$"}}}}]}}}),
        json!({"payload": {"p": {"x y": 1}}}),
    );
}
// --- instance-valued constraints (#194) ---

/// Whether `instance` satisfies the subset of JSON Schema these tests use: `type`
/// (object, string, integer), `properties`, `required`, `additionalProperties: false`,
/// `const` and `enum`.
fn satisfies(schema: &Value, instance: &Value) -> bool {
    let Some(schema) = schema.as_object() else {
        return true;
    };
    let typed = match schema.get("type").and_then(Value::as_str) {
        Some("object") => instance.is_object(),
        Some("string") => instance.is_string(),
        Some("integer") => instance.is_i64() || instance.is_u64(),
        _ => true,
    };
    let constant = schema.get("const").is_none_or(|c| c == instance);
    let listed = schema
        .get("enum")
        .and_then(Value::as_array)
        .is_none_or(|items| items.contains(instance));
    let members = instance.as_object().is_none_or(|object| {
        let properties = schema.get("properties").and_then(Value::as_object);
        let declared = |k: &str| properties.is_some_and(|p| p.contains_key(k));
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .all(|k| k.as_str().is_some_and(|k| object.contains_key(k)));
        let closed = schema.get("additionalProperties") == Some(&json!(false));
        let extra = closed && object.keys().any(|k| !declared(k));
        let nested = object
            .iter()
            .all(|(k, v)| properties.and_then(|p| p.get(k)).is_none_or(|s| satisfies(s, v)));
        required && !extra && nested
    });
    typed && constant && listed && members
}

/// A satisfiable tool schema whose `const` and `enum` constraints hold objects keyed by
/// renamed properties, at the root and nested, next to scalar literals, data keywords
/// and keys the rename does not cover.
fn instance_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x y": {"type": "string", "enum": ["x y", "ok"]},
            "filter": {
                "type": "object",
                "properties": {"a b": {"type": "integer"}},
                "required": ["a b"],
                "additionalProperties": false,
                "enum": [{"a b": 1}, {"a b": 2}, "a b", 3]
            },
            "meta": {
                "type": "object",
                "const": {"note": "x y", "q r": [{"z": 4}]},
                "default": {"x y": 0},
                "examples": [{"a b": 1}]
            }
        },
        "required": ["x y", "filter"],
        "additionalProperties": false,
        "const": {"x y": "ok", "filter": {"a b": 1}, "meta": {"note": "x y", "q r": [{"z": 4}]}}
    })
}

/// The schema Claude receives for [`instance_schema`].
fn renamed_instance_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x_y": {"type": "string", "enum": ["x y", "ok"]},
            "filter": {
                "type": "object",
                "properties": {"a_b": {"type": "integer"}},
                "required": ["a_b"],
                "additionalProperties": false,
                "enum": [{"a_b": 1}, {"a_b": 2}, "a b", 3]
            },
            "meta": {
                "type": "object",
                "const": {"note": "x y", "q r": [{"z": 4}]},
                "default": {"x y": 0},
                "examples": [{"a b": 1}]
            }
        },
        "required": ["x_y", "filter"],
        "additionalProperties": false,
        "const": {"x_y": "ok", "filter": {"a_b": 1}, "meta": {"note": "x y", "q r": [{"z": 4}]}}
    })
}

/// The one instance [`instance_schema`] accepts, in the client's keys.
fn instance_witness() -> Value {
    json!({"x y": "ok", "filter": {"a b": 1}, "meta": {"note": "x y", "q r": [{"z": 4}]}})
}

fn instance_requests() -> [(Format, Vec<u8>); 2] {
    requests_for(instance_schema(), instance_witness())
}

/// A Responses and a Chat request declaring tool `f` with `schema`, whose history calls
/// it with `witness`.
fn requests_for(schema: Value, witness: Value) -> [(Format, Vec<u8>); 2] {
    let arguments = witness.to_string();
    let responses = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "name": "f", "parameters": schema}],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": arguments},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]
    });
    let chat = json!({
        "model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "parameters": schema}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
             "function": {"name": "f", "arguments": arguments}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]
    });
    [
        (Format::OpenAIResponse, responses.to_string().into_bytes()),
        (Format::OpenAI, chat.to_string().into_bytes()),
    ]
}

#[test]
fn object_const_and_enum_follow_the_rename_and_stay_satisfiable() {
    assert!(satisfies(&instance_schema(), &instance_witness()));
    for (client, request) in instance_requests() {
        let out = translate(client, &request);
        let schema = &claude_tool(&out, "f")["input_schema"];
        assert_eq!(schema, &renamed_instance_schema(), "{client:?}");
        // The client's instance, as replayed to Claude, satisfies the schema Claude gets.
        let replayed = tool_use_input(&out);
        assert!(satisfies(schema, replayed), "{client:?}: {replayed} against {schema}");
        // Claude answering with that instance gives the client its own instance back.
        let answer = non_stream(client, &request, &claude_answer(replayed.clone(), "f"));
        let arguments = match client {
            Format::OpenAI => &answer["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            _ => &responses_function_call(&answer)["arguments"],
        };
        assert_eq!(parse_args(arguments), instance_witness(), "{client:?}");
    }
}

#[test]
fn renamed_keys_avoid_keys_inside_const_and_enum_instances() {
    let schema = json!({
        "type": "object",
        "properties": {"x y": {"type": "integer"}},
        "required": ["x y"],
        "const": {"x y": 1, "x_y": 2},
        "enum": [{"x y": 1, "x_y": 2}, {"x y": 1, "x_y": 2, "x_y_2": 3}]
    });
    let witness = json!({"x y": 1, "x_y": 2});
    assert!(satisfies(&schema, &witness));
    let body = json!({"model": "m", "tools": [{"type": "function", "name": "t", "parameters": schema}], "input": "hi"});
    let out = translate(Format::OpenAIResponse, body.to_string().as_bytes());
    let renamed = &claude_tool(&out, "t")["input_schema"];
    assert_eq!(renamed["required"], json!(["x_y_3"]));
    assert_eq!(renamed["const"], json!({"x_y_3": 1, "x_y": 2}));
    assert!(satisfies(renamed, &json!({"x_y_3": 1, "x_y": 2})));
}

#[test]
fn const_in_an_in_place_applicator_follows_properties_declared_beside_it() {
    // `allOf` and `anyOf` apply to the same instance as the schema holding them, so
    // their `const` and `enum` are mapped with the properties declared beside them.
    let schema = json!({
        "type": "object",
        "properties": {
            "x y": {"type": "string"},
            "inner": {
                "type": "object",
                "properties": {"a b": {"type": "integer"}},
                "required": ["a b"],
                "additionalProperties": false,
                "allOf": [{"enum": [{"a b": 1}]}, {"anyOf": [{"const": {"a b": 1}}]}]
            }
        },
        "required": ["x y", "inner"],
        "additionalProperties": false,
        "allOf": [{"const": {"x y": "ok", "inner": {"a b": 1}}}]
    });
    let witness = json!({"x y": "ok", "inner": {"a b": 1}});
    assert!(satisfies(&schema, &witness));
    assert!(satisfies(&schema["allOf"][0], &witness));
    let claude_witness = json!({"x_y": "ok", "inner": {"a_b": 1}});
    for (client, request) in instance_requests() {
        let mut request: Value = serde_json::from_slice(&request).unwrap();
        match client {
            Format::OpenAI => request["tools"][0]["function"]["parameters"] = schema.clone(),
            _ => request["tools"][0]["parameters"] = schema.clone(),
        }
        let out = translate(client, request.to_string().as_bytes());
        let renamed = &claude_tool(&out, "f")["input_schema"];
        // A root-level union is folded away before renaming, as before #194: Claude
        // refuses top-level `allOf`, so the root `const` is dropped (looser, still
        // satisfiable) rather than sent in either namespace.
        assert!(renamed.get("allOf").is_none(), "{client:?}: {renamed}");
        let inner = &renamed["properties"]["inner"]["allOf"];
        assert_eq!(inner[0]["enum"], json!([{"a_b": 1}]), "{client:?}");
        assert_eq!(inner[1]["anyOf"][0]["const"], json!({"a_b": 1}), "{client:?}");
        assert!(satisfies(renamed, &claude_witness), "{client:?}");
        for branch in [&inner[0], &inner[1]["anyOf"][0]] {
            assert!(satisfies(branch, &claude_witness["inner"]), "{client:?}: {branch}");
        }
    }
}

#[test]
fn root_allof_const_is_mapped_where_the_schema_keeps_it() {
    // Below the root nothing folds the union away, so the `allOf` `const` stays and
    // takes the names declared beside it.
    let schema = br#"{"type":"object","properties":{"x y":{"type":"string"}},"required":["x y"],"additionalProperties":false,"allOf":[{"const":{"x y":"ok"}}]}"#;
    let wrapped = json!({"type": "object", "properties": {"p": serde_json::from_slice::<Value>(schema).unwrap()}, "required": ["p"]});
    let body =
        json!({"model": "m", "tools": [{"type": "function", "name": "t", "parameters": wrapped}], "input": "hi"});
    let out = translate(Format::OpenAIResponse, body.to_string().as_bytes());
    let p = &claude_tool(&out, "t")["input_schema"]["properties"]["p"];
    assert_eq!(p["allOf"][0]["const"], json!({"x_y": "ok"}));
    assert!(satisfies(p, &json!({"x_y": "ok"})));
    assert!(satisfies(&p["allOf"][0], &json!({"x_y": "ok"})));
}

/// `f`'s call arguments in a buffered answer, as the client receives them.
fn answered_arguments(client: Format, request: &[u8], claude_input: &Value) -> Value {
    let answer = non_stream(client, request, &claude_answer(claude_input.clone(), "f"));
    parse_args(match client {
        Format::OpenAI => &answer["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        _ => &responses_function_call(&answer)["arguments"],
    })
}

#[test]
fn a_const_placed_by_location_leaves_free_form_data_alone() {
    // `p`'s const takes `p`'s names; `other` is free-form, and its keys, one of them
    // spelling the generated name, reach Claude and come back as sent.
    let schema = json!({
        "type": "object",
        "properties": {
            "p": {"type": "object", "properties": {"x y": {"type": "integer"}}, "required": ["x y"], "const": {"x y": 1}},
            "other": {"type": "object", "additionalProperties": true}
        },
        "required": ["p"]
    });
    let witness = json!({"p": {"x y": 1}, "other": {"x_y": "opaque", "x y": 2}});
    let claude = json!({"p": {"x_y": 1}, "other": {"x_y": "opaque", "x y": 2}});
    assert!(satisfies(&schema, &witness));
    for (client, request) in requests_for(schema.clone(), witness.clone()) {
        let out = translate(client, &request);
        let renamed = &claude_tool(&out, "f")["input_schema"];
        assert_eq!(renamed["properties"]["p"]["const"], json!({"x_y": 1}), "{client:?}");
        assert_eq!(tool_use_input(&out), &claude, "{client:?}");
        assert!(satisfies(renamed, &claude), "{client:?}");
        assert_eq!(answered_arguments(client, &request, &claude), witness, "{client:?}");
    }
}

#[test]
fn a_const_its_positions_disagree_on_declines_the_rename() {
    // `$defs/c` applies at `p`, which declares `x y`; `c`'s own nodes do not, and `q`
    // applies it where `x y` is free-form. No one spelling fits, so the tool is sent as
    // written (Claude refuses it, as before #77) and no argument is rewritten, free-form
    // `other` included.
    let other = json!({
        "$defs": {"c": {"const": {"x y": 1}}},
        "type": "object",
        "properties": {
            "p": {"$ref": "#/$defs/c", "properties": {"x y": {}}, "required": ["x y"]},
            "other": {"additionalProperties": true}
        }
    });
    let mut shared = other.clone();
    shared["properties"]["q"] = json!({"$ref": "#/$defs/c", "additionalProperties": true});
    let cases = [
        (other, json!({"p": {"x y": 1}, "other": {"x_y": "opaque"}})),
        (
            shared,
            json!({"p": {"x y": 1}, "q": {"x y": 1}, "other": {"x_y": "opaque"}}),
        ),
    ];
    for (schema, witness) in cases {
        for (client, request) in requests_for(schema.clone(), witness.clone()) {
            let out = translate(client, &request);
            let sent = &claude_tool(&out, "f")["input_schema"];
            assert_eq!(sent["properties"]["p"]["properties"], json!({"x y": {}}), "{client:?}");
            assert_eq!(sent["$defs"], schema["$defs"], "{client:?}");
            assert_eq!(tool_use_input(&out), &witness, "{client:?}");
            assert_eq!(answered_arguments(client, &request, &witness), witness, "{client:?}");
        }
    }
}

#[test]
fn a_const_deeper_than_the_argument_walk_declines_the_rename() {
    // `p`'s const nests `x y` 128 objects below the root, where replayed and returned
    // arguments are no longer renamed, so the tool is sent as written. Built as text:
    // serde_json refuses values nested this deep.
    let mut instance = r#"{"x y":1}"#.to_owned();
    for _ in 0..127 {
        instance = format!(r#"{{"next":{instance}}}"#);
    }
    let schema = format!(
        r##"{{"$defs":{{"n":{{"properties":{{"x y":{{}},"next":{{"$ref":"#/$defs/n"}}}}}}}},"properties":{{"p":{{"$ref":"#/$defs/n","const":{instance}}}}}}}"##
    );
    let arguments = serde_json::to_string(&format!(r#"{{"p":{instance}}}"#)).unwrap();
    let responses = format!(
        r#"{{"model":"claude-opus-5-5","tools":[{{"type":"function","name":"f","parameters":{schema}}}],"input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hi"}}]}},{{"type":"function_call","call_id":"call_1","name":"f","arguments":{arguments}}},{{"type":"function_call_output","call_id":"call_1","output":"ok"}}]}}"#
    );
    let chat = format!(
        r#"{{"model":"claude-opus-5-5","tools":[{{"type":"function","function":{{"name":"f","parameters":{schema}}}}}],"messages":[{{"role":"user","content":"hi"}},{{"role":"assistant","content":null,"tool_calls":[{{"id":"call_1","type":"function","function":{{"name":"f","arguments":{arguments}}}}}]}},{{"role":"tool","tool_call_id":"call_1","content":"ok"}}]}}"#
    );
    for (client, request) in [(Format::OpenAIResponse, responses), (Format::OpenAI, chat)] {
        let out = translate_request(client, Format::Claude, &CTX, request.as_bytes()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("x_y"), "{client:?}: renamed");
        // Schema property, const leaf and replayed leaf all keep the client's key.
        assert_eq!(out.matches(r#""x y""#).count(), 3, "{client:?}");
    }
}

// --- root unions (#260) ---

/// A discriminated union whose branches share a renamed key with different values.
fn union_schema() -> Value {
    json!({"oneOf": [
        {"type": "object", "properties": {
            "op": {"const": "label"},
            "not[labels]": {"type": "string", "enum": ["bug"], "description": "Exclude labels"}
        }, "required": ["op", "not[labels]"]},
        {"type": "object", "properties": {
            "op": {"const": "state"},
            "not[labels]": {"type": "string", "enum": ["wip"]},
            "state": {"type": "string"}
        }, "required": ["op"]}
    ]})
}

#[test]
fn union_branches_keep_every_shared_value_under_renamed_keys() {
    let client = json!({"op": "state", "not[labels]": "wip", "state": "opened"});
    let claude = json!({"op": "state", "not_labels_": "wip", "state": "opened"});
    for (format, request) in requests(&union_schema(), &client) {
        let out = translate(format, &request);
        assert_eq!(
            claude_tool(&out, "f")["input_schema"],
            json!({"type": "object", "properties": {
                "op": {"enum": ["label", "state"]},
                "not_labels_": {"type": "string", "enum": ["bug", "wip"], "description": "Exclude labels"},
                "state": {"type": "string"}
            }}),
            "{format:?}"
        );
    }
    assert_maps(&union_schema(), &client, &claude);
}

fn strict_chat_request(parameters: &Value, strict: Value) -> Vec<u8> {
    json!({"model": "claude-opus-5-5",
        "tools": [{"type": "function", "function": {"name": "f", "strict": strict, "parameters": parameters}}],
        "messages": [{"role": "user", "content": "hi"}]})
    .to_string()
    .into_bytes()
}

/// Claude enforces a strict tool's schema, and a folded union accepts arguments the
/// client's schema rejects (`{"op":"label"}` without `not[labels]`), so that tool is
/// refused rather than sent wider.
#[test]
fn strict_tools_refuse_a_union_the_fold_would_widen() {
    let refused = translate_request(
        Format::OpenAI,
        Format::Claude,
        &CTX,
        &strict_chat_request(&union_schema(), json!(true)),
    )
    .unwrap_err();
    assert!(refused.0.contains("`f`") && refused.0.contains("`oneOf`"), "{refused}");

    for strict in [json!(false), Value::Null] {
        let out = translate(Format::OpenAI, &strict_chat_request(&union_schema(), strict.clone()));
        let tool = claude_tool(&out, "f");
        assert_eq!(
            tool["input_schema"]["properties"]["op"],
            json!({"enum": ["label", "state"]})
        );
        assert_eq!(tool.get("strict"), strict.as_bool().map(Value::from).as_ref());
    }

    // A conjunction of declarations folds exactly and stays strict.
    let all_of = json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"],
        "allOf": [{"type": "object", "properties": {"b[0]": {"type": "integer"}}, "required": ["b[0]"]}]});
    let out = translate(Format::OpenAI, &strict_chat_request(&all_of, json!(true)));
    let tool = claude_tool(&out, "f");
    assert_eq!(tool["strict"], true);
    assert_eq!(
        tool["input_schema"],
        json!({"type": "object", "properties": {"a": {"type": "string"}, "b_0_": {"type": "integer"}},
            "required": ["a", "b_0_"]})
    );
    // Beside `additionalProperties: false` the client's schema refused `b[0]`; the fold
    // would require it.
    let mut closed = all_of.clone();
    closed["additionalProperties"] = json!(false);
    let refused = translate_request(
        Format::OpenAI,
        Format::Claude,
        &CTX,
        &strict_chat_request(&closed, json!(true)),
    )
    .unwrap_err();
    assert!(refused.0.contains("`allOf`"), "{refused}");
}

fn strict_responses_request(parameters: &Value, strict: Value) -> Vec<u8> {
    let mut tool = json!({"type": "function", "name": "f", "parameters": parameters});
    if !strict.is_null() {
        tool["strict"] = strict;
    }
    json!({"model": "claude-opus-5-5", "tools": [tool],
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]})
    .to_string()
    .into_bytes()
}

/// Responses documents `strict: true` arguments as always matching the schema and
/// refuses a root union or `allOf` itself; an omitted `strict` falls back to best
/// effort for such a schema, as `false` is. The translator does not forward `strict`.
#[test]
fn responses_strict_tools_refuse_a_union_the_fold_would_widen() {
    let refused = translate_request(
        Format::OpenAIResponse,
        Format::Claude,
        &CTX,
        &strict_responses_request(&union_schema(), json!(true)),
    )
    .unwrap_err();
    assert!(
        refused.0.contains("tool `f` is strict") && refused.0.contains("`oneOf`"),
        "{refused}"
    );
    for strict in [json!(false), Value::Null] {
        let out = translate(
            Format::OpenAIResponse,
            &strict_responses_request(&union_schema(), strict.clone()),
        );
        let tool = claude_tool(&out, "f");
        assert_eq!(
            tool["input_schema"]["properties"]["op"],
            json!({"enum": ["label", "state"]}),
            "{strict}"
        );
        assert!(tool.get("strict").is_none());
    }
    // A conjunction of declarations folds exactly, so a strict one is sent.
    let all_of = json!({"properties": {"a": {"type": "string"}},
        "allOf": [{"properties": {"b[0]": {"type": "integer"}}, "required": ["b[0]"]}]});
    let out = translate(Format::OpenAIResponse, &strict_responses_request(&all_of, json!(true)));
    assert_eq!(
        claude_tool(&out, "f")["input_schema"],
        json!({"type": "object", "properties": {"a": {"type": "string"}, "b_0_": {"type": "integer"}},
            "required": ["b_0_"]})
    );
    // A namespaced function is named as the client qualifies it.
    let request = json!({"model": "claude-opus-5-5",
        "tools": [{"type": "namespace", "name": "gitlab", "tools": [
            {"type": "function", "name": "f", "strict": true, "parameters": union_schema()}
        ]}],
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]});
    let refused = translate_request(
        Format::OpenAIResponse,
        Format::Claude,
        &CTX,
        request.to_string().as_bytes(),
    )
    .unwrap_err();
    assert!(
        refused.0.contains("`oneOf`") && refused.0.contains("gitlab"),
        "{refused}"
    );
}

/// Folding removes the root `allOf`, so a reference into it would dangle: a strict tool
/// is refused on both routes, and other tools are sent with the reference as written,
/// as before.
#[test]
fn strict_tools_refuse_a_reference_into_a_folded_keyword() {
    let schema = json!({"properties": {"copy": {"$ref": "#/allOf/0/properties/b"}},
        "allOf": [{"properties": {"b": {"type": "integer"}}, "required": ["b"]}]});
    let chat = strict_chat_request(&schema, json!(true));
    let responses = strict_responses_request(&schema, json!(true));
    for (format, request) in [(Format::OpenAI, &chat), (Format::OpenAIResponse, &responses)] {
        let refused = translate_request(format, Format::Claude, &CTX, request).unwrap_err();
        assert!(
            refused.0.contains("tool `f` is strict")
                && refused.0.contains("a reference into `allOf` would not resolve"),
            "{format:?}: {refused}"
        );
    }
    let chat = strict_chat_request(&schema, json!(false));
    let responses = strict_responses_request(&schema, Value::Null);
    for (format, request) in [(Format::OpenAI, &chat), (Format::OpenAIResponse, &responses)] {
        let out = translate(format, request);
        assert_eq!(
            claude_tool(&out, "f")["input_schema"],
            json!({"type": "object", "properties": {"b": {"type": "integer"},
                "copy": {"$ref": "#/allOf/0/properties/b"}}, "required": ["b"]}),
            "{format:?}"
        );
    }
}

/// Claude takes arguments only as an object, so a strict schema that allows none would
/// be sent as one that allows any object.
#[test]
fn strict_tools_refuse_a_schema_that_allows_no_object() {
    for parameters in [json!({"type": "string"}), json!(false)] {
        for (format, request) in [
            (Format::OpenAI, strict_chat_request(&parameters, json!(true))),
            (
                Format::OpenAIResponse,
                strict_responses_request(&parameters, json!(true)),
            ),
        ] {
            let refused = translate_request(format, Format::Claude, &CTX, &request).unwrap_err();
            assert!(
                refused.0.contains("allows no object"),
                "{format:?} {parameters}: {refused}"
            );
        }
        let out = translate(Format::OpenAI, &strict_chat_request(&parameters, json!(false)));
        assert_eq!(
            claude_tool(&out, "f")["input_schema"],
            json!({"type": "object", "properties": {}})
        );
    }
}
