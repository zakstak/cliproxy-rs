//! Codex (OpenAI Responses) events -> OpenAI Chat Completions
//! (internal/translator/codex/openai/chat-completions/codex_openai_response.go).

use crate::protocol::json::{self as gj, Kind, Res};
use crate::translation::{
    Error, ResponseCtx, apply_patch,
    claude_responses::{qualify_namespace_name, tool_descriptors, tool_winners},
    codex_chat_request::{flatten_custom_tools, request_tool_names, short_name_map},
    common::{UserTurnDrops, go_runes, now_unix, trim_space},
    message_items::MessageItems,
    stream::GoStream,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// buildReverseMapFromOriginalOpenAI: short name -> declared name.
fn reverse_names(original: &[u8]) -> HashMap<Vec<u8>, Vec<u8>> {
    short_name_map(&request_tool_names(original))
        .into_iter()
        .map(|(name, short)| (short, name))
        .collect()
}

fn restore_name(original: &[u8], name: Vec<u8>) -> Vec<u8> {
    reverse_names(original).remove(&name).unwrap_or(name)
}

/// mimeTypeFromCodexOutputFormat.
fn image_mime(format: &[u8]) -> Vec<u8> {
    if format.is_empty() {
        return b"image/png".to_vec();
    }
    if format.contains(&b'/') {
        return format.to_vec();
    }
    match crate::translation::common::go_lower(format).as_slice() {
        b"jpg" | b"jpeg" => b"image/jpeg".to_vec(),
        b"webp" => b"image/webp".to_vec(),
        b"gif" => b"image/gif".to_vec(),
        _ => b"image/png".to_vec(),
    }
}

/// codexResponseServiceTier: a nonempty string tier, trimmed.
fn response_tier(response: &Res<'_>) -> Vec<u8> {
    let tier = response.get("service_tier");
    if tier.kind != Kind::String {
        return vec![];
    }
    trim_space(&tier.s).to_vec()
}

/// setCodexCacheWriteTokens: copies an all-digit integer as is.
fn set_cache_write_tokens(out: &mut Vec<u8>, usage: &Res<'_>) {
    let value = usage.get("input_tokens_details.cache_write_tokens");
    if !value.exists() || value.kind == Kind::Null {
        return;
    }
    if value.kind != Kind::Number || value.raw.is_empty() || !value.raw.iter().all(u8::is_ascii_digit) {
        return;
    }
    gj::set_raw(out, "usage.prompt_tokens_details.cache_write_tokens", &value.raw);
    gj::set_raw(out, "usage.prompt_tokens_details.cached_creation_tokens", &value.raw);
}

fn set_usage(out: &mut Vec<u8>, usage: &Res<'_>) {
    if !usage.exists() {
        return;
    }
    for (from, to) in [
        ("output_tokens", "usage.completion_tokens"),
        ("total_tokens", "usage.total_tokens"),
        ("input_tokens", "usage.prompt_tokens"),
        (
            "input_tokens_details.cached_tokens",
            "usage.prompt_tokens_details.cached_tokens",
        ),
    ] {
        let v = usage.get(from);
        if v.exists() {
            gj::set_int(out, to, v.int());
        }
    }
    set_cache_write_tokens(out, usage);
    let reasoning = usage.get("output_tokens_details.reasoning_tokens");
    if reasoning.exists() {
        gj::set_int(out, "usage.completion_tokens_details.reasoning_tokens", reasoning.int());
    }
}

fn tool_arguments(item: &Res<'_>) -> Vec<u8> {
    if item.get("type").bytes().as_ref() == b"custom_tool_call" {
        return item.get("input").bytes().into_owned();
    }
    item.get("arguments").bytes().into_owned()
}

fn is_tool_call(kind: &[u8]) -> bool {
    kind == b"function_call" || kind == b"custom_tool_call"
}

/// isOriginalCustomPatch: a custom call whose winning declaration is the apply_patch
/// custom tool, unless an ordinary function shares its name.
fn is_custom_patch(original: &[u8], item: &Res<'_>) -> bool {
    if item.get("type").bytes().as_ref() != b"custom_tool_call" {
        return false;
    }
    let name = qualify_namespace_name(&item.get("namespace").bytes(), &item.get("name").bytes());
    let tools = gj::get(original, "tools");
    if tools.array().iter().any(|t| {
        t.get("type").bytes().as_ref() == b"function" && t.get("function.name").bytes().as_ref() == name.as_slice()
    }) {
        return false;
    }
    let root = gj::parse(original);
    let descriptors = tool_descriptors(&root, false);
    tool_winners(&descriptors)
        .get(&name)
        .is_some_and(|&w| apply_patch::is_custom_tool(&descriptors[w].tool))
}

fn image_payload(index: usize, url: &[u8]) -> Vec<u8> {
    let mut payload = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
    gj::set_int(&mut payload, "index", index as i64);
    gj::set_str(&mut payload, "image_url.url", url);
    payload
}

#[derive(Default)]
struct ToolState {
    index: i64,
    arguments_emitted: bool,
    patch: bool,
    input_started: bool,
    input_closed: bool,
    done: bool,
}

impl ToolState {
    /// finishPatchChatArguments.
    fn finish_patch(&mut self, input: &[u8]) -> Vec<u8> {
        if self.input_closed {
            return vec![];
        }
        self.input_closed = true;
        if self.input_started {
            return br#""}"#.to_vec();
        }
        apply_patch::wrap_input(input)
    }
}

/// The translated route's stream: the client's nested custom tools read as the strict
/// request conversion reads them, so their calls return under the client's names.
pub(crate) fn strict_go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    let original = flatten_custom_tools(ctx.original_request, &mut UserTurnDrops::default());
    go_stream(&ResponseCtx {
        original_request: &original,
        ..*ctx
    })
}

/// The translated route's buffered answer, read as [`strict_go_stream`] reads the stream.
pub(crate) fn strict_non_stream(ctx: &ResponseCtx<'_>, raw: &[u8]) -> Result<Vec<u8>, Error> {
    let original = flatten_custom_tools(ctx.original_request, &mut UserTurnDrops::default());
    non_stream(
        &ResponseCtx {
            original_request: &original,
            ..*ctx
        },
        raw,
    )
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        original: ctx.original_request.to_vec(),
        model: ctx.model.as_bytes().to_vec(),
        model_name: ctx.model.as_bytes().to_vec(),
        function_index: -1,
        ..State::default()
    })
}

#[derive(Default)]
struct State {
    original: Vec<u8>,
    model_name: Vec<u8>,
    service_tier: Vec<u8>,
    response_id: Vec<u8>,
    created_at: i64,
    model: Vec<u8>,
    function_index: i64,
    tools: Vec<ToolState>,
    tool_keys: HashMap<Vec<u8>, usize>,
    current: Option<usize>,
    image_hashes: HashMap<Vec<u8>, [u8; 32]>,
    citation_keys: HashSet<Vec<u8>>,
    emitted_text_runes: i64,
    messages: MessageItems,
}

impl State {
    fn register(&mut self, event: &Res<'_>, item: &Res<'_>, state: ToolState) -> usize {
        let index = self.tools.len();
        self.tools.push(state);
        for id in [event.get("item_id").bytes(), item.get("id").bytes()] {
            if !id.is_empty() {
                self.tool_keys.insert([&b"item:"[..], &id].concat(), index);
            }
        }
        let output = event.get("output_index");
        if output.exists() {
            self.tool_keys.insert([&b"output:"[..], &output.raw].concat(), index);
        }
        self.current = Some(index);
        index
    }

    fn find(&self, event: &Res<'_>, item: &Res<'_>) -> Option<usize> {
        for id in [event.get("item_id").bytes(), item.get("id").bytes()] {
            if !id.is_empty()
                && let Some(&i) = self.tool_keys.get(&[&b"item:"[..], &id].concat())
            {
                return Some(i);
            }
        }
        let output = event.get("output_index");
        if output.exists()
            && let Some(&i) = self.tool_keys.get(&[&b"output:"[..], &output.raw].concat())
        {
            return Some(i);
        }
        self.current
    }

    /// False when this image repeats the item's previous image.
    fn new_image(&mut self, item_id: &[u8], b64: &[u8]) -> bool {
        if item_id.is_empty() {
            return true;
        }
        let hash: [u8; 32] = Sha256::digest(b64).into();
        if self.image_hashes.get(item_id) == Some(&hash) {
            return false;
        }
        self.image_hashes.insert(item_id.to_vec(), hash);
        true
    }

    fn push_image(t: &mut Vec<u8>, format: &[u8], b64: &[u8]) {
        let url = [&b"data:"[..], &image_mime(format), b";base64,", b64].concat();
        let images = gj::get(t, "choices.0.delta.images");
        if !images.exists() || !images.is_array() {
            gj::set_raw(t, "choices.0.delta.images", b"[]");
        }
        let count = gj::get(t, "choices.0.delta.images").array().len();
        gj::set_str(t, "choices.0.delta.role", "assistant");
        gj::set_raw(t, "choices.0.delta.images.-1", image_payload(count, &url));
    }

    fn arguments_chunk(t: &mut Vec<u8>, index: i64, arguments: &[u8]) {
        let mut item = br#"{"index":0,"function":{"arguments":""}}"#.to_vec();
        gj::set_int(&mut item, "index", index);
        gj::set_str(&mut item, "function.arguments", arguments);
        gj::set_raw(t, "choices.0.delta.tool_calls", b"[]");
        gj::set_raw(t, "choices.0.delta.tool_calls.-1", item);
    }

    fn call_item(&self, index: i64, item: &Res<'_>, arguments: &[u8]) -> Vec<u8> {
        let mut call = br#"{"index":0,"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
        gj::set_int(&mut call, "index", index);
        gj::set_str(&mut call, "id", item.get("call_id").bytes());
        let name = restore_name(&self.original, item.get("name").bytes().into_owned());
        gj::set_str(&mut call, "function.name", name);
        gj::set_str(&mut call, "function.arguments", arguments);
        call
    }

    /// The event's new URL citations as `choices.0.delta.annotations`, offset by the text
    /// streamed so far; false when there are none.
    fn push_citations(&mut self, t: &mut Vec<u8>, event: &Res<'_>) -> bool {
        let citations = url_citations(
            &event_annotations(event),
            self.emitted_text_runes,
            &mut self.citation_keys,
        );
        if citations.is_empty() {
            return false;
        }
        gj::set_str(t, "choices.0.delta.role", "assistant");
        gj::set_raw(t, "choices.0.delta.annotations", gj::join(&citations));
        true
    }

    /// The parts of a message that did not stream, as its done item carries them: with
    /// `text`, every `output_text` part in order with its URL citations, and with
    /// `refusal`, every `refusal` part, as a buffered answer reads them. False when that
    /// shows no text, refusal or citation.
    fn message_text(&mut self, t: &mut Vec<u8>, item: &Res<'_>, with_text: bool, with_refusal: bool) -> bool {
        let content = item.get("content");
        let (mut text, mut refusal, mut citations) = (vec![], vec![], vec![]);
        if content.is_array() {
            for part in content.array() {
                match part.get("type").bytes().as_ref() {
                    b"output_text" if with_text => {}
                    b"refusal" if with_refusal => {
                        refusal.extend_from_slice(&part.get("refusal").bytes());
                        continue;
                    }
                    _ => continue,
                }
                let part_text = part.get("text").bytes();
                citations.extend(url_citations(
                    &annotation_results(part.get("annotations")),
                    self.emitted_text_runes,
                    &mut self.citation_keys,
                ));
                self.emitted_text_runes += go_runes(&part_text).count() as i64;
                text.extend_from_slice(&part_text);
            }
        }
        if text.is_empty() && refusal.is_empty() && citations.is_empty() {
            return false;
        }
        gj::set_str(t, "choices.0.delta.role", "assistant");
        if !text.is_empty() {
            gj::set_str(t, "choices.0.delta.content", &text);
        }
        if !refusal.is_empty() {
            gj::set_str(t, "choices.0.delta.refusal", &refusal);
        }
        if !citations.is_empty() {
            gj::set_raw(t, "choices.0.delta.annotations", gj::join(&citations));
        }
        true
    }

    fn convert(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let root = gj::parse(payload);
        let mut t = br#"{"id":"","object":"chat.completion.chunk","created":12345,"model":"model","choices":[{"index":0,"delta":{},"finish_reason":null,"native_finish_reason":null}]}"#.to_vec();
        let mut tier = response_tier(&root.get("response"));
        if tier.is_empty() {
            tier = response_tier(&root);
        }
        if !tier.is_empty() {
            self.service_tier = tier;
        }
        if !self.service_tier.is_empty() {
            gj::set_str(&mut t, "service_tier", &self.service_tier);
        }
        let kind = root.get("type").bytes().into_owned();
        if kind == b"response.created" {
            self.response_id = root.get("response.id").bytes().into_owned();
            self.created_at = root.get("response.created_at").int();
            self.model = root.get("response.model").bytes().into_owned();
            return None;
        }
        let model = root.get("model");
        if model.exists() {
            gj::set_str(&mut t, "model", model.bytes());
        } else if !self.model.is_empty() {
            gj::set_str(&mut t, "model", &self.model);
        } else if !self.model_name.is_empty() {
            gj::set_str(&mut t, "model", &self.model_name);
        }
        gj::set_int(&mut t, "created", self.created_at);
        gj::set_str(&mut t, "id", &self.response_id);
        set_usage(&mut t, &root.get("response.usage"));

        match kind.as_slice() {
            b"response.reasoning_summary_text.delta" | b"response.reasoning_text.delta" => {
                let delta = root.get("delta");
                if delta.exists() {
                    gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                    gj::set_str(&mut t, "choices.0.delta.reasoning_content", delta.bytes());
                }
            }
            b"response.reasoning_summary_text.done" | b"response.reasoning_text.done" => {
                gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                gj::set_str(&mut t, "choices.0.delta.reasoning_content", "\n\n");
            }
            b"response.output_text.delta" => {
                let delta = root.get("delta");
                if delta.exists() {
                    let delta = delta.bytes();
                    if !delta.is_empty() {
                        self.messages.streamed(&root);
                    }
                    gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                    gj::set_str(&mut t, "choices.0.delta.content", &delta);
                    self.emitted_text_runes += go_runes(&delta).count() as i64;
                }
            }
            // A refusal is the message's `refusal`, not its content: OpenAI's Chat
            // Completions chunk carries it as `delta.refusal` (#248).
            b"response.refusal.delta" => {
                let delta = root.get("delta").bytes();
                if delta.is_empty() {
                    return None;
                }
                self.messages.streamed(&root);
                gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                gj::set_str(&mut t, "choices.0.delta.refusal", &delta);
            }
            b"response.output_text.annotation.added" | b"response.output_text.done" | b"response.content_part.done" => {
                if !self.push_citations(&mut t, &root) {
                    return None;
                }
            }
            b"response.image_generation_call.partial_image" => {
                let b64 = root.get("partial_image_b64").bytes();
                if b64.is_empty() || !self.new_image(&root.get("item_id").bytes(), &b64) {
                    return None;
                }
                Self::push_image(&mut t, &root.get("output_format").bytes(), &b64);
            }
            b"response.completed" | b"response.incomplete" => {
                let mut finish: Vec<u8> = b"stop".to_vec();
                let mut native = finish.clone();
                if kind == b"response.incomplete" {
                    native = root.get("response.incomplete_details.reason").bytes().into_owned();
                    match native.as_slice() {
                        b"max_tokens" | b"max_output_tokens" => finish = b"length".to_vec(),
                        b"content_filter" => finish = b"content_filter".to_vec(),
                        _ => {}
                    }
                } else if self.function_index != -1 {
                    finish = b"tool_calls".to_vec();
                    native = finish.clone();
                }
                gj::set_str(&mut t, "choices.0.finish_reason", finish);
                gj::set_str(&mut t, "choices.0.native_finish_reason", native);
            }
            b"response.output_item.added" => {
                let item = root.get("item");
                if item.get("type").bytes().as_ref() == b"message" {
                    self.messages.added(&root, &item);
                    return None;
                }
                if !item.exists() || !is_tool_call(&item.get("type").bytes()) {
                    return None;
                }
                self.function_index += 1;
                let state = ToolState {
                    index: self.function_index,
                    patch: is_custom_patch(&self.original, &item),
                    ..ToolState::default()
                };
                self.register(&root, &item, state);
                let call = self.call_item(self.function_index, &item, b"");
                gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                gj::set_raw(&mut t, "choices.0.delta.tool_calls", b"[]");
                gj::set_raw(&mut t, "choices.0.delta.tool_calls.-1", call);
            }
            b"response.function_call_arguments.delta" | b"response.custom_tool_call_input.delta" => {
                let mut delta = root.get("delta").bytes().into_owned();
                let i = self.find(&root, &Res::default())?;
                let state = &mut self.tools[i];
                if state.done || delta.is_empty() {
                    return None;
                }
                state.arguments_emitted = true;
                if state.patch {
                    delta = apply_patch::escape_input_fragment(&delta);
                    if !state.input_started {
                        delta = [&br#"{"input":""#[..], &delta].concat();
                        state.input_started = true;
                    }
                }
                Self::arguments_chunk(&mut t, state.index, &delta);
            }
            b"response.function_call_arguments.done" | b"response.custom_tool_call_input.done" => {
                let i = self.find(&root, &Res::default())?;
                let state = &mut self.tools[i];
                if state.done || state.input_closed || (state.arguments_emitted && !state.patch) {
                    return None;
                }
                let field = if kind == b"response.custom_tool_call_input.done" {
                    "input"
                } else {
                    "arguments"
                };
                state.arguments_emitted = true;
                let mut args = root.get(field).bytes().into_owned();
                if state.patch {
                    args = state.finish_patch(&args);
                }
                if args.is_empty() {
                    return None;
                }
                Self::arguments_chunk(&mut t, state.index, &args);
            }
            b"response.output_item.done" => {
                let item = root.get("item");
                if !item.exists() {
                    return None;
                }
                let item_kind = item.get("type").bytes().into_owned();
                if item_kind == b"message" {
                    let streamed = self.messages.done(&root, &item);
                    let cited = streamed.text && self.push_citations(&mut t, &root);
                    let shown = self.message_text(&mut t, &item, !streamed.text, !streamed.refusal);
                    return (cited || shown).then_some(t);
                }
                if item_kind == b"image_generation_call" {
                    let b64 = item.get("result").bytes();
                    if b64.is_empty() || !self.new_image(&item.get("id").bytes(), &b64) {
                        return None;
                    }
                    Self::push_image(&mut t, &item.get("output_format").bytes(), &b64);
                    return Some(t);
                }
                if !is_tool_call(&item_kind) {
                    return None;
                }
                if let Some(i) = self.find(&root, &item) {
                    let state = &mut self.tools[i];
                    if state.done {
                        return None;
                    }
                    state.done = true;
                    if state.arguments_emitted && (!state.patch || state.input_closed) {
                        return None;
                    }
                    state.arguments_emitted = true;
                    let mut args = tool_arguments(&item);
                    if state.patch {
                        args = state.finish_patch(&args);
                    }
                    if args.is_empty() {
                        return None;
                    }
                    Self::arguments_chunk(&mut t, state.index, &args);
                    return Some(t);
                }
                // The upstream skipped output_item.added: emit the whole call now.
                self.function_index += 1;
                let mut state = ToolState {
                    index: self.function_index,
                    arguments_emitted: true,
                    done: true,
                    patch: is_custom_patch(&self.original, &item),
                    ..ToolState::default()
                };
                let mut args = tool_arguments(&item);
                if state.patch {
                    args = state.finish_patch(&args);
                }
                self.register(&root, &item, state);
                gj::set_raw(&mut t, "choices.0.delta.tool_calls", b"[]");
                let call = self.call_item(self.function_index, &item, &args);
                gj::set_str(&mut t, "choices.0.delta.role", "assistant");
                gj::set_raw(&mut t, "choices.0.delta.tool_calls.-1", call);
            }
            _ => return None,
        }
        Some(t)
    }
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let Some(payload) = line.strip_prefix(b"data:") else {
            return Ok(vec![]);
        };
        Ok(self.convert(trim_space(payload)).into_iter().collect())
    }
}

/// codexAnnotationResults: an array's items, or the value itself.
fn annotation_results<'a>(value: Res<'a>) -> Vec<Res<'a>> {
    if !value.exists() {
        vec![]
    } else if value.is_array() {
        // Go collects with ForEach, which stops at a malformed element where Array() would not.
        let mut out = vec![];
        value.each(|_, item| {
            out.push(item);
            true
        });
        out
    } else {
        vec![value]
    }
}

/// codexAnnotationsFromEvent.
fn event_annotations<'a>(event: &Res<'a>) -> Vec<Res<'a>> {
    let mut out = vec![];
    for path in ["annotation", "annotations", "part.annotations"] {
        out.extend(annotation_results(event.get(path)));
    }
    let item = event.get("item");
    if item.exists() {
        out.extend(annotation_results(item.get("annotations")));
        let content = item.get("content");
        if content.is_array() {
            for part in content.array() {
                out.extend(annotation_results(part.get("annotations")));
            }
        }
    }
    out
}

/// buildCodexURLCitations: `url_citation` annotations as Chat Completions citations,
/// their rune indexes shifted by `offset`. A citation already seen (same URL, or ID when
/// the URL is empty, and raw start; or same ID) is dropped.
fn url_citations(annotations: &[Res<'_>], offset: i64, seen: &mut HashSet<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    for annotation in annotations {
        if annotation.get("type").bytes().as_ref() != b"url_citation" {
            continue;
        }
        let raw_start = annotation.get("start_index").int();
        let start = raw_start.wrapping_add(offset);
        let end = annotation.get("end_index").int().wrapping_add(offset);
        if start < 0 || end < start {
            continue;
        }
        let url = annotation.get("url").bytes();
        let id = annotation.get("id").bytes();
        let key_source: &[u8] = if url.is_empty() { &id } else { &url };
        let mut keys = vec![[key_source, b"\0", raw_start.to_string().as_bytes()].concat()];
        if !id.is_empty() {
            keys.push([&b"id\0"[..], &id].concat());
        }
        if keys.iter().any(|k| seen.contains(k)) {
            continue;
        }
        seen.extend(keys);
        let mut citation = br#"{"type":"url_citation","url":"","title":"","start_index":0,"end_index":0}"#.to_vec();
        gj::set_str(&mut citation, "url", &url);
        gj::set_str(&mut citation, "title", annotation.get("title").bytes());
        gj::set_int(&mut citation, "start_index", start);
        gj::set_int(&mut citation, "end_index", end);
        out.push(citation);
    }
    out
}

/// ConvertCodexResponseToOpenAINonStream: a terminal Codex event as one chat completion.
pub fn non_stream(ctx: &ResponseCtx<'_>, raw: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(raw);
    let kind = root.get("type").bytes();
    if kind.as_ref() != b"response.completed" && kind.as_ref() != b"response.incomplete" {
        return Ok(vec![]);
    }
    let response = root.get("response");
    let mut t = br#"{"id":"","object":"chat.completion","created":123456,"model":"model","choices":[{"index":0,"message":{"role":"assistant","content":null,"reasoning_content":null,"tool_calls":null},"finish_reason":null,"native_finish_reason":null}]}"#.to_vec();
    let mut tier = response_tier(&response);
    if tier.is_empty() {
        tier = response_tier(&root);
    }
    if !tier.is_empty() {
        gj::set_str(&mut t, "service_tier", tier);
    }
    let model = response.get("model");
    if model.exists() {
        gj::set_str(&mut t, "model", model.bytes());
    }
    let created = response.get("created_at");
    gj::set_int(
        &mut t,
        "created",
        if created.exists() { created.int() } else { now_unix() },
    );
    let id = response.get("id");
    if id.exists() {
        gj::set_str(&mut t, "id", id.bytes());
    }
    set_usage(&mut t, &response.get("usage"));

    let mut calls: Vec<Vec<u8>> = vec![];
    let output = response.get("output");
    if output.is_array() {
        let (mut text, mut refusal, mut reasoning) = (vec![], vec![], vec![]);
        let mut images = vec![];
        let (mut annotations, mut annotation_keys, mut text_runes) = (vec![], HashSet::new(), 0i64);
        for item in output.array() {
            match item.get("type").bytes().as_ref() {
                b"reasoning" => {
                    let summary = item.get("summary");
                    if summary.is_array()
                        && let Some(first) = summary
                            .array()
                            .into_iter()
                            .find(|s| s.get("type").bytes().as_ref() == b"summary_text")
                    {
                        reasoning.extend_from_slice(&first.get("text").bytes());
                    }
                    let content = item.get("content");
                    if content.is_array() {
                        for c in content.array() {
                            if c.get("type").bytes().as_ref() == b"reasoning_text" {
                                reasoning.extend_from_slice(&c.get("text").bytes());
                            }
                        }
                    }
                }
                b"message" => {
                    // Every output_text part, with its URL citations (16d98881), and every
                    // refusal part as the message's `refusal` (#248).
                    let content = item.get("content");
                    if content.is_array() {
                        for part in content.array() {
                            match part.get("type").bytes().as_ref() {
                                b"output_text" => {}
                                b"refusal" => {
                                    refusal.extend_from_slice(&part.get("refusal").bytes());
                                    continue;
                                }
                                _ => continue,
                            }
                            let part_text = part.get("text").bytes();
                            text.extend_from_slice(&part_text);
                            annotations.extend(url_citations(
                                &annotation_results(part.get("annotations")),
                                text_runes,
                                &mut annotation_keys,
                            ));
                            text_runes += go_runes(&part_text).count() as i64;
                        }
                    }
                }
                b"function_call" | b"custom_tool_call" => {
                    let mut call = br#"{"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
                    let call_id = item.get("call_id");
                    if call_id.exists() {
                        gj::set_str(&mut call, "id", call_id.bytes());
                    }
                    let name = item.get("name");
                    if name.exists() {
                        gj::set_str(
                            &mut call,
                            "function.name",
                            restore_name(ctx.original_request, name.bytes().into_owned()),
                        );
                    }
                    let mut args = tool_arguments(&item);
                    if is_custom_patch(ctx.original_request, &item) {
                        args = apply_patch::wrap_input(&args);
                    }
                    gj::set_str(&mut call, "function.arguments", args);
                    calls.push(call);
                }
                b"image_generation_call" => {
                    let b64 = item.get("result").bytes();
                    if !b64.is_empty() {
                        let url = [
                            &b"data:"[..],
                            &image_mime(&item.get("output_format").bytes()),
                            b";base64,",
                            &b64,
                        ]
                        .concat();
                        images.push(image_payload(images.len(), &url));
                    }
                }
                _ => {}
            }
        }
        if !text.is_empty() {
            gj::set_str(&mut t, "choices.0.message.content", text);
        }
        if !refusal.is_empty() {
            gj::set_str(&mut t, "choices.0.message.refusal", refusal);
        }
        if !reasoning.is_empty() {
            gj::set_str(&mut t, "choices.0.message.reasoning_content", reasoning);
        }
        if !annotations.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.annotations", gj::join(&annotations));
        }
        if !calls.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.tool_calls", gj::join(&calls));
        }
        if !images.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.images", gj::join(&images));
        }
    }
    let status = response.get("status");
    if status.exists() {
        let (finish, native): (Vec<u8>, Vec<u8>) = match status.bytes().as_ref() {
            b"completed" if !calls.is_empty() => (b"tool_calls".to_vec(), b"tool_calls".to_vec()),
            b"completed" => (b"stop".to_vec(), b"stop".to_vec()),
            b"incomplete" => {
                let native = response.get("incomplete_details.reason").bytes().into_owned();
                let finish = match native.as_slice() {
                    b"max_tokens" | b"max_output_tokens" => b"length".to_vec(),
                    b"content_filter" => b"content_filter".to_vec(),
                    _ => b"stop".to_vec(),
                };
                (finish, native)
            }
            _ => (vec![], vec![]),
        };
        if !finish.is_empty() {
            gj::set_str(&mut t, "choices.0.finish_reason", finish);
            gj::set_str(&mut t, "choices.0.native_finish_reason", native);
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citations_keep_urls_titles_and_character_offsets_in_buffered_responses() {
        let ctx = ResponseCtx {
            model: "gpt-test",
            original_request: b"",
            translated_request: b"",
            tool_search: false,
        };
        let input = serde_json::json!({"type":"response.completed","response":{
            "id":"response-1","model":"gpt-test","created_at":1700000000,"status":"completed",
            "output":[{"type":"message","content":[
                {"type":"output_text","text":"前🙂"},
                {"type":"output_text","text":"引用","annotations":[
                    {"type":"url_citation","url":"https://example.com","title":"Source","start_index":0,"end_index":2},
                    {"type":"url_citation","url":"https://example.com","title":"Duplicate","start_index":0,"end_index":2},
                    {"type":"file_citation","file_id":"not-a-url"}
                ]}
            ]}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}
        }});
        let output = non_stream(&ctx, &serde_json::to_vec(&input).unwrap()).unwrap();
        let output: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(output["choices"][0]["message"]["content"], "前🙂引用");
        assert_eq!(
            output["choices"][0]["message"]["annotations"],
            serde_json::json!([
                {"type":"url_citation","url":"https://example.com","title":"Source","start_index":2,"end_index":4}
            ])
        );
        assert_eq!(
            output["usage"],
            serde_json::json!({"prompt_tokens":3,"completion_tokens":4,"total_tokens":7})
        );
    }

    #[test]
    fn streamed_citations_are_deduplicated_and_use_character_offsets() {
        let ctx = ResponseCtx {
            model: "gpt-test",
            original_request: b"",
            translated_request: b"",
            tool_search: false,
        };
        let mut stream = go_stream(&ctx);
        let delta = stream
            .line("data: {\"type\":\"response.output_text.delta\",\"delta\":\"前🙂\"}".as_bytes())
            .unwrap();
        assert_eq!(delta.len(), 1);
        let annotation = br#"data: {"type":"response.output_text.annotation.added","annotation":{"type":"url_citation","id":"cite-1","url":"https://example.com","title":"Source","start_index":0,"end_index":2}}"#;
        let frames = stream.line(annotation).unwrap();
        assert_eq!(frames.len(), 1);
        let output: serde_json::Value = serde_json::from_slice(&frames[0]).unwrap();
        assert_eq!(
            output["choices"][0]["delta"]["annotations"],
            serde_json::json!([
                {"type":"url_citation","url":"https://example.com","title":"Source","start_index":2,"end_index":4}
            ])
        );
        assert!(stream.line(annotation).unwrap().is_empty());
    }
    #[test]
    fn citation_ranges_reject_negative_or_reversed_offsets_and_deduplicate_ids() {
        let annotations = serde_json::json!([
            {"type":"url_citation","id":"a","url":"https://a.test","title":"first","start_index":0,"end_index":1},
            {"type":"url_citation","id":"a","url":"https://different.test","start_index":2,"end_index":3},
            {"type":"url_citation","url":"https://negative.test","start_index":-3,"end_index":1},
            {"type":"url_citation","url":"https://reverse.test","start_index":4,"end_index":3},
            {"type":"url_citation","url":"https://a.test","title":"later","start_index":3,"end_index":4},
            {"type":"file_citation","file_id":"f","start_index":0,"end_index":1}
        ]);
        let encoded = serde_json::to_vec(&annotations).unwrap();
        let parsed = gj::parse(&encoded);
        let mut seen = HashSet::new();
        let citations = url_citations(&parsed.array(), 0, &mut seen);
        let actual: Vec<serde_json::Value> = citations.iter().map(|v| serde_json::from_slice(v).unwrap()).collect();
        assert_eq!(
            actual,
            vec![
                serde_json::json!({"type":"url_citation","url":"https://a.test","title":"first","start_index":0,"end_index":1}),
                serde_json::json!({"type":"url_citation","url":"https://a.test","title":"later","start_index":3,"end_index":4})
            ]
        );
        assert!(url_citations(&parsed.array(), 0, &mut seen).is_empty());
    }

    /// #248: a Responses `refusal` part is the Chat message's `refusal` (OpenAI Chat
    /// Completions `message.refusal` and chunk `delta.refusal`), never its content, and
    /// is shown once: streamed by deltas, from the done item when it did not stream, and
    /// in a buffered answer.
    #[test]
    fn refusals_are_the_chat_refusal_field() {
        let ctx = ResponseCtx {
            model: "gpt-test",
            original_request: b"",
            translated_request: b"",
            tool_search: false,
        };
        let item = serde_json::json!({"id":"msg_r","type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"Note. "},{"type":"refusal","refusal":"No."}]});
        let streamed = |events: &[serde_json::Value]| {
            let mut stream = go_stream(&ctx);
            let (mut content, mut refusal) = (String::new(), String::new());
            for event in events {
                for chunk in stream.line(format!("data: {event}").as_bytes()).unwrap() {
                    let chunk: serde_json::Value = serde_json::from_slice(&chunk).unwrap();
                    let delta = &chunk["choices"][0]["delta"];
                    content += delta["content"].as_str().unwrap_or_default();
                    refusal += delta["refusal"].as_str().unwrap_or_default();
                }
            }
            (content, refusal)
        };
        let added = serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"msg_r","type":"message","role":"assistant","content":[]}});
        let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item});
        let refusal_delta = |d: &str| serde_json::json!({"type":"response.refusal.delta","item_id":"msg_r","output_index":0,"content_index":1,"delta":d});
        let text_delta = serde_json::json!({"type":"response.output_text.delta","item_id":"msg_r","output_index":0,"content_index":0,"delta":"Note. "});
        let want = ("Note. ".to_owned(), "No.".to_owned());
        assert_eq!(
            streamed(&[
                added.clone(),
                text_delta.clone(),
                refusal_delta("N"),
                refusal_delta("o."),
                done.clone()
            ]),
            want
        );
        assert_eq!(streamed(&[added.clone(), done.clone()]), want);
        // Each kind is shown once on its own: a part of the other kind that did not
        // stream comes from the done item.
        assert_eq!(streamed(&[added.clone(), text_delta, done.clone()]), want);
        assert_eq!(streamed(&[added, refusal_delta("No."), done]), want);
        // A refusal delta alone marks its message as streamed.
        let refusal_only = serde_json::json!({"type":"response.output_item.done","output_index":0,
            "item":{"id":"msg_r","type":"message","content":[{"type":"refusal","refusal":"No."}]}});
        assert_eq!(
            streamed(&[refusal_delta("No."), refusal_only]),
            (String::new(), "No.".to_owned())
        );

        let completed =
            serde_json::json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[item]}});
        let buffered: serde_json::Value =
            serde_json::from_slice(&non_stream(&ctx, &serde_json::to_vec(&completed).unwrap()).unwrap()).unwrap();
        let message = &buffered["choices"][0]["message"];
        assert_eq!(
            (&message["content"], &message["refusal"]),
            (&serde_json::json!("Note. "), &serde_json::json!("No."))
        );
        assert_eq!(buffered["choices"][0]["finish_reason"], "stop");
    }
}
