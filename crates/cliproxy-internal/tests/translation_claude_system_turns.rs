//! #183: with `RequestCtx::system_turns`, the Responses -> Claude translation keeps a
//! text-only system or developer item that follows the start of the conversation in
//! place, as a `role: system` turn after the next user message. Leading items, items
//! with other content, and items no user message follows stay in the top-level `system`,
//! in source order, with the structured-output instruction last. Without the flag every
//! item is top-level, as before.
//!
//! #315: with the flag, the tools of an `additional_tools` item go the
//! same way as `tool_addition` definitions, per Anthropic's "Define tools in a message".
//! A history call or a returned call without its namespace names the only declared
//! namespace child with that name.

use cliproxy_internal::format::Format;
use cliproxy_internal::translation::{RequestCtx, ResponseCtx, pair, translate_request};
use serde_json::{Value, json};

fn translate(system_turns: bool, body: &Value) -> Value {
    let ctx = RequestCtx {
        registry: None,
        model: "claude-opus-4-8",
        stream: false,
        tool_search: false,
        system_turns,
    };
    let raw = serde_json::to_vec(body).unwrap();
    serde_json::from_slice(&translate_request(Format::OpenAIResponse, Format::Claude, &ctx, &raw).unwrap()).unwrap()
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn body() -> Value {
    json!({"model": "claude-opus-4-8", "instructions": "base",
    "text": {"format": {"type": "json_schema", "name": "out", "schema": {"type": "object"}}},
    "input": [
        {"type": "message", "role": "developer", "content": "leading"},
        {"type": "message", "role": "user", "content": "one"},
        {"type": "message", "role": "system", "content": [
            {"type": "input_text", "text": "after one"},
            {"type": "input_text", "text": "marked", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
        ]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "two"}]},
        {"type": "message", "role": "developer", "content": [{"type": "input_image", "image_url": "data:image/png;base64,AA=="}]},
        {"role": "developer", "content": "first"},
        {"role": "developer", "content": [{"type": "input_text", "text": "second"}]},
        {"type": "message", "role": "user", "content": "three"},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "four"}]},
        {"type": "message", "role": "developer", "content": "trailing"},
    ]})
}

fn system_texts(out: &Value) -> Vec<Value> {
    out["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b.get("text").cloned().unwrap_or_else(|| b["type"].clone()))
        .collect()
}

#[test]
fn mid_session_text_items_follow_the_next_user_message() {
    let out = translate(true, &body());
    assert_eq!(
        out["messages"],
        json!([
            {"role": "user", "content": "one"},
            {"role": "system", "content": [
                text("after one"),
                {"type": "text", "text": "marked", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
            ]},
            {"role": "assistant", "content": "two"},
            {"role": "user", "content": "three"},
            {"role": "system", "content": [text("first")]},
            {"role": "system", "content": [text("second")]},
            {"role": "assistant", "content": "four"},
        ]),
        "{out}"
    );
    // The leading item, the image item and the item no user message follows stay
    // top-level in source order; the structured-output instruction stays last.
    let system = system_texts(&out);
    assert_eq!(
        system[..4],
        [json!("base"), json!("leading"), json!("input_image"), json!("trailing")],
        "{out}"
    );
    assert_eq!(system.len(), 5, "{out}");
}

#[test]
fn without_system_turns_every_item_stays_top_level() {
    let out = translate(false, &body());
    assert_eq!(
        out["messages"],
        json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "two"},
            {"role": "user", "content": "three"},
            {"role": "assistant", "content": "four"},
        ]),
        "{out}"
    );
    let system = system_texts(&out);
    assert_eq!(
        system[..8],
        [
            json!("base"),
            json!("leading"),
            json!("after one"),
            json!("marked"),
            json!("input_image"),
            json!("first"),
            json!("second"),
            json!("trailing"),
        ],
        "{out}"
    );
    assert_eq!(system.len(), 9, "{out}");
    assert_eq!(
        out["system"][3]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
}

/// An item that comes before any conversation item is a leading one, even when it is
/// not first in `input`; an item while the user message is still being built goes after
/// that message.
#[test]
fn only_items_after_the_conversation_starts_move() {
    let out = translate(
        true,
        &json!({"model": "claude-opus-4-8", "input": [
            {"role": "system", "content": "a"},
            {"role": "developer", "content": "b"},
            {"role": "user", "content": "one"},
            {"role": "developer", "content": "c"},
            {"role": "user", "content": "two"},
        ]}),
    );
    assert_eq!(out["system"], json!([text("a"), text("b")]), "{out}");
    assert_eq!(
        out["messages"],
        json!([
            {"role": "user", "content": [text("one"), text("two")]},
            {"role": "system", "content": [text("c")]},
        ]),
        "{out}"
    );
}

fn tool(name: &str) -> Value {
    json!({"type": "function", "name": name, "parameters": {"type": "object"}})
}

fn added(tools: Value) -> Value {
    json!({"type": "additional_tools", "role": "developer", "tools": tools})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": text})
}

fn assistant(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

fn names(tools: &Value) -> Vec<&str> {
    let tools = tools.as_array().map(Vec::as_slice).unwrap_or_default();
    tools.iter().map(|t| t["name"].as_str().unwrap()).collect()
}

/// The names each system turn defines, in order.
fn defined(out: &Value) -> Vec<Vec<&str>> {
    let turns = out["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system");
    turns
        .map(|m| {
            let blocks = m["content"].as_array().unwrap().iter();
            blocks
                .map(|b| b["tool"]["definition"]["name"].as_str().unwrap())
                .collect()
        })
        .collect()
}

fn request(tools: Value, input: Value) -> Value {
    json!({"model": "claude-opus-4-8", "tools": tools, "input": input})
}

#[test]
fn tools_added_after_the_conversation_starts_are_defined_in_place() {
    let mut marked = tool("beta");
    marked["cache_control"] = json!({"type": "ephemeral"});
    let search = json!({"type": "web_search"});
    let body = request(
        json!([tool("alpha")]),
        json!([
            added(json!([tool("leading")])),
            user("one"),
            assistant("two"),
            // `alpha` is declared already; a hosted tool stays in `tools`.
            added(json!([tool("alpha"), marked, search])),
            user("three"),
            assistant("four"),
            // No user message follows.
            added(json!([tool("trailing")])),
        ]),
    );
    let out = translate(true, &body);
    assert_eq!(
        names(&out["tools"]),
        ["alpha", "leading", "web_search", "trailing"],
        "{out}"
    );
    assert_eq!(
        out["messages"][3],
        json!({"role": "system", "content": [{
            "type": "tool_addition",
            "tool": {"type": "tool_definition", "definition": {
                "name": "beta", "description": "", "input_schema": {"type": "object", "properties": {}},
            }},
            "cache_control": {"type": "ephemeral"},
        }]}),
        "{out}"
    );
    assert_eq!(out["messages"].as_array().unwrap().len(), 5, "{out}");
    assert!(out.get("system").is_none(), "{out}");
    let out = translate(false, &body);
    assert_eq!(
        names(&out["tools"]),
        ["alpha", "leading", "beta", "web_search", "trailing"],
        "{out}"
    );
    assert_eq!(out["messages"].as_array().unwrap().len(), 4, "{out}");
}

/// Anthropic wants a tool in `tools` before any defined in a message, and documents a
/// forced `tool_choice` only for the tools declared there.
#[test]
fn a_first_or_forced_tool_stays_top_level() {
    let input = json!([
        user("one"),
        added(json!([tool("beta")])),
        assistant("two"),
        user("three"),
        added(json!([{"type": "namespace", "name": "mail", "tools": [tool("send")]}])),
        assistant("four")
    ]);
    let mut body = request(json!([]), input);
    let out = translate(true, &body);
    assert_eq!(names(&out["tools"]), ["beta"], "{out}");
    assert_eq!(defined(&out), [["mail__send"]], "{out}");
    for choice in [
        json!({"type": "function", "name": "send"}),
        json!({"type": "function", "namespace": "mail", "name": "send"}),
    ] {
        body["tool_choice"] = choice;
        let out = translate(true, &body);
        assert_eq!(names(&out["tools"]), ["beta", "mail__send"], "{out}");
        assert_eq!(out["tool_choice"]["name"], "mail__send", "{out}");
        assert_eq!(defined(&out), Vec::<Vec<&str>>::new(), "{out}");
    }
}

/// A later tool whose name collides once made Claude-safe takes the suffix; the names
/// already sent stay.
#[test]
fn a_later_tool_never_renames_an_earlier_one() {
    let first = translate(true, &request(json!([tool("a.b")]), json!([user("one")])));
    let input = json!([user("one"), added(json!([tool("a b"), tool("a_b")]))]);
    let second = translate(true, &request(json!([tool("a.b")]), input));
    assert_eq!(names(&first["tools"]), ["a_b"], "{first}");
    assert_eq!(first["tools"], second["tools"], "{second}");
    let later = &defined(&second)[0];
    assert!(
        later.len() == 2 && later.iter().all(|n| n.starts_with("a_b_")),
        "{second}"
    );
}

/// The call Claude makes to `name`, as a Responses client gets it: buffered, then
/// streamed.
fn returned_calls(body: &Value, name: &str) -> [Value; 2] {
    let request = serde_json::to_vec(body).unwrap();
    let ctx = ResponseCtx {
        model: "claude-opus-4-8",
        original_request: &request,
        translated_request: &request,
        tool_search: false,
    };
    let pair = pair(Format::OpenAIResponse, Format::Claude).unwrap();
    let events = [
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [], "usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ];
    let sse: Vec<Vec<u8>> = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()).into_bytes())
        .collect();
    let mut stream = (pair.stream)(&ctx);
    let mut out = vec![];
    for event in &sse {
        out.extend(stream.event(event).unwrap());
    }
    out.extend(stream.finish().unwrap());
    let out = String::from_utf8(out.concat()).unwrap();
    let done = out
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str::<Value>(d).unwrap())
        .find(|e| e["type"] == "response.output_item.done")
        .unwrap();
    let buffered: Value = serde_json::from_slice(&(pair.non_stream)(&ctx, &sse.concat()).unwrap()).unwrap();
    [buffered["output"][0].clone(), done["item"].clone()]
}

#[test]
fn a_bare_name_means_the_only_namespace_child_that_has_it() {
    let namespace = |name: &str| json!({"type": "namespace", "name": name, "tools": [tool("send")]});
    for (name, tools, declared) in [
        ("one namespace", json!([namespace("mail")]), Some("mail__send")),
        ("two namespaces", json!([namespace("mail"), namespace("chat")]), None),
        ("a direct tool", json!([namespace("mail"), tool("send")]), None),
    ] {
        let body = request(
            json!([tool("alpha")]),
            json!([
                user("one"),
                added(tools),
                {"type": "function_call", "call_id": "call_1", "name": "send", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"},
            ]),
        );
        let out = translate(true, &body);
        let call = &out["messages"][2]["content"][0];
        assert_eq!(call["name"], declared.unwrap_or("send"), "{name}: {out}");
        for item in returned_calls(&body, "send") {
            assert_eq!(item["name"], "send", "{name}: {item}");
            assert_eq!(item["namespace"].as_str(), declared.map(|_| "mail"), "{name}: {item}");
        }
        for item in returned_calls(&body, "mail__send") {
            assert_eq!(
                (&item["name"], &item["namespace"]),
                (&json!("send"), &json!("mail")),
                "{name}: {item}"
            );
        }
    }
}

/// Claude can call a tool only after its definition. One called before a user message
/// could carry the definition is declared at the top level, on that turn and later ones.
#[test]
fn a_tool_called_before_its_turn_stays_top_level() {
    let mut input = vec![
        user("one"),
        assistant("two"),
        added(json!([tool("beta")])),
        json!({"type": "function_call", "call_id": "call_1", "name": "beta", "arguments": "{}"}),
        json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"}),
    ];
    for _ in 0..2 {
        let out = translate(true, &request(json!([tool("alpha")]), json!(input)));
        assert_eq!(names(&out["tools"]), ["alpha", "beta"], "{out}");
        assert_eq!(defined(&out), Vec::<Vec<&str>>::new(), "{out}");
        input.extend([assistant("three"), user("four")]);
    }
    // A call of another tool does not use the definition, which follows its result.
    input[3]["name"] = json!("alpha");
    let out = translate(true, &request(json!([tool("alpha")]), json!(input)));
    assert_eq!(names(&out["tools"]), ["alpha"], "{out}");
    assert_eq!(defined(&out), [["beta"]], "{out}");
}

/// A tool added later never changes what an earlier bare call was sent as, whether it
/// makes the name ambiguous or is the first to declare it. A new call sees every tool.
#[test]
fn a_later_tool_never_renames_an_earlier_call() {
    let namespace = |name: &str| json!({"type": "namespace", "name": name, "tools": [tool("send")]});
    let call = json!({"type": "function_call", "call_id": "call_1", "name": "send", "arguments": "{}"});
    let output = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"});
    for (first, later, sent, returned) in [
        (namespace("mail"), namespace("chat"), "mail__send", None),
        (namespace("mail"), tool("send"), "mail__send", None),
        (tool("alpha"), namespace("chat"), "send", Some("chat")),
    ] {
        let body = |input: Value| request(json!([first]), input);
        let before = translate(true, &body(json!([user("one"), call, output])));
        let body = body(json!([user("one"), call, output, added(json!([later]))]));
        let after = translate(true, &body);
        assert_eq!(before["messages"][1]["content"][0]["name"], sent, "{before}");
        assert_eq!(
            before["messages"],
            json!(after["messages"].as_array().unwrap()[..3]),
            "{after}"
        );
        for item in returned_calls(&body, "send") {
            assert_eq!(item["namespace"].as_str(), returned, "{item}");
        }
    }
}

/// A returned name that is a declared tool's own name is that tool, even when a namespace
/// child is called the same.
#[test]
fn a_declared_name_wins_over_a_namespace_child_with_that_name() {
    let body = request(
        json!([
            {"type": "namespace", "name": "mail", "tools": [tool("send")]},
            {"type": "namespace", "name": "ops", "tools": [tool("mail__send")]},
        ]),
        json!([user("one")]),
    );
    for item in returned_calls(&body, "mail__send") {
        assert_eq!(
            (&item["name"], &item["namespace"]),
            (&json!("send"), &json!("mail")),
            "{item}"
        );
    }
}

/// With tool search, a later search can load another tool with the same name, so a bare
/// history call keeps its name on every turn: here the direct `send` that was found, which
/// the client replays without a namespace, is not `mail.send`.
#[test]
fn a_bare_history_call_keeps_its_name_with_tool_search() {
    let ctx = RequestCtx {
        registry: None,
        model: "claude-opus-4-8",
        stream: false,
        tool_search: true,
        system_turns: true,
    };
    let call = |id: &str| json!({"type": "function_call", "call_id": id, "name": "send", "arguments": "{}"});
    let output = |id: &str| json!({"type": "function_call_output", "call_id": id, "output": "ok"});
    let mut input = vec![user("one"), call("call_1"), output("call_1")];
    let mut sent = vec![];
    for _ in 0..2 {
        let body = request(
            json!([
                {"type": "tool_search", "execution": "client"},
                {"type": "namespace", "name": "mail", "tools": [tool("send")]},
            ]),
            json!(input),
        );
        let raw = serde_json::to_vec(&body).unwrap();
        let out = translate_request(Format::OpenAIResponse, Format::Claude, &ctx, &raw).unwrap();
        sent.push(serde_json::from_slice::<Value>(&out).unwrap()["messages"].clone());
        input.extend([
            json!({"type": "tool_search_call", "call_id": "search_1", "execution": "client", "arguments": {"query": "send"}}),
            json!({"type": "tool_search_output", "call_id": "search_1", "execution": "client", "tools": [tool("send")]}),
            call("call_2"),
            output("call_2"),
        ]);
    }
    assert_eq!(sent[0][1]["content"][0]["name"], "send", "{sent:?}");
    assert_eq!(sent[0].as_array().unwrap()[..], sent[1].as_array().unwrap()[..3]);
    assert_eq!(sent[1][5]["content"][0]["name"], "send", "{sent:?}");
}
