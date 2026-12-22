//! Claude Messages responses -> OpenAI Chat Completions
//! (internal/translator/claude/openai/chat-completions/claude_openai_response.go).
//!
//! The stream opens each tool call (index, id, name, empty arguments) at
//! content_block_start and forwards every `input_json_delta` fragment as it arrives, as
//! OpenAI streams them (Go 6101a906). A tool whose property keys were renamed for Claude
//! (#77) is the exception: renames are placed by the schema, which can depend on any
//! member of an object, so its arguments are collected until content_block_stop and
//! sent restored in one delta.
//! ponytail: a renamed tool's arguments arrive at block stop, not incrementally; an
//! incremental key rewriter that defers only undecided objects is the upgrade.

use crate::protocol::json::{self as gj, Res};
use crate::translation::{
    Error, ResponseCtx,
    claude_fallback::FallbackChain,
    claude_property_keys::PropertyKeys,
    common::{self, now_unix},
    stream::GoStream,
};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
struct Usage {
    input: i64,
    output: i64,
    creation: i64,
    read: i64,
    /// [`common::claude_thinking_tokens`]. `None` until a usage object reports it, so
    /// an unreported count is never written as 0.
    thinking: Option<i64>,
    present: bool,
}

impl Usage {
    /// Takes every count `usage` reports; counts it leaves out keep their earlier
    /// value, so `message_delta` adds to what `message_start` reported.
    fn merge(&mut self, usage: &Res<'_>) {
        if !usage.exists() {
            return;
        }
        self.present = true;
        for (name, target) in [
            ("input_tokens", &mut self.input),
            ("output_tokens", &mut self.output),
            ("cache_creation_input_tokens", &mut self.creation),
            ("cache_read_input_tokens", &mut self.read),
        ] {
            let value = usage.get(name);
            if value.exists() {
                *target = value.int();
            }
        }
        if let Some(thinking) = common::claude_thinking_tokens(usage) {
            self.thinking = Some(thinking);
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        let prompt = self.input.wrapping_add(self.creation).wrapping_add(self.read);
        for (path, value) in [
            ("usage.prompt_tokens", prompt),
            ("usage.completion_tokens", self.output),
            ("usage.total_tokens", prompt.wrapping_add(self.output)),
            ("usage.prompt_tokens_details.cached_tokens", self.read),
            ("usage.prompt_tokens_details.cached_creation_tokens", self.creation),
            ("usage.prompt_tokens_details.cache_write_tokens", self.creation),
        ] {
            gj::set_int(out, path, value);
        }
        // OpenAI's `completion_tokens_details.reasoning_tokens` is likewise a part of
        // `completion_tokens`, so the count moves over as reported.
        if let Some(thinking) = self.thinking {
            gj::set_int(out, "usage.completion_tokens_details.reasoning_tokens", thinking);
        }
    }
}

struct Tool {
    id: Vec<u8>,
    name: Vec<u8>,
    index: i64,
    arguments: Vec<u8>,
    /// Streaming only: an arguments fragment was forwarded to the client.
    streamed: bool,
}

/// Go `mapAnthropicStopReasonToOpenAI` (v8.0.67 c2dfec28). Anthropic documents
/// `model_context_window_exceeded` as output truncated by the context window
/// (anthropic-sdk-python `types/message.py`), so it ends like `max_tokens`: a
/// successful `length` finish that keeps the content, tool calls and usage.
/// `refusal` stays a successful `content_filter` finish; `pause_turn` has no Chat
/// equivalent and finishes as `stop`. `schema_enforcement_failed` (structured output on
/// models later than Claude 5.5) leaves the JSON cut short or absent, so it is no `stop`.
fn finish_reason(reason: &[u8]) -> &'static str {
    match reason {
        b"tool_use" => "tool_calls",
        b"max_tokens" | b"model_context_window_exceeded" | b"schema_enforcement_failed" => "length",
        b"refusal" | b"sensitive" => "content_filter",
        _ => "stop",
    }
}

/// The payload of a `data:` line, as Go slices and trims it.
pub(crate) fn data_payload(line: &[u8]) -> Option<&[u8]> {
    line.strip_prefix(b"data:").map(crate::translation::common::trim_space)
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        model: ctx.model.as_bytes().to_vec(),
        property_keys: crate::translation::claude_chat_request::property_keys(&gj::parse(ctx.original_request)),
        ..State::default()
    })
}

impl Tool {
    /// Claude's buffered arguments, `{}` when it sent none, with the client's property
    /// keys restored (#77).
    fn finish(&mut self, property_keys: &HashMap<Vec<u8>, PropertyKeys>) {
        if self.arguments.is_empty() {
            self.arguments = b"{}".to_vec();
        } else if let Some(keys) = property_keys.get(&self.name) {
            self.arguments = keys.to_client(&self.arguments);
        }
    }
}

#[derive(Default)]
struct State {
    model: Vec<u8>,
    /// The model a server-side fallback switched to (#71), reported from then on.
    served: Option<Vec<u8>>,
    fallbacks: FallbackChain,
    id: Vec<u8>,
    created: i64,
    usage: Usage,
    tools: HashMap<i64, Tool>,
    next_tool: i64,
    /// The declared functions' renamed property keys, by Claude name.
    property_keys: HashMap<Vec<u8>, PropertyKeys>,
    trailing_sent: bool,
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        Ok(self.convert(line).into_iter().collect())
    }
}

impl State {
    /// The requested model, or the model a fallback switched to.
    fn chunk_model(&self) -> &[u8] {
        self.served.as_deref().unwrap_or(&self.model)
    }

    fn convert(&mut self, line: &[u8]) -> Option<Vec<u8>> {
        let payload = data_payload(line)?;
        let root = gj::parse(payload);
        let mut out =
            br#"{"id":"","object":"chat.completion.chunk","created":0,"model":"","choices":[{"index":0,"delta":{},"finish_reason":null}]}"#
                .to_vec();
        if !self.chunk_model().is_empty() {
            gj::set_str(&mut out, "model", self.chunk_model());
        }
        if !self.id.is_empty() {
            gj::set_str(&mut out, "id", &self.id);
        }
        if self.created > 0 {
            gj::set_int(&mut out, "created", self.created);
        }
        let index = root.get("index").int();
        match &*root.get("type").str() {
            "message_start" => {
                let message = root.get("message");
                if message.exists() {
                    self.id = message.get("id").bytes().into_owned();
                    self.created = now_unix();
                    self.served = None;
                    self.fallbacks = FallbackChain::default();
                    gj::set_str(&mut out, "id", &self.id);
                    gj::set_str(&mut out, "model", &self.model);
                    gj::set_int(&mut out, "created", self.created);
                    gj::set_str(&mut out, "choices.0.delta.role", "assistant");
                    self.next_tool = 0;
                    self.usage.merge(&message.get("usage"));
                }
                Some(out)
            }
            "content_block_start" => {
                let block = root.get("content_block");
                if block.get("type").str() == "fallback" {
                    let from = self.chunk_model().to_vec();
                    let (served, recorded) = self.fallbacks.block(&block, &from, None);
                    if let Some(served) = served {
                        gj::set_str(&mut out, "model", &served);
                        self.served = Some(served);
                    } else if !recorded {
                        return None;
                    }
                    self.fallbacks.write(&mut out, "choices.0.delta.");
                    return Some(out);
                }
                if block.get("type").str() != "tool_use" {
                    return None;
                }
                let tool = Tool {
                    id: block.get("id").bytes().into_owned(),
                    name: block.get("name").bytes().into_owned(),
                    index: self.next_tool,
                    arguments: vec![],
                    streamed: false,
                };
                self.next_tool += 1;
                gj::set_int(&mut out, "choices.0.delta.tool_calls.0.index", tool.index);
                gj::set_str(&mut out, "choices.0.delta.tool_calls.0.id", &tool.id);
                gj::set_str(&mut out, "choices.0.delta.tool_calls.0.type", "function");
                gj::set_str(&mut out, "choices.0.delta.tool_calls.0.function.name", &tool.name);
                gj::set_str(&mut out, "choices.0.delta.tool_calls.0.function.arguments", "");
                self.tools.insert(index, tool);
                Some(out)
            }
            "content_block_delta" => {
                let delta = root.get("delta");
                let (field, target) = match &*delta.get("type").str() {
                    "text_delta" => ("text", "choices.0.delta.content"),
                    "thinking_delta" => ("thinking", "choices.0.delta.reasoning_content"),
                    "input_json_delta" => {
                        let partial = delta.get("partial_json").bytes();
                        let tool = self.tools.get_mut(&index).filter(|_| !partial.is_empty())?;
                        if self.property_keys.contains_key(&tool.name) {
                            tool.arguments.extend_from_slice(&partial);
                            return None;
                        }
                        tool.streamed = true;
                        gj::set_int(&mut out, "choices.0.delta.tool_calls.0.index", tool.index);
                        gj::set_str(&mut out, "choices.0.delta.tool_calls.0.function.arguments", partial);
                        return Some(out);
                    }
                    _ => return None,
                };
                let value = delta.get(field);
                if !value.exists() {
                    return None;
                }
                gj::set_str(&mut out, target, value.bytes());
                Some(out)
            }
            "content_block_stop" => {
                // The buffered (renamed) arguments, or `{}` for a call that streamed none.
                let mut tool = self.tools.remove(&index)?;
                if tool.streamed {
                    return None;
                }
                tool.finish(&self.property_keys);
                gj::set_int(&mut out, "choices.0.delta.tool_calls.0.index", tool.index);
                gj::set_str(
                    &mut out,
                    "choices.0.delta.tool_calls.0.function.arguments",
                    &tool.arguments,
                );
                Some(out)
            }
            "message_delta" => {
                let reason = root.get("delta.stop_reason");
                if root.get("delta").exists() && reason.exists() {
                    gj::set_str(&mut out, "choices.0.finish_reason", finish_reason(&reason.bytes()));
                }
                let usage = root.get("usage");
                if usage.exists() {
                    let (served, added) = self.fallbacks.iterations(&usage.get("iterations"), &self.model, None);
                    if let Some(served) = served {
                        gj::set_str(&mut out, "model", &served);
                        self.served = Some(served);
                    }
                    if added {
                        self.fallbacks.write(&mut out, "choices.0.delta.");
                    }
                    self.usage.merge(&usage);
                    self.usage.write(&mut out);
                }
                Some(out)
            }
            "message_stop" => {
                if !self.usage.present || self.trailing_sent {
                    return None;
                }
                self.trailing_sent = true;
                let mut out =
                    br#"{"id":"","object":"chat.completion.chunk","created":0,"model":"","choices":[]}"#.to_vec();
                if !self.id.is_empty() {
                    gj::set_str(&mut out, "id", &self.id);
                }
                if !self.chunk_model().is_empty() {
                    gj::set_str(&mut out, "model", self.chunk_model());
                }
                if self.created > 0 {
                    gj::set_int(&mut out, "created", self.created);
                }
                self.usage.write(&mut out);
                Some(out)
            }
            "error" => {
                let error = root.get("error");
                if !error.exists() {
                    return None;
                }
                let mut out = br#"{"error":{"message":"","type":""}}"#.to_vec();
                gj::set_str(&mut out, "error.message", error.get("message").bytes());
                gj::set_str(&mut out, "error.type", error.get("type").bytes());
                Some(out)
            }
            _ => None,
        }
    }
}

/// Buffered Claude SSE (the executor streams upstream for non-Claude clients) to one
/// chat.completion.
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let (body, _) = common::claude_messages_json_to_sse(body);
    let body = &*body;
    let mut out = br#"{"id":"","object":"chat.completion","created":0,"model":"","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#.to_vec();
    let mut id = vec![];
    let mut model = vec![];
    let mut created = 0;
    let mut reason = vec![];
    let mut content = vec![];
    let mut reasoning: Option<Vec<u8>> = None;
    let mut usage = Usage::default();
    let mut tools: BTreeMap<i64, Tool> = BTreeMap::new();
    let property_keys = crate::translation::claude_chat_request::property_keys(&gj::parse(ctx.original_request));
    let mut fallbacks = FallbackChain::default();
    for line in body.split(|&c| c == b'\n') {
        let Some(payload) = data_payload(line) else {
            continue;
        };
        let root = gj::parse(payload);
        let index = root.get("index").int();
        match &*root.get("type").str() {
            "message_start" => {
                let message = root.get("message");
                if message.exists() {
                    id = message.get("id").bytes().into_owned();
                    model = message.get("model").bytes().into_owned();
                    created = now_unix();
                    usage.merge(&message.get("usage"));
                }
            }
            "content_block_start" => {
                let block = root.get("content_block");
                if block.get("type").str() == "fallback" {
                    // Go's boundary: the UTF-8 byte length of the content before the hop.
                    let from = if model.is_empty() { ctx.model.as_bytes() } else { &model }.to_vec();
                    let offset = Some(("content_offset", content.len() as i64));
                    if let (Some(served), _) = fallbacks.block(&block, &from, offset) {
                        model = served;
                    }
                }
                if block.get("type").str() == "tool_use" {
                    tools.insert(
                        index,
                        Tool {
                            id: block.get("id").bytes().into_owned(),
                            name: block.get("name").bytes().into_owned(),
                            index: 0,
                            arguments: vec![],
                            streamed: false,
                        },
                    );
                }
            }
            "content_block_delta" => {
                let delta = root.get("delta");
                match &*delta.get("type").str() {
                    "text_delta" => {
                        let text = delta.get("text");
                        if text.exists() {
                            content.extend_from_slice(&text.bytes());
                        }
                    }
                    "thinking_delta" => {
                        let thinking = delta.get("thinking");
                        if thinking.exists() {
                            reasoning.get_or_insert_default().extend_from_slice(&thinking.bytes());
                        }
                    }
                    "input_json_delta" => {
                        let partial = delta.get("partial_json");
                        if partial.exists()
                            && let Some(tool) = tools.get_mut(&index)
                        {
                            tool.arguments.extend_from_slice(&partial.bytes());
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(tool) = tools.get_mut(&index) {
                    tool.finish(&property_keys);
                }
            }
            "message_delta" => {
                let stop = root.get("delta.stop_reason");
                if root.get("delta").exists() && stop.exists() {
                    reason = stop.bytes().into_owned();
                }
                let iterations = root.get("usage.iterations");
                if let (Some(served), _) =
                    fallbacks.iterations(&iterations, ctx.model.as_bytes(), Some(("content_offset", 0)))
                {
                    model = served;
                }
                usage.merge(&root.get("usage"));
            }
            _ => {}
        }
    }
    if usage.present {
        usage.write(&mut out);
    }
    gj::set_str(&mut out, "id", &id);
    gj::set_int(&mut out, "created", created);
    gj::set_str(&mut out, "model", &model);
    gj::set_str(&mut out, "choices.0.message.content", &content);
    fallbacks.write(&mut out, "choices.0.message.");
    if let Some(reasoning) = reasoning {
        gj::set_str(&mut out, "choices.0.message.reasoning_content", &reasoning);
    }
    let mut count = 0;
    // Go walks indexes 0..=max; negative indexes never appear.
    for tool in tools.range(0..).map(|(_, t)| t) {
        let path = format!("choices.0.message.tool_calls.{count}");
        gj::set_str(&mut out, &format!("{path}.id"), &tool.id);
        gj::set_str(&mut out, &format!("{path}.type"), "function");
        gj::set_str(&mut out, &format!("{path}.function.name"), &tool.name);
        gj::set_str(&mut out, &format!("{path}.function.arguments"), &tool.arguments);
        count += 1;
    }
    // A tool call cut off by a truncation keeps `length`, as the stream does: its
    // arguments may be incomplete (v8.0.67 c2dfec28).
    if count > 0 && finish_reason(&reason) != "length" {
        gj::set_str(&mut out, "choices.0.finish_reason", "tool_calls");
    } else if finish_reason(&reason) != "stop" {
        gj::set_str(&mut out, "choices.0.finish_reason", finish_reason(&reason));
    }
    Ok(out)
}
