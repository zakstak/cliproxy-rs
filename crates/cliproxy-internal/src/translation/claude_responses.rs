//! OpenAI Responses request -> Claude Messages request, plus the tool naming and web
//! search mapping shared with the response side
//! (internal/translator/claude/openai/responses: *_request.go, *_tool_names.go,
//! *_web_search.go).

use crate::protocol::json::{self as gj, Kind, Res};
use crate::protocol::thinking;
use crate::text::GoStr;
use crate::translation::{
    Error,
    claude_chat_request::{apply_effort, text_part},
    claude_property_keys::PropertyKeys,
    claude_schema::{self, ToolSchema},
    claude_structured_output,
    common::{self, trim_space},
    media::{ClaudeDocument, claude_document},
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) const REDACTED_THINKING_PREFIX: &[u8] = b"claude-redacted-thinking:";
const WEB_SEARCH_ID_PREFIX: &[u8] = b"ws_";
const SERVER_TOOL_ID_PREFIX: &[u8] = b"srvtoolu_";

/// signature.CompatibleSignatureForProvider(Claude, raw). Signatures are base64 text, so
/// bytes that are not UTF-8 are never compatible.
fn compatible_claude_signature(raw: &[u8]) -> Option<Vec<u8>> {
    let raw = std::str::from_utf8(raw).ok()?;
    crate::protocol::signature::compatible_signature_for_provider(crate::protocol::signature::Provider::Claude, raw)
        .map(String::into_bytes)
}

/// Refuses a request whose user turn is left empty by file or audio parts Claude cannot
/// receive (f51624aa).
/// `ctx.tool_search` is `upstream.claude.tool-search` as pinned for the request: with it,
/// Codex client tool_search (`{"type":"tool_search","execution":"client"}`) becomes a
/// Claude tool and its history a tool_use/tool_result pair (claude_openai-responses_
/// tool_search.go); without it the translation predates tool_search support.
///
/// Instructions and system or developer items become top-level `system` blocks in source
/// order. With `ctx.system_turns`, a text-only item after the conversation starts goes
/// out as a `role: system` turn right after the next user message instead (Go 27762819):
/// clients such as Codex add these on later turns, and joining them to the top-level
/// system would change the cache prefix ahead of every earlier turn. An item no user
/// message follows stays top-level. The tools of an `additional_tools` item go the same
/// way, as `tool_addition` definitions (Go 4f105a70).
pub(crate) fn convert(
    ctx: &crate::translation::RequestCtx<'_>,
    input: &[u8],
    preserve_thinking: bool,
) -> Result<Vec<u8>, crate::translation::Error> {
    let (model, stream, tool_search) = (ctx.model, ctx.stream, ctx.tool_search);
    let info = crate::catalog::lookup_model(ctx.registry, model, Some("claude"));
    let raw = normalize_codex_agent_messages(input);
    let mut drops = common::UserTurnDrops::default();
    let user_id = common::derive_claude_user_id(&raw);
    let mut out = br#"{"model":"","max_tokens":32000,"messages":[],"metadata":{}}"#.to_vec();
    gj::set_str(&mut out, "metadata.user_id", &user_id);
    gj::set_int(&mut out, "max_tokens", default_max_tokens(model, info.as_ref()));
    let root = gj::parse(&raw);
    apply_effort(&mut out, &root.get("reasoning.effort"), info.as_ref());
    gj::set_str(&mut out, "model", model);
    let max_output = root.get("max_output_tokens");
    if max_output.exists() && max_output.kind != Kind::Null {
        let mut val = max_output.int();
        let limit = max_completion_tokens(info.as_ref());
        if limit > 0 && val > limit {
            val = limit;
        }
        gj::set_int(&mut out, "max_tokens", val);
    }
    gj::set_bool(&mut out, "stream", stream);
    let tier = root.get("service_tier");
    if tier.kind == Kind::String && &*tier.s == b"priority" {
        gj::set_str(&mut out, "speed", "fast");
    }

    let mut system: Vec<Vec<u8>> = vec![];
    let instructions = root.get("instructions");
    if instructions.kind == Kind::String {
        push_system_text(&mut system, &instructions.s, None);
    }
    let input_items = root.get("input");

    let descriptors = tool_descriptors(&root, tool_search);
    let winners = tool_winners(&descriptors);
    let names = ToolNames::with_descriptors(&root, &descriptors, &winners);
    // Native tool search declares discovered tools as deferred and replays search
    // results as tool_reference blocks, which keeps the cached prefix.
    let native = client_search_wins(&descriptors);
    let property_keys: HashMap<&[u8], PropertyKeys> = descriptors
        .iter()
        .filter(|d| winners.get(&d.name) == Some(&d.order))
        .filter_map(|d| Some((&d.name[..], function_property_keys(d)?)))
        .collect();
    let mut pending = Pending::default();
    let mut items: Vec<Res<'_>> = vec![];
    if input_items.exists() {
        if input_items.is_array() {
            items = normalize_tool_call_outputs(input_items.array());
        } else if input_items.kind == Kind::String {
            pending.parts(b"user", vec![text_part(&input_items.s)]);
        }
    }
    let mut last_result: HashMap<Vec<u8>, Res<'_>> = HashMap::new();
    for item in &items {
        if matches!(
            &*item.get("type").bytes(),
            b"function_call_output" | b"custom_tool_call_output"
        ) {
            let id = extract_call_id(item);
            if !id.is_empty() {
                last_result.insert(id, item.clone());
            }
        }
    }
    let mut emitted_results: HashSet<Vec<u8>> = HashSet::new();
    let mut emitted_uses: HashSet<Vec<u8>> = HashSet::new();
    let web_search_history = WebSearchHistory::scan(&items);
    let mut started = false;
    // The number of `additional_tools` items read, and by that number, for each one sent
    // as a system turn, its slot in `pending.system` and its descriptors.
    let (mut source, mut late) = (0, HashMap::<usize, (usize, Vec<usize>)>::new());
    let inline_tools = ctx.system_turns && !crate::providers::claude::betas::sonnet5(model);
    let forced = matches!(&*root.get("tool_choice.type").bytes(), b"function" | b"custom");
    for (index, item) in items.iter().enumerate() {
        if item.get("type").str() == "additional_tools" {
            source += usize::from(item.get("tools").is_array());
            let first = descriptors.partition_point(|d| d.priority < source);
            // Anthropic wants a tool in `tools` before any defined in a message, and
            // documents a forced `tool_choice` only for tools declared there.
            if !(inline_tools && started && first > 0) || forced {
                continue;
            }
            let (mut orders, mut blocks) = (vec![], vec![]);
            // ponytail: other tool types stay top-level; place them too once a client
            // adds one mid-conversation (dated types need their own betas).
            for d in descriptors[first..].iter().take_while(|d| d.priority == source) {
                if winners.get(&d.name) != Some(&d.order) || !matches!(&d.kind[..], b"function" | b"custom") {
                    continue;
                }
                let Some(mut tool) = descriptor_to_claude(d, &names.claude_name(&d.name)) else {
                    continue;
                };
                // The breakpoint goes on the block, where the four-marker limit counts it.
                let block = br#"{"type":"tool_addition","tool":{"type":"tool_definition"}}"#.to_vec();
                let mut block = common::attach_cache_control(block, &gj::parse(&tool));
                gj::delete(&mut tool, "cache_control");
                gj::set_raw(&mut block, "tool.definition", tool);
                orders.push(d.order);
                blocks.push(block);
            }
            if !blocks.is_empty() {
                late.insert(source, (pending.system.len(), orders));
                pending.system(blocks, true);
            }
            continue;
        }
        if is_system_role(&item.get("role")) {
            let blocks = system_item_blocks(item);
            let in_place = ctx.system_turns
                && started
                && matches!(&*item.get("type").bytes(), b"" | b"message")
                && !blocks.is_empty()
                && blocks.iter().all(|b| &*gj::get(b, "type").bytes() == b"text");
            pending.system(blocks, in_place);
            continue;
        }
        started = true;
        let mut kind = item.get("type").bytes().into_owned();
        if kind.is_empty() && !item.get("role").bytes().is_empty() {
            kind = b"message".to_vec();
        }
        match kind.as_slice() {
            b"message" => {
                let (role, parts, dropped) = message_parts(item, &mut drops);
                if role == b"user" {
                    if let Some(dropped) = dropped {
                        drops.drop_part(dropped);
                    }
                    drops.end_turn(parts.len());
                }
                if !parts.is_empty() {
                    pending.parts(&role, parts);
                }
            }
            b"web_search_call" => {
                let blocks = web_search_history.claude_blocks(index, &items);
                if !blocks.is_empty() {
                    pending.parts(b"assistant", blocks);
                }
            }
            b"reasoning" => {
                if let Some(part) = reasoning_to_thinking(item, preserve_thinking) {
                    pending.reasoning(part);
                }
            }
            b"function_call" | b"custom_tool_call" => {
                let raw_id = extract_call_id(item);
                let mut id = raw_id.clone();
                if id.is_empty() {
                    id = common::generate_claude_tool_call_id();
                }
                let id = common::sanitize_claude_tool_id(&id);
                if !raw_id.is_empty() {
                    emitted_uses.insert(raw_id);
                }
                let name = names.call_identity(item, source);
                let mut tool_use = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
                gj::set_str(&mut tool_use, "id", &id);
                gj::set_str(&mut tool_use, "name", names.claude_name(&name));
                if kind == b"custom_tool_call" {
                    gj::set_str(&mut tool_use, "input.input", item.get("input").bytes());
                } else {
                    let args = item.get("arguments").bytes();
                    if !args.is_empty() && gj::valid(&args) {
                        let parsed = gj::parse(&args);
                        if parsed.is_object() {
                            match property_keys.get(&name[..]) {
                                Some(keys) => gj::set_raw(&mut tool_use, "input", keys.to_claude(&parsed.raw)),
                                None => gj::set_raw(&mut tool_use, "input", &parsed.raw),
                            };
                        }
                    }
                }
                pending.tool_use(tool_use);
                // Its definition, still waiting for a user message, would come after the call.
                if let Some(at) = winners.get(&name).map(|&order| descriptors[order].priority)
                    && let Some((slot, _)) = late.get(&at)
                    && !std::mem::take(&mut pending.system[*slot]).is_empty()
                {
                    late.remove(&at);
                }
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                let raw_id = extract_call_id(item);
                if !raw_id.is_empty() && !emitted_results.insert(raw_id.clone()) {
                    continue;
                }
                let output_item = last_result.get(&raw_id).unwrap_or(item);
                let output = output_item.get("output");
                if raw_id.is_empty() || !emitted_uses.contains(&raw_id) {
                    pending.parts(b"user", standalone_tool_output(output_item, &output, &mut drops));
                    continue;
                }
                let mut result = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
                gj::set_str(&mut result, "tool_use_id", common::sanitize_claude_tool_id(&raw_id));
                // Responses reports an unfinished tool output as status
                // "incomplete"; is_error is Claude's only in-band equivalent.
                if trim_space(&output_item.get("status").bytes()).eq_ignore_ascii_case(b"incomplete") {
                    gj::set_bool(&mut result, "is_error", true);
                }
                let (mut result, part_marker) = tool_result_content(result, &output, &mut drops);
                // Anthropic documents breakpoints on tool_result blocks; the nested
                // content stays unmarked. The last marked output part names the
                // breakpoint, else the output item itself (Go 8cab158f).
                if !part_marker.is_some_and(|part| attach_marker(&mut result, &part)) {
                    attach_marker(&mut result, output_item);
                }
                pending.parts(b"user", vec![result]);
            }
            b"tool_search_call" if tool_search => {
                let Some((tool_use, raw_id)) = tool_search_call_to_claude(item, &names.claude_name(TOOL_SEARCH)) else {
                    continue;
                };
                emitted_uses.insert(raw_id);
                pending.tool_use(tool_use);
            }
            b"tool_search_output" if tool_search => {
                let raw_id = trim_space(&item.get("call_id").bytes()).to_vec();
                if !raw_id.is_empty() && !emitted_results.insert(raw_id.clone()) {
                    continue;
                }
                if raw_id.is_empty() || !emitted_uses.contains(&raw_id) {
                    let mut text = br#"{"type":"text","text":""}"#.to_vec();
                    gj::set_str(&mut text, "text", tool_search_output_text(item, &names));
                    pending.parts(b"user", vec![text]);
                    continue;
                }
                let mut result = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
                gj::set_str(&mut result, "tool_use_id", common::sanitize_claude_tool_id(&raw_id));
                let content = tool_search_output_content(item, &names, &descriptors, &winners, native);
                gj::set_raw(&mut result, "content", content);
                pending.parts(b"user", vec![result]);
            }
            _ => {}
        }
    }
    pending.flush();
    // Tools left without a turn are declared at the top level.
    late.retain(|_, (slot, _)| std::mem::take(&mut pending.system[*slot]).is_empty());
    let late: HashSet<usize> = late.into_values().flat_map(|(_, orders)| orders).collect();
    let (mut messages, top_level) = pending.finish();
    system.extend(top_level);
    // The structured-output instruction stays the last system block.
    let mut format = root.get("text.format");
    if !format.exists() {
        format = root.get("response_format");
    }
    push_system_text(
        &mut system,
        &common::claude_structured_output_instruction(&format),
        None,
    );
    let had_messages = !messages.is_empty();
    if !preserve_thinking {
        strip_trailing_thinking(&mut messages);
    }
    messages = repair_tool_pairing(messages);
    if !preserve_thinking
        && rejects_assistant_prefill(model)
        && messages
            .last()
            .is_some_and(|m| is_role(m, "assistant") && !ends_with_paused_server_tool(m))
    {
        messages.pop();
    }
    if messages.is_empty() && (!system.is_empty() || had_messages) {
        messages.push(br#"{"role":"user","content":[{"type":"text","text":""}]}"#.to_vec());
    }
    gj::set_items(&mut out, "messages", &messages);
    if !system.is_empty() {
        gj::set_raw(&mut out, "system", gj::join(&system));
    }

    let mut included: HashSet<Vec<u8>> = HashSet::new();
    let mut tools = vec![];
    // The deferred anchor goes between declared and discovered tools, so each
    // discovery only appends to tools[].
    let mut anchor_index = None;
    for d in &descriptors {
        if winners.get(&d.name) != Some(&d.order) {
            continue;
        }
        if let Some(error) = strict_refusal(d) {
            return Err(error);
        }
        let Some(mut tool) = descriptor_to_claude(d, &names.claude_name(&d.name)) else {
            continue;
        };
        if native && d.priority == DISCOVERED {
            anchor_index.get_or_insert(tools.len());
            // Anthropic rejects cache_control on deferred tools.
            gj::delete(&mut tool, "cache_control");
            gj::set_bool(&mut tool, "defer_loading", true);
        }
        let name = gj::get(&tool, "name").bytes().into_owned();
        if !name.is_empty() {
            included.insert(d.name.clone());
            included.insert(name);
        }
        if !late.contains(&d.order) {
            tools.push(tool);
        }
    }
    if native && !tools.iter().any(|t| gj::get(t, "name").str() == DEFERRED_ANCHOR_NAME) {
        let at = anchor_index.unwrap_or(tools.len());
        tools.insert(at, DEFERRED_ANCHOR.to_vec());
    }
    let name_map = tool_name_map(&descriptors, &winners, &included);
    if !tools.is_empty() {
        gj::set_raw(&mut out, "tools", gj::join(&tools));
    }
    let choice = root.get("tool_choice");
    match choice.kind {
        Kind::String => match &*choice.s {
            // Anthropic Messages tool_choice:none disables tools. Preserve the
            // Responses client's intent rather than reverting to provider auto.
            b"none" => {
                gj::set_raw(&mut out, "tool_choice", r#"{"type":"none"}"#);
            }
            b"auto" => {
                gj::set_raw(&mut out, "tool_choice", r#"{"type":"auto"}"#);
            }
            b"required" if !included.is_empty() => {
                gj::set_raw(&mut out, "tool_choice", r#"{"type":"any"}"#);
            }
            _ => {}
        },
        Kind::Json if matches!(&*choice.get("type").bytes(), b"function" | b"custom") => {
            let first = |paths: &[&str]| {
                paths
                    .iter()
                    .map(|p| choice.get(p).bytes().into_owned())
                    .find(|v| !v.is_empty())
                    .unwrap_or_default()
            };
            let mut name = first(&["function.name", "custom.name", "name"]);
            let namespace = first(&["namespace", "function.namespace", "custom.namespace"]);
            if !namespace.is_empty() {
                name = qualify_namespace_name(&namespace, &name);
            }
            if let Some(mapped) = name_map.get(&name).filter(|m| !m.is_empty()) {
                name = mapped.clone();
            }
            if included.contains(&name) {
                let mut c = br#"{"name":"","type":"tool"}"#.to_vec();
                gj::set_str(&mut c, "name", names.claude_name(&name));
                gj::set_raw(&mut out, "tool_choice", c);
            }
        }
        _ => {}
    }
    claude_structured_output::apply(&mut out, model, &format);
    let out = thinking::apply_translated_summary_to_claude(ctx.registry, &out, &raw, "openai-response", model);
    drops.result().map(|()| out)
}

fn max_completion_tokens(info: Option<&crate::catalog::ModelInfo>) -> i64 {
    info.and_then(|m| m.raw.get("max_completion_tokens")?.as_i64())
        .unwrap_or(0)
}

/// The `max_tokens` an OpenAI Chat or Responses request without one gets: the
/// registered model's output limit, except that Fable keeps its 64000 ceiling.
pub(crate) fn default_max_tokens(model: &str, info: Option<&crate::catalog::ModelInfo>) -> i64 {
    let fable = model.trim().go_lower().contains("fable");
    let base = if fable { 64000 } else { 32000 };
    match max_completion_tokens(info) {
        limit if limit <= 0 || (fable && limit >= base) => base,
        limit => limit,
    }
}

fn is_system_role(role: &Res<'_>) -> bool {
    matches!(common::norm(role).as_str(), "system" | "developer")
}

/// A non-empty text block, with `cache`'s `cache_control` when it has one.
fn push_system_text(system: &mut Vec<Vec<u8>>, text: &[u8], cache: Option<&Res<'_>>) {
    if text.is_empty() {
        return;
    }
    let mut block = text_part(text);
    if let Some(source) = cache.filter(|s| s.exists()) {
        block = common::attach_cache_control(block, source);
    }
    system.push(block);
}

/// One system or developer item's Claude blocks: a text block per non-empty text part,
/// a typed marker for any other part (the executor refuses it by name), and the item's
/// `cache_control` on its last block.
fn system_item_blocks(item: &Res<'_>) -> Vec<Vec<u8>> {
    let mut blocks = vec![];
    let content = item.get("content");
    if content.kind == Kind::String {
        push_system_text(&mut blocks, &content.s, None);
    } else if content.is_array() {
        content.each(|_, part| {
            match &*part.get("type").bytes() {
                b"input_text" | b"output_text" | b"text" => {
                    push_system_text(&mut blocks, &part.get("text").bytes(), Some(&part))
                }
                _ => {
                    let kind = trim_space(&part.get("type").bytes()).to_vec();
                    if !kind.is_empty() {
                        let mut block = br#"{"type":""}"#.to_vec();
                        gj::set_str(&mut block, "type", kind);
                        blocks.push(block);
                    }
                }
            }
            true
        });
    }
    if item.get("cache_control").exists()
        && let Some(last) = blocks.last_mut()
        && !gj::get(last, "cache_control").exists()
    {
        *last = common::attach_cache_control(std::mem::take(last), item);
    }
    blocks
}

fn is_role(message: &[u8], role: &str) -> bool {
    common::norm(&gj::get(message, "role")) == role
}

/// Go `claudeAssistantMessageEndsWithPausedServerTool` (v8.0.67 aadb34f9): an
/// assistant turn that ends on a server-tool block is a `pause_turn` response the
/// continuation must send back unchanged, so it is not a prefill.
fn ends_with_paused_server_tool(message: &[u8]) -> bool {
    let content = gj::get(message, "content");
    if !content.is_array() {
        return false;
    }
    content.array().last().is_some_and(|part| {
        matches!(
            String::from_utf8_lossy(trim_space(&part.get("type").bytes()))
                .go_lower()
                .as_str(),
            "server_tool_use" | "web_search_tool_result"
        )
    })
}

/// claudeModelRejectsAssistantPrefill: Fable, Opus, Sonnet and Haiku 5+ (Haiku since
/// 911f49cb) and Sonnet 4.6+, after any
/// provider namespace and `claude-` prefix. Eight-digit snapshot dates are not versions.
fn rejects_assistant_prefill(model: &str) -> bool {
    let model = model.trim().go_lower();
    let model = model.rsplit('/').next().unwrap_or_default();
    let model = model.strip_prefix("claude-").unwrap_or(model).replace('.', "-");
    let tokens: Vec<&str> = model.split('-').collect();
    if tokens[0] == "fable" {
        return true;
    }
    if tokens.len() < 2 || !matches!(tokens[0], "opus" | "sonnet" | "haiku") {
        return false;
    }
    let version = |token: &str| -> Option<u32> {
        (!token.is_empty() && token.len() < 8 && token.bytes().all(|b| b.is_ascii_digit()))
            .then(|| token.parse().ok())
            .flatten()
    };
    match version(tokens[1]) {
        Some(major) if major >= 5 => true,
        Some(4) => tokens[0] == "sonnet" && tokens.get(2).and_then(|t| version(t)).is_some_and(|minor| minor >= 6),
        _ => false,
    }
}

/// Builds one Claude message, collapsing a lone plain text block to a string.
fn claude_message(role: &[u8], parts: &[Vec<u8>]) -> Vec<u8> {
    let mut msg = br#"{"role":"","content":[]}"#.to_vec();
    gj::set_str(&mut msg, "role", role);
    set_content(&mut msg, parts);
    msg
}

fn set_content(msg: &mut Vec<u8>, parts: &[Vec<u8>]) {
    if parts.len() == 1 {
        let part = gj::parse(&parts[0]);
        if &*part.get("type").bytes() == b"text"
            && !part.get("cache_control").exists()
            && !part.get("citations").exists()
        {
            let text = part.get("text").bytes().into_owned();
            gj::set_str(msg, "content", text);
            return;
        }
    }
    gj::set_raw(msg, "content", gj::join(parts));
}

/// The pending-turn buffer: same-role parts merge, assistant tool_use blocks trail.
#[derive(Default)]
struct Pending {
    messages: Vec<Vec<u8>>,
    role: Vec<u8>,
    parts: Vec<Vec<u8>>,
    tool_uses: Vec<Vec<u8>>,
    /// The Claude blocks of each system or developer item, in source order. An item
    /// sent as a `role: system` turn leaves its blocks empty.
    system: Vec<Vec<Vec<u8>>>,
    /// Indexes into `system` of the items that go after the next user message.
    queued: Vec<usize>,
}

impl Pending {
    fn flush(&mut self) {
        if self.role.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.parts);
        let tool_uses = std::mem::take(&mut self.tool_uses);
        if self.role == b"assistant" && !tool_uses.is_empty() {
            if let Some(separator) = thinking_separator(&parts) {
                parts.push(separator);
            }
            parts.extend(tool_uses);
        }
        if !parts.is_empty() {
            let msg = claude_message(&self.role, &parts);
            self.messages.push(msg);
            if self.role == b"user" {
                for at in self.queued.drain(..) {
                    let blocks = std::mem::take(&mut self.system[at]);
                    if blocks.is_empty() {
                        continue;
                    }
                    let mut turn = br#"{"role":"system","content":[]}"#.to_vec();
                    gj::set_raw(&mut turn, "content", gj::join(&blocks));
                    self.messages.push(turn);
                }
            }
        }
        self.role.clear();
    }

    /// Claude takes a `role: system` turn only after a user message, so an item kept
    /// `in_place` waits for the user message being built or the next one.
    fn system(&mut self, blocks: Vec<Vec<u8>>, in_place: bool) {
        if in_place {
            self.queued.push(self.system.len());
        }
        self.system.push(blocks);
    }

    fn switch_to(&mut self, role: &[u8]) {
        if !self.role.is_empty() && self.role != role {
            self.flush();
        }
        self.role = role.to_vec();
    }

    fn parts(&mut self, role: &[u8], parts: Vec<Vec<u8>>) {
        if role.is_empty() || parts.is_empty() {
            return;
        }
        self.switch_to(role);
        self.parts.extend(parts);
    }

    fn tool_use(&mut self, part: Vec<u8>) {
        self.switch_to(b"assistant");
        self.tool_uses.push(part);
    }

    fn reasoning(&mut self, part: Vec<u8>) {
        self.switch_to(b"assistant");
        self.parts.append(&mut self.tool_uses);
        if gj::get(&part, "type").str() == "thinking"
            && let Some(last) = self.parts.last_mut()
            && gj::get(last, "type").str() == "thinking"
        {
            *last = part;
            return;
        }
        self.parts.push(part);
    }

    /// The messages, and the blocks of every system item that is not a turn, which
    /// belong in the top-level `system`.
    fn finish(mut self) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        self.flush();
        (self.messages, self.system.into_iter().flatten().collect())
    }
}

/// A web search result ending the parts keeps the latest thinking block before tool use.
fn thinking_separator(parts: &[Vec<u8>]) -> Option<Vec<u8>> {
    if gj::get(parts.last()?, "type").str() != "web_search_tool_result" {
        return None;
    }
    parts
        .iter()
        .rev()
        .find(|p| gj::get(p, "type").str() == "thinking")
        .cloned()
}

fn data_url(url: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let trimmed = url.strip_prefix(b"data:").unwrap_or(url);
    match trimmed.windows(8).position(|w| w == b";base64,") {
        Some(i) => {
            let media = if i == 0 {
                b"application/octet-stream".to_vec()
            } else {
                trimmed[..i].to_vec()
            };
            (media, trimmed[i + 8..].to_vec())
        }
        None => (b"application/octet-stream".to_vec(), vec![]),
    }
}

fn image_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let mut url = part.get("image_url").bytes().into_owned();
    if url.is_empty() {
        url = part.get("url").bytes().into_owned();
    }
    if url.is_empty() {
        return None;
    }
    if url.starts_with(b"data:") {
        let (media, data) = data_url(&url);
        if data.is_empty() {
            return None;
        }
        let mut out = br#"{"type":"image","source":{"type":"base64","media_type":"","data":""}}"#.to_vec();
        gj::set_str(&mut out, "source.media_type", media);
        gj::set_str(&mut out, "source.data", data);
        return Some(out);
    }
    let mut out = br#"{"type":"image","source":{"type":"url","url":""}}"#.to_vec();
    gj::set_str(&mut out, "source.url", url);
    Some(out)
}

/// A Responses `input_file` as a Claude document ([`claude_document`]): `None` when it
/// has nothing Anthropic can read (an OpenAI file ID only); bytes no document source
/// takes are refused through `drops` (#243), where Go v8.0.35 sent any media type as a
/// base64 document.
fn file_part(part: &Res<'_>, drops: &mut common::UserTurnDrops) -> Option<Vec<u8>> {
    match claude_document(
        &part.get("file_data").bytes(),
        &part.get("file_url").bytes(),
        &part.get("filename").bytes(),
    ) {
        ClaudeDocument::Block(block) => Some(block),
        ClaudeDocument::Missing => None,
        ClaudeDocument::Unsupported(what) => {
            drops.refuse_part(&what);
            None
        }
    }
}

/// One `message` item: its role, Claude content parts and the type of the first part
/// Claude cannot receive (a file without data, audio).
fn message_parts(item: &Res<'_>, drops: &mut common::UserTurnDrops) -> (Vec<u8>, Vec<Vec<u8>>, Option<&'static str>) {
    let mut role: Vec<u8> = vec![];
    let mut parts = vec![];
    let mut dropped = None;
    let content = item.get("content");
    if content.is_array() {
        content.each(|_, part| {
            let kind = part.get("type").bytes().into_owned();
            match kind.as_slice() {
                b"input_text" | b"output_text" => {
                    let text = part.get("text");
                    if text.exists() {
                        let p = attach_citations(text_part(&text.bytes()), &part.get("annotations"));
                        parts.push(common::attach_cache_control(p, &part));
                    }
                    role = if kind == b"input_text" {
                        b"user".to_vec()
                    } else {
                        b"assistant".to_vec()
                    };
                }
                b"refusal" => {
                    let refusal = part.get("refusal").bytes();
                    if !refusal.is_empty() {
                        parts.push(common::attach_cache_control(text_part(&refusal), &part));
                    }
                    role = b"assistant".to_vec();
                }
                b"input_image" | b"input_file" => {
                    let built = if kind == b"input_image" {
                        image_part(&part)
                    } else {
                        file_part(&part, drops)
                    };
                    if let Some(p) = built {
                        parts.push(common::attach_cache_control(p, &part));
                        if role.is_empty() {
                            role = b"user".to_vec();
                        }
                    } else if kind == b"input_file" {
                        dropped.get_or_insert("input_file");
                    }
                }
                // Claude has no audio block.
                b"input_audio" => {
                    dropped.get_or_insert("input_audio");
                }
                _ => {}
            }
            true
        });
    } else if content.kind == Kind::String && !content.s.is_empty() {
        parts.push(text_part(&content.s));
    }
    if role.is_empty() {
        role = match &*item.get("role").bytes() {
            b"assistant" => b"assistant".to_vec(),
            _ => b"user".to_vec(),
        };
    }
    if let Some(last) = parts.last_mut()
        && !gj::get(last, "cache_control").exists()
    {
        *last = common::attach_cache_control(std::mem::take(last), item);
    }
    (role, parts, dropped)
}

fn reasoning_to_thinking(item: &Res<'_>, preserve: bool) -> Option<Vec<u8>> {
    let encrypted = item.get("encrypted_content").bytes().into_owned();
    let trimmed = trim_space(&encrypted);
    if let Some(rest) = trimmed.strip_prefix(REDACTED_THINKING_PREFIX) {
        let data = trim_space(rest);
        if data.is_empty() {
            return None;
        }
        let mut part = br#"{"type":"redacted_thinking","data":""}"#.to_vec();
        gj::set_str(&mut part, "data", data);
        return Some(part);
    }
    let signature = match compatible_claude_signature(&encrypted) {
        Some(s) => s,
        None if preserve => encrypted,
        None => return None,
    };
    let mut text = reasoning_parts_text(&item.get("summary"));
    if text.is_empty() {
        text = reasoning_parts_text(&item.get("content"));
    }
    let mut part = br#"{"type":"thinking","thinking":"","signature":""}"#.to_vec();
    gj::set_str(&mut part, "thinking", text);
    gj::set_str(&mut part, "signature", signature);
    Some(part)
}

fn reasoning_parts_text(parts: &Res<'_>) -> Vec<u8> {
    let mut out = vec![];
    if parts.is_array() {
        parts.each(|_, part| {
            let text = part.get("text");
            if text.exists() {
                out.extend_from_slice(&text.bytes());
            } else if part.kind == Kind::String {
                out.extend_from_slice(&part.s);
            }
            true
        });
    }
    out
}

fn content_part(part: &Res<'_>, drops: &mut common::UserTurnDrops) -> Option<Vec<u8>> {
    match &*part.get("type").bytes() {
        b"input_text" | b"output_text" => {
            let text = part.get("text");
            text.exists().then(|| text_part(&text.bytes()))
        }
        b"input_image" => image_part(part),
        b"input_file" => file_part(part, drops),
        _ => None,
    }
}

/// A part of a tool output array as a Claude block. A Claude `tool_result` takes text,
/// images and documents; audio, video, and an image or file Anthropic cannot read are
/// refused through `drops` (CLIProxyAPI f08cb931) rather than dropped, which could leave
/// the raw array, base64 included, as the result's text.
fn tool_output_part(part: &Res<'_>, drops: &mut common::UserTurnDrops) -> Option<Vec<u8>> {
    let kind = part.get("type");
    match &*kind.bytes() {
        b"input_image" => {
            let image = image_part(part);
            if image.is_none() {
                drops.refuse_part("input_image in a tool output without an image_url");
            }
            image
        }
        b"input_file" => {
            let file = file_part(part, drops);
            if file.is_none() {
                // The first refusal is reported, so bytes file_part refused keep their name.
                drops.refuse_part("input_file in a tool output without file_data or an http(s) file_url");
            }
            file
        }
        b"input_audio" | b"audio" | b"input_video" | b"video" | b"video_url" => {
            drops.refuse_part(&format!("{} in a tool output", kind.str()));
            None
        }
        _ => content_part(part, drops),
    }
}

fn visible(part: &[u8]) -> bool {
    gj::get(part, "type").str() != "text" || !trim_space(&gj::get(part, "text").bytes()).is_empty()
}

const EMPTY_RESULT: &[u8] = br#"{"type":"text","text":"Tool result was empty."}"#;

/// `attachClaudeCacheControl`: `src`'s valid `cache_control` on `dst`, unless `dst` is a
/// block that cannot hold a breakpoint (thinking, blank text). Whether it was attached.
fn attach_marker(dst: &mut Vec<u8>, src: &Res<'_>) -> bool {
    let cc = src.get("cache_control");
    if !common::valid_cache_control(&cc) {
        return false;
    }
    match &*gj::get(dst, "type").bytes() {
        b"thinking" | b"redacted_thinking" => return false,
        b"text" if trim_space(&gj::get(dst, "text").bytes()).is_empty() => return false,
        _ => {}
    }
    gj::set_raw(dst, "cache_control", &cc.raw)
}

/// A tool output with no matching call, as user content. Each part keeps its own
/// marker; a dropped blank part's marker moves to the part before it, and the output
/// item's marker goes on the last part when that has none (Go 8cab158f).
fn standalone_tool_output(item: &Res<'_>, output: &Res<'_>, drops: &mut common::UserTurnDrops) -> Vec<Vec<u8>> {
    let mut dropped_marker = None;
    if output.is_array() {
        let mut parts: Vec<Vec<u8>> = vec![];
        // Whether the last kept part holds a marker, tracked rather than read back so a
        // run of blank parts after a large document does not rescan it each time.
        let mut last_marked = false;
        output.each(|_, part| {
            let Some(mut p) = tool_output_part(&part, drops) else {
                return true;
            };
            if !visible(&p) {
                match parts.last_mut() {
                    Some(prev) if !last_marked => last_marked = attach_marker(prev, &part),
                    Some(_) => {}
                    None if common::valid_cache_control(&part.get("cache_control")) => {
                        dropped_marker = Some(part);
                    }
                    None => {}
                }
                return true;
            }
            last_marked = attach_marker(&mut p, &part);
            parts.push(p);
            true
        });
        if let Some(last) = parts.last_mut() {
            if !last_marked {
                attach_marker(last, item);
            }
            return parts;
        }
    }
    let text = output.bytes();
    if output.is_array() || trim_space(&text).is_empty() {
        let mut empty = EMPTY_RESULT.to_vec();
        if !dropped_marker.is_some_and(|part| attach_marker(&mut empty, &part)) {
            attach_marker(&mut empty, item);
        }
        return vec![empty];
    }
    let mut part = text_part(&text);
    attach_marker(&mut part, item);
    vec![part]
}

/// The tool_result `content` for `output`, and the last output part with a valid
/// `cache_control`, which belongs on the tool_result block itself.
fn tool_result_content<'a>(
    mut result: Vec<u8>,
    output: &Res<'a>,
    drops: &mut common::UserTurnDrops,
) -> (Vec<u8>, Option<Res<'a>>) {
    if !output.is_array() {
        gj::set_str(&mut result, "content", output.bytes());
        return (result, None);
    }
    let mut parts: Vec<Vec<u8>> = vec![];
    let mut media = false;
    let mut marker = None;
    output.each(|_, part| {
        if let Some(p) = tool_output_part(&part, drops) {
            media |= matches!(gj::get(&p, "type").str().as_ref(), "image" | "document");
            parts.push(p);
            if common::valid_cache_control(&part.get("cache_control")) {
                marker = Some(part);
            }
        }
        true
    });
    if parts.is_empty() {
        gj::set_str(&mut result, "content", &output.raw);
        return (result, marker);
    }
    if parts.len() == 1 && !media && gj::get(&parts[0], "type").str() == "text" {
        let text = gj::get(&parts[0], "text").bytes().into_owned();
        gj::set_str(&mut result, "content", text);
        return (result, marker);
    }
    gj::delete(&mut result, "content");
    gj::set_raw(&mut result, "content", gj::join(&parts));
    (result, marker)
}

fn strip_trailing_thinking(messages: &mut Vec<Vec<u8>>) {
    let Some(last) = messages.last() else {
        return;
    };
    if !is_role(last, "assistant") {
        return;
    }
    let content = gj::get(last, "content");
    if !content.is_array() {
        return;
    }
    let parts = content.array();
    let mut end = parts.len();
    while end > 0
        && matches!(
            trim_space(&parts[end - 1].get("type").bytes()),
            b"thinking" | b"redacted_thinking"
        )
    {
        end -= 1;
    }
    if end == parts.len() {
        return;
    }
    if end == 0 {
        messages.pop();
        return;
    }
    let kept: Vec<Vec<u8>> = parts[..end].iter().map(|p| p.raw.to_vec()).collect();
    let mut msg = last.clone();
    set_content(&mut msg, &kept);
    *messages.last_mut().unwrap() = msg;
}

fn block_ids(content: &Res<'_>, kind: &str, key: &str) -> Vec<Vec<u8>> {
    let mut ids = vec![];
    content.each(|_, block| {
        if block.get("type").str() == kind {
            ids.push(block.get(key).bytes().into_owned());
        }
        true
    });
    ids
}

/// repairClaudeToolPairing: every tool_use gets a tool_result in the next user message
/// (synthesized as interrupted when missing), and tool_results without a matching
/// tool_use become text.
fn repair_tool_pairing(mut messages: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut previous: HashSet<Vec<u8>> = HashSet::new();
    let mut out = Vec::with_capacity(messages.len() + 1);
    for i in 0..messages.len() {
        let mut msg = messages[i].clone();
        let role = gj::get(&msg, "role").bytes().into_owned();
        if role == b"user"
            && let Some(rebuilt) = normalize_tool_result_message(&msg, &previous)
        {
            msg = rebuilt;
            messages[i] = msg.clone();
        }
        out.push(msg.clone());
        previous.clear();
        if role != b"assistant" {
            continue;
        }
        let ids: Vec<Vec<u8>> = block_ids(&gj::get(&msg, "content"), "tool_use", "id")
            .into_iter()
            .filter(|id| !id.is_empty())
            .collect();
        previous.extend(ids.iter().cloned());
        if ids.is_empty() {
            continue;
        }
        let next_user = i + 1 < messages.len() && &*gj::get(&messages[i + 1], "role").bytes() == b"user";
        let answered: HashSet<Vec<u8>> = if next_user {
            block_ids(&gj::get(&messages[i + 1], "content"), "tool_result", "tool_use_id")
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let mut synthesized: Vec<Vec<u8>> = vec![];
        for id in &ids {
            if answered.contains(id) {
                continue;
            }
            let mut part = br#"{"type":"tool_result","tool_use_id":"","is_error":true,"content":"Tool call was interrupted before any output was recorded."}"#.to_vec();
            gj::set_str(&mut part, "tool_use_id", id);
            synthesized.push(part);
        }
        if synthesized.is_empty() {
            continue;
        }
        let mut user = br#"{"role":"user","content":[]}"#.to_vec();
        if next_user {
            let next = gj::get(&messages[i + 1], "content");
            if next.is_array() {
                next.each(|_, block| {
                    synthesized.push(block.raw.to_vec());
                    true
                });
            } else if next.kind == Kind::String {
                synthesized.push(text_part(&next.s));
            }
            gj::set_raw(&mut user, "content", gj::join(&synthesized));
            messages[i + 1] = user;
        } else {
            gj::set_raw(&mut user, "content", gj::join(&synthesized));
            out.push(user);
        }
    }
    out
}

fn normalize_tool_result_message(msg: &[u8], answered: &HashSet<Vec<u8>>) -> Option<Vec<u8>> {
    let content = gj::get(msg, "content");
    if !content.is_array() {
        return None;
    }
    let (mut results, mut others) = (vec![], vec![]);
    let (mut seen_other, mut changed) = (false, false);
    content.each(|_, block| {
        if block.get("type").str() == "tool_result" {
            if !answered.contains(&*block.get("tool_use_id").bytes()) {
                changed = true;
                seen_other = true;
                let mut text = tool_result_text_parts(&block);
                if text.is_empty() {
                    text.push(EMPTY_RESULT.to_vec());
                }
                // The orphan's breakpoint stays on the text it folds into (Go 8cab158f).
                if let Some(last) = text.last_mut()
                    && !gj::get(last, "cache_control").exists()
                {
                    attach_marker(last, &block);
                }
                others.extend(text);
                return true;
            }
            results.push(block.raw.to_vec());
            changed |= seen_other;
            return true;
        }
        seen_other = true;
        others.push(block.raw.to_vec());
        true
    });
    if !changed {
        return None;
    }
    results.extend(others);
    let mut user = br#"{"role":"user","content":[]}"#.to_vec();
    gj::set_raw(&mut user, "content", gj::join(&results));
    Some(user)
}

fn tool_result_text_parts(block: &Res<'_>) -> Vec<Vec<u8>> {
    let content = block.get("content");
    if content.is_array() {
        let mut parts = vec![];
        content.each(|_, part| {
            let mut raw = part.raw.to_vec();
            if part.get("type").bytes().is_empty() {
                gj::set_str(&mut raw, "type", "text");
            }
            if visible(&raw) {
                parts.push(raw);
            }
            true
        });
        return parts;
    }
    let text = content.bytes();
    if trim_space(&text).is_empty() {
        return vec![];
    }
    vec![text_part(&text)]
}

// ---------------------------------------------------------------------------------------
// Responses input helpers (common/responses.go)

/// common.ExtractResponsesCallID.
pub(crate) fn extract_call_id(node: &Res<'_>) -> Vec<u8> {
    for key in ["call_id", "tool_call_id", "callId"] {
        let id = trim_space(&node.get(key).bytes()).to_vec();
        if !id.is_empty() {
            return id;
        }
    }
    let id = trim_space(&node.get("id").bytes()).to_vec();
    if id.starts_with(b"fco_") { vec![] } else { id }
}

fn is_output_type(item: &Res<'_>) -> bool {
    matches!(
        &*item.get("type").bytes(),
        b"function_call_output" | b"custom_tool_call_output"
    )
}

/// common.NormalizeResponsesToolCallOutputs: assigns call IDs to outputs that lack one,
/// matching pending calls by explicit ID, then by name, then in order.
pub(crate) fn normalize_tool_call_outputs<'a>(items: Vec<Res<'a>>) -> Vec<Res<'a>> {
    let mut normalized = items.clone();
    let mut explicit: HashMap<Vec<u8>, i64> = HashMap::new();
    for item in &items {
        if is_output_type(item) {
            let id = extract_call_id(item);
            if !id.is_empty() {
                *explicit.entry(id).or_default() += 1;
            }
        }
    }
    let mut pending: Vec<Vec<u8>> = vec![];
    let mut pending_names: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut i = 0;
    while i < normalized.len() {
        let item = normalized[i].clone();
        match &*item.get("type").bytes() {
            b"function_call" | b"custom_tool_call" => {
                let id = extract_call_id(&item);
                if !id.is_empty() {
                    pending_names.insert(id.clone(), item.get("name").bytes().into_owned());
                    pending.push(id);
                }
                i += 1;
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                let start = i;
                while i < normalized.len() && is_output_type(&normalized[i]) {
                    i += 1;
                }
                if pending.is_empty() {
                    continue;
                }
                let outputs: Vec<Res<'a>> = normalized[start..i].to_vec();
                let mut used = vec![false; outputs.len()];
                let mut matched: Vec<Option<usize>> = vec![None; pending.len()];
                for (p, id) in pending.iter().enumerate() {
                    if let Some(o) = (0..outputs.len()).find(|&o| !used[o] && extract_call_id(&outputs[o]) == *id) {
                        used[o] = true;
                        matched[p] = Some(o);
                        *explicit.entry(id.clone()).or_default() -= 1;
                    }
                }
                let unmatched_name = |o: &Res<'a>| trim_space(&o.get("name").bytes()).to_vec();
                for (p, id) in pending.iter().enumerate() {
                    if matched[p].is_some() || explicit.get(id).copied().unwrap_or(0) > 0 {
                        continue;
                    }
                    let expected = pending_names.get(id).cloned().unwrap_or_default();
                    if expected.is_empty() {
                        continue;
                    }
                    if let Some(o) = (0..outputs.len()).find(|&o| {
                        !used[o] && extract_call_id(&outputs[o]).is_empty() && {
                            let name = unmatched_name(&outputs[o]);
                            !name.is_empty() && name == expected
                        }
                    }) {
                        used[o] = true;
                        matched[p] = Some(o);
                    }
                }
                for (p, id) in pending.iter().enumerate() {
                    if matched[p].is_some() || explicit.get(id).copied().unwrap_or(0) > 0 {
                        continue;
                    }
                    let expected = pending_names.get(id).cloned().unwrap_or_default();
                    if let Some(o) = (0..outputs.len()).find(|&o| {
                        !used[o] && extract_call_id(&outputs[o]).is_empty() && {
                            let name = unmatched_name(&outputs[o]);
                            name.is_empty() || expected.is_empty() || name == expected
                        }
                    }) {
                        used[o] = true;
                        matched[p] = Some(o);
                    }
                }
                let mut remaining = vec![];
                for (p, id) in pending.iter().enumerate() {
                    let Some(o) = matched[p] else {
                        remaining.push(id.clone());
                        continue;
                    };
                    if *outputs[o].get("call_id").bytes() != **id {
                        let mut raw = outputs[o].raw.to_vec();
                        gj::set_str(&mut raw, "call_id", id);
                        normalized[start + o] = gj::parse(&raw).into_owned();
                    }
                }
                pending = remaining;
            }
            _ => i += 1,
        }
    }
    normalized
}

/// normalizeCodexAgentMessages: Codex `agent_message` items become user messages, with
/// encrypted parts turned into input text.
fn normalize_codex_agent_messages(payload: &[u8]) -> Vec<u8> {
    let input = gj::get(payload, "input");
    if !input.is_array() {
        return payload.to_vec();
    }
    let mut updated = payload.to_vec();
    let mut changed = false;
    for (index, item) in input.array().iter().enumerate() {
        if trim_space(&item.get("type").bytes()) != b"agent_message" {
            continue;
        }
        let item_path = format!("input.{index}");
        let content = item.get("content");
        if content.is_array() {
            for (part_index, part) in content.array().iter().enumerate() {
                if trim_space(&part.get("type").bytes()) != b"encrypted_content" {
                    continue;
                }
                let enc = part.get("encrypted_content");
                if enc.kind != Kind::String {
                    continue;
                }
                let path = format!("{item_path}.content.{part_index}");
                if !gj::set_str(&mut updated, &format!("{path}.type"), "input_text")
                    || !gj::set_str(&mut updated, &format!("{path}.text"), &enc.s)
                    || !gj::delete(&mut updated, &format!("{path}.encrypted_content"))
                {
                    return payload.to_vec();
                }
            }
        }
        if !gj::set_str(&mut updated, &format!("{item_path}.role"), "user")
            || !gj::set_str(&mut updated, &format!("{item_path}.type"), "message")
        {
            return payload.to_vec();
        }
        changed = true;
    }
    if changed { updated } else { payload.to_vec() }
}

// ---------------------------------------------------------------------------------------
// Tool declarations and Claude-safe names (*_request.go, *_tool_names.go)

/// util.QualifyResponsesNamespaceToolName.
pub(crate) fn qualify_namespace_name(namespace: &[u8], child: &[u8]) -> Vec<u8> {
    let child = trim_space(child);
    let namespace = trim_space(namespace);
    if child.is_empty() || namespace.is_empty() || child.starts_with(b"mcp__") {
        return child.to_vec();
    }
    let mut prefixed = namespace.to_vec();
    prefixed.extend_from_slice(b"__");
    if child == namespace || child.starts_with(&prefixed) {
        return child.to_vec();
    }
    if namespace.ends_with(b"__") {
        return [namespace, child].concat();
    }
    [&prefixed[..], child].concat()
}

fn unsupported_builtin(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"image_generation" | b"file_search" | b"code_interpreter" | b"computer_use_preview"
    )
}

pub(crate) fn tool_name(tool: &Res<'_>) -> Vec<u8> {
    let name = trim_space(&tool.get("name").bytes()).to_vec();
    if !name.is_empty() {
        return name;
    }
    trim_space(&tool.get("function.name").bytes()).to_vec()
}

#[derive(Clone)]
pub(crate) struct Descriptor<'a> {
    pub name: Vec<u8>,
    pub child_name: Vec<u8>,
    pub namespace: Vec<u8>,
    pub kind: Vec<u8>,
    pub tool: Res<'a>,
    /// 0 top-level tools, n the nth additional_tools item, [`DISCOVERED`]
    /// tool_search_output results.
    pub priority: usize,
    pub direct: bool,
    pub order: usize,
    /// The Codex client tool_search declaration, which exists only with tool search on.
    pub client_search: bool,
}

/// Tools a tool_search_output loaded rank after every declared tool, so they append to
/// tools[] in discovery order.
const DISCOVERED: usize = usize::MAX;

/// responsesToolDescriptors: top-level tools, then additional_tools items, then (with
/// tool search) the tools tool_search_output items loaded, with namespace children
/// qualified. While the client tool_search declaration owns its name, declared
/// `defer_loading` tools stay hidden until a tool_search_output loads them.
pub(crate) fn tool_descriptors<'a>(root: &Res<'a>, tool_search: bool) -> Vec<Descriptor<'a>> {
    let mut sources: Vec<(Res<'a>, usize)> = vec![];
    let tools = root.get("tools");
    if tools.is_array() {
        sources.push((tools, 0));
    }
    let input = root.get("input");
    if input.is_array() {
        let mut additional = 0;
        input.each(|_, item| {
            if item.get("type").str() == "additional_tools" {
                let tools = item.get("tools");
                if tools.is_array() {
                    additional += 1;
                    sources.push((tools, additional));
                }
            }
            true
        });
        if tool_search {
            input.each(|_, item| {
                if item.get("type").str() == "tool_search_output" {
                    let tools = item.get("tools");
                    if tools.is_array() {
                        sources.push((tools, DISCOVERED));
                    }
                }
                true
            });
        }
    }
    let mut out: Vec<Descriptor<'a>> = vec![];
    for (tools, priority) in sources {
        append_descriptors(&mut out, &tools, priority, tool_search);
    }
    if !client_search_wins(&out) {
        return out;
    }
    let mut kept: Vec<Descriptor<'a>> = Vec::with_capacity(out.len());
    for mut d in out {
        if d.priority != DISCOVERED && d.tool.get("defer_loading").bool() {
            continue;
        }
        d.order = kept.len();
        kept.push(d);
    }
    kept
}

/// responsesClientToolSearchWins: the client tool_search declaration owns the
/// `tool_search` name. A same-named function that wins instead leaves no search tool,
/// so deferred tools must stay declared.
fn client_search_wins(descriptors: &[Descriptor<'_>]) -> bool {
    let mut winner: Option<&Descriptor<'_>> = None;
    for d in descriptors.iter().filter(|d| d.name == TOOL_SEARCH) {
        if winner.is_none_or(|w| precedes(d, w)) {
            winner = Some(d);
        }
    }
    winner.is_some_and(|w| w.client_search)
}

/// appendResponsesToolDescriptors: the descriptors of one tools array.
fn append_descriptors<'a>(out: &mut Vec<Descriptor<'a>>, tools: &Res<'a>, priority: usize, tool_search: bool) {
    let add = |out: &mut Vec<Descriptor<'a>>,
               tool: Res<'a>,
               name: Vec<u8>,
               child: Vec<u8>,
               ns: Vec<u8>,
               kind: &[u8],
               priority: usize,
               direct: bool| {
        if name.is_empty() {
            return;
        }
        let order = out.len();
        out.push(Descriptor {
            name,
            child_name: child,
            namespace: ns,
            kind: kind.to_vec(),
            tool,
            priority,
            direct,
            order,
            client_search: false,
        });
    };
    {
        tools.each(|_, tool| {
            let kind = trim_space(&tool.get("type").bytes()).to_vec();
            match kind.as_slice() {
                b"" | b"function" => add(
                    out,
                    tool.clone(),
                    tool_name(&tool),
                    vec![],
                    vec![],
                    b"function",
                    priority,
                    true,
                ),
                b"custom" => add(
                    out,
                    tool.clone(),
                    tool_name(&tool),
                    vec![],
                    vec![],
                    b"custom",
                    priority,
                    true,
                ),
                b"namespace" => {
                    let namespace = trim_space(&tool.get("name").bytes()).to_vec();
                    let children = tool.get("tools");
                    if children.is_array() {
                        children.each(|_, child| {
                            let child_name = tool_name(&child);
                            if child_name.is_empty() {
                                return true;
                            }
                            let qualified = qualify_namespace_name(&namespace, &child_name);
                            let ckind = trim_space(&child.get("type").bytes()).to_vec();
                            let ckind: &[u8] = match ckind.as_slice() {
                                b"" | b"function" => b"function",
                                b"custom" => b"custom",
                                _ => return true,
                            };
                            add(
                                out,
                                child.clone(),
                                qualified,
                                child_name,
                                namespace.clone(),
                                ckind,
                                priority,
                                false,
                            );
                            true
                        });
                    }
                }
                b"tool_search" if tool_search => {
                    // Hosted search cannot run on Claude, and the raw declaration must
                    // never reach Claude, so only client search is kept.
                    if is_client_tool_search(&tool) {
                        add(
                            out,
                            tool.clone(),
                            TOOL_SEARCH.to_vec(),
                            vec![],
                            vec![],
                            b"tool_search",
                            priority,
                            true,
                        );
                        if let Some(last) = out.last_mut() {
                            last.client_search = true;
                        }
                    }
                }
                b"web_search" => {
                    let access = tool.get("external_web_access");
                    if access.exists() && !access.bool() {
                        return true;
                    }
                    let mut name = trim_space(&tool.get("name").bytes()).to_vec();
                    if name.is_empty() {
                        name = b"web_search".to_vec();
                    }
                    add(out, tool.clone(), name, vec![], vec![], b"web_search", priority, true);
                }
                _ => {
                    if !unsupported_builtin(&kind) {
                        let name = trim_space(&tool.get("name").bytes()).to_vec();
                        add(out, tool.clone(), name, vec![], vec![], &kind, priority, true);
                    }
                }
            }
            true
        });
    }
}

/// responsesToolDescriptorPrecedes: top-level beats additional_tools beats discovered,
/// direct beats namespaced, then first wins. An earlier additional_tools item beats a
/// later one, so a tool added later never changes one already sent.
fn precedes(d: &Descriptor<'_>, c: &Descriptor<'_>) -> bool {
    if d.priority != c.priority {
        d.priority < c.priority
    } else if d.direct != c.direct {
        d.direct
    } else {
        d.order < c.order
    }
}

/// responsesToolWinners: the descriptor each name resolves to ([`precedes`]).
pub(crate) fn tool_winners(descriptors: &[Descriptor<'_>]) -> HashMap<Vec<u8>, usize> {
    let mut winners: HashMap<Vec<u8>, usize> = HashMap::new();
    for d in descriptors {
        if winners.get(&d.name).is_none_or(|&w| precedes(d, &descriptors[w])) {
            winners.insert(d.name.clone(), d.order);
        }
    }
    winners
}

fn tool_name_map(
    descriptors: &[Descriptor<'_>],
    winners: &HashMap<Vec<u8>, usize>,
    accepted: &HashSet<Vec<u8>>,
) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut map: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let wins = |d: &Descriptor<'_>| winners.get(&d.name) == Some(&d.order);
    for d in descriptors {
        if wins(d) && d.direct && accepted.contains(&d.name) {
            map.insert(d.name.clone(), d.name.clone());
        }
    }
    for d in descriptors {
        if !wins(d) || d.direct || d.child_name.is_empty() || !accepted.contains(&d.name) {
            continue;
        }
        map.entry(d.child_name.clone()).or_insert_with(|| d.name.clone());
    }
    map
}

fn tool_description(tool: &Res<'_>) -> Vec<u8> {
    let description = tool.get("description").bytes().into_owned();
    if !description.is_empty() {
        return description;
    }
    tool.get("function.description").bytes().into_owned()
}

fn tool_parameters<'a>(tool: &Res<'a>) -> Option<Res<'a>> {
    [
        "parameters",
        "parametersJsonSchema",
        "input_schema",
        "function.parameters",
        "function.parametersJsonSchema",
    ]
    .iter()
    .map(|p| tool.get(p))
    .find(Res::exists)
}

/// The Claude input schema of a function declaration, before property-key renames.
fn function_schema(tool: &Res<'_>) -> ToolSchema {
    let params = tool_parameters(tool);
    claude_schema::tool_input_schema(Some(params.as_ref().map_or(&b""[..], |p| &p.raw)))
}

/// The property-key renames a function declaration needs on Claude (#77).
pub(crate) fn function_property_keys(d: &Descriptor<'_>) -> Option<PropertyKeys> {
    if d.kind != b"function" || d.client_search {
        return None;
    }
    PropertyKeys::of(&function_schema(&d.tool).schema)
}

/// The refusal of a function the client declared with `strict: true` whose schema the
/// fold widens (#260). Responses documents a strict call's arguments as always matching
/// the schema and refuses such a schema itself; an omitted `strict` falls back to best
/// effort there, as `false` is, and gets the fold.
fn strict_refusal(d: &Descriptor<'_>) -> Option<Error> {
    if d.kind != b"function" || d.client_search {
        return None;
    }
    let mut strict = d.tool.get("strict");
    if !strict.exists() {
        strict = d.tool.get("function.strict");
    }
    if strict.kind != Kind::True {
        return None;
    }
    function_schema(&d.tool).strict_refusal(&d.name)
}

fn descriptor_to_claude(d: &Descriptor<'_>, claude_name: &[u8]) -> Option<Vec<u8>> {
    let mut name = claude_name.to_vec();
    if name.is_empty() && !d.direct {
        name = d.name.clone();
    }
    let name = trim_space(&name).to_vec();
    if d.client_search {
        return Some(tool_search_tool_to_claude(&d.tool, claude_name));
    }
    let fallback = || common::sanitize_claude_function_name(&tool_name(&d.tool));
    match d.kind.as_slice() {
        b"function" => {
            let name = if name.is_empty() { fallback() } else { name };
            if name.is_empty() {
                return None;
            }
            let mut t = br#"{"name":"","description":"","input_schema":{"type":"object","properties":{}}}"#.to_vec();
            gj::set_str(&mut t, "name", name);
            let description = tool_description(&d.tool);
            if !description.is_empty() {
                gj::set_str(&mut t, "description", description);
            }
            let mut schema = function_schema(&d.tool).schema;
            if let Some(keys) = PropertyKeys::of(&schema) {
                schema = keys.schema(&schema);
            }
            gj::set_raw(&mut t, "input_schema", schema);
            t = common::attach_cache_control(t, &d.tool);
            if !gj::get(&t, "cache_control").exists() {
                t = common::attach_cache_control(t, &d.tool.get("function"));
            }
            Some(t)
        }
        b"custom" => {
            let name = if name.is_empty() { fallback() } else { name };
            if name.is_empty() {
                return None;
            }
            let mut t = br#"{"name":"","description":"","input_schema":{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}}"#.to_vec();
            gj::set_str(&mut t, "name", name);
            let description = tool_description(&d.tool);
            if !description.is_empty() {
                gj::set_str(&mut t, "description", description);
            }
            if crate::translation::apply_patch::is_custom_tool(&d.tool) {
                gj::set_str(
                    &mut t,
                    "description",
                    crate::translation::apply_patch::description(&d.tool),
                );
                gj::set_raw(&mut t, "input_schema", crate::translation::apply_patch::PARAMETERS);
            }
            Some(common::attach_cache_control(t, &d.tool))
        }
        b"web_search" => {
            let tool = &d.tool;
            let access = tool.get("external_web_access");
            if access.exists() && !access.bool() {
                return None;
            }
            let mut name = trim_space(&tool.get("name").bytes()).to_vec();
            if name.is_empty() {
                name = b"web_search".to_vec();
            }
            let mut t = br#"{"type":"web_search_20250305","name":""}"#.to_vec();
            gj::set_str(&mut t, "name", name);
            let max_uses = tool.get("max_uses");
            if max_uses.exists() {
                gj::set_int(&mut t, "max_uses", max_uses.int());
            }
            let domains = tool.get("filters.allowed_domains");
            if domains.is_array() {
                gj::set_raw(&mut t, "allowed_domains", &domains.raw);
            }
            let location = tool.get("user_location");
            if location.is_object() {
                gj::set_raw(&mut t, "user_location", &location.raw);
            }
            Some(t)
        }
        kind => {
            if unsupported_builtin(kind) || d.tool.get("name").bytes().is_empty() {
                return None;
            }
            Some(d.tool.raw.to_vec())
        }
    }
}

/// Claude-safe tool names: valid names are kept, invalid ones sanitized when that stays
/// unique, otherwise suffixed with a hash.
pub(crate) struct ToolNames {
    to_claude: HashMap<Vec<u8>, Vec<u8>>,
    from_claude: HashMap<Vec<u8>, Vec<u8>>,
    /// Name, with or without its namespace -> the first declared tool that has it, its
    /// [`Descriptor::priority`] and that of the second one, which makes it ambiguous.
    bare: HashMap<Vec<u8>, (Vec<u8>, usize, Option<usize>)>,
}

fn valid_claude_name(name: &[u8]) -> bool {
    (1..=64).contains(&name.len())
        && name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

impl ToolNames {
    pub(crate) fn build(root: &Res<'_>, tool_search: bool) -> Self {
        let descriptors = tool_descriptors(root, tool_search);
        let winners = tool_winners(&descriptors);
        Self::with_descriptors(root, &descriptors, &winners)
    }

    pub(crate) fn with_descriptors(
        root: &Res<'_>,
        descriptors: &[Descriptor<'_>],
        winners: &HashMap<Vec<u8>, usize>,
    ) -> Self {
        let mut names = ToolNames {
            to_claude: HashMap::new(),
            from_claude: HashMap::new(),
            bare: HashMap::new(),
        };
        let mut taken: HashSet<Vec<u8>> = HashSet::new();
        // One group per source, so a tool added later never renames an earlier one.
        let mut declared: BTreeMap<usize, Vec<Vec<u8>>> = BTreeMap::new();
        // A search can load another tool with the same name later, so with one only
        // returned calls resolve.
        let searched = descriptors.iter().any(|d| d.client_search || d.priority == DISCOVERED);
        for d in descriptors {
            if winners.get(&d.name) != Some(&d.order) {
                continue;
            }
            let from = if searched { usize::MAX } else { d.priority };
            for bare in [&d.name, &d.child_name].into_iter().take(if d.direct { 1 } else { 2 }) {
                let first = names.bare.entry(bare.clone());
                first
                    .and_modify(|(_, _, until)| *until = until.or(Some(from)))
                    .or_insert((d.name.clone(), from, None));
            }
            match d.kind.as_slice() {
                b"function" | b"custom" => declared.entry(d.priority).or_default().push(d.name.clone()),
                _ => names.assign(d.name.clone(), d.name.clone(), &mut taken),
            }
        }
        for group in declared.values() {
            names.allocate(group, &mut taken);
        }
        names.allocate(&history_tool_identities(root, &names), &mut taken);
        names
    }

    /// The only tool declared up to `source` with this name (Go a2f21893).
    fn resolve(&self, bare: &[u8], source: usize) -> Option<&Vec<u8>> {
        let (name, from, until) = self.bare.get(bare)?;
        (*from <= source && until.is_none_or(|until| source < until)).then_some(name)
    }

    /// The tool a history call names, among those declared before it: a tool added later
    /// must not change it.
    fn call_identity(&self, item: &Res<'_>, source: usize) -> Vec<u8> {
        let name = item.get("name").bytes().into_owned();
        let namespace = trim_space(&item.get("namespace").bytes()).to_vec();
        if !namespace.is_empty() {
            return qualify_namespace_name(&namespace, &name);
        }
        self.resolve(&name, source).cloned().unwrap_or(name)
    }

    pub(crate) fn claude_name(&self, identity: &[u8]) -> Vec<u8> {
        match self.to_claude.get(identity) {
            Some(name) => name.clone(),
            None => common::sanitize_claude_function_name(identity),
        }
    }

    pub(crate) fn identity(&self, claude_name: &[u8]) -> Vec<u8> {
        self.from_claude
            .get(claude_name)
            .filter(|identity| *identity != claude_name)
            .or_else(|| self.resolve(claude_name, usize::MAX))
            .cloned()
            .unwrap_or_else(|| claude_name.to_vec())
    }

    fn assign(&mut self, identity: Vec<u8>, name: Vec<u8>, taken: &mut HashSet<Vec<u8>>) {
        self.from_claude.insert(name.clone(), identity.clone());
        taken.insert(name.clone());
        self.to_claude.insert(identity, name);
    }

    fn allocate(&mut self, identities: &[Vec<u8>], taken: &mut HashSet<Vec<u8>>) {
        let mut changed = vec![];
        let mut seen = HashSet::new();
        for id in identities {
            if self.to_claude.contains_key(id) || id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            if valid_claude_name(id) && !taken.contains(id) {
                self.assign(id.clone(), id.clone(), taken);
                continue;
            }
            changed.push(id.clone());
        }
        let mut count: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for id in &changed {
            *count.entry(common::sanitize_claude_function_name(id)).or_default() += 1;
        }
        let mut hashed = vec![];
        for id in changed {
            let base = common::sanitize_claude_function_name(&id);
            if count[&base] == 1 && !taken.contains(&base) {
                self.assign(id, base, taken);
            } else {
                hashed.push(id);
            }
        }
        hashed.sort();
        for id in hashed {
            let mut base = common::sanitize_claude_function_name(&id);
            base.truncate(53);
            for n in 0.. {
                let mut seed = id.clone();
                if n > 0 {
                    seed.push(0);
                    seed.extend_from_slice(n.to_string().as_bytes());
                }
                let digest = common::hex(&Sha256::digest(&seed));
                let mut name = base.clone();
                name.push(b'_');
                name.extend_from_slice(&digest.as_bytes()[..10]);
                if !taken.contains(&name) {
                    self.assign(id, name, taken);
                    break;
                }
            }
        }
    }
}

fn history_tool_identities(root: &Res<'_>, names: &ToolNames) -> Vec<Vec<u8>> {
    let mut ids = vec![];
    let input = root.get("input");
    if input.is_array() {
        let mut source = 0;
        input.each(|_, item| {
            if item.get("type").str() == "additional_tools" {
                source += usize::from(item.get("tools").is_array());
            }
            if matches!(&*item.get("type").bytes(), b"function_call" | b"custom_tool_call") {
                let name = names.call_identity(&item, source);
                if !name.is_empty() {
                    ids.push(name);
                }
            }
            true
        });
    }
    ids
}

/// splitResponsesQualifiedFunctionCallFromRequest: a Claude tool name back to the
/// client's `(name, namespace)`.
pub(crate) fn split_qualified_call(request: &[u8], qualified: &[u8], tool_search: bool) -> (Vec<u8>, Vec<u8>) {
    let qualified = trim_space(qualified);
    if qualified.is_empty() {
        return (vec![], vec![]);
    }
    let root = gj::parse(request);
    let descriptors = tool_descriptors(&root, tool_search);
    let winners = tool_winners(&descriptors);
    let identity = ToolNames::with_descriptors(&root, &descriptors, &winners).identity(qualified);
    match winners.get(&identity).map(|&o| &descriptors[o]) {
        Some(d) if !d.direct => (d.child_name.clone(), d.namespace.clone()),
        _ => (identity, vec![]),
    }
}

// ---------------------------------------------------------------------------------------
// Web search (*_web_search.go)

pub(crate) fn web_search_call_id(claude_tool_use_id: &[u8]) -> Vec<u8> {
    [WEB_SEARCH_ID_PREFIX, claude_tool_use_id].concat()
}

fn web_search_tool_use_id(item_id: &[u8]) -> Vec<u8> {
    let body = trim_space(item_id);
    let body = body.strip_prefix(WEB_SEARCH_ID_PREFIX).unwrap_or(body);
    let body = body.strip_prefix(SERVER_TOOL_ID_PREFIX).unwrap_or(body);
    let mut sanitized = vec![];
    let mut i = 0;
    while i < body.len() {
        let (c, n) = gj::decode_rune(&body[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => sanitized.push(c as u8),
            _ => sanitized.push(b'_'),
        }
        i += n;
    }
    if sanitized.is_empty() {
        return vec![];
    }
    [SERVER_TOOL_ID_PREFIX, &sanitized].concat()
}

const WEB_SEARCH_QUERY_PATHS: [&str; 3] = ["action.query", "action.queries.0", "action.url"];

fn web_search_call_query(item: &Res<'_>) -> Vec<u8> {
    WEB_SEARCH_QUERY_PATHS
        .iter()
        .map(|p| trim_space(&item.get(p).bytes()).to_vec())
        .find(|q| !q.is_empty())
        .unwrap_or_default()
}

/// Whether [`web_search_call_query`] is non-empty, without keeping a copy.
fn has_web_search_query(item: &Res<'_>) -> bool {
    WEB_SEARCH_QUERY_PATHS
        .iter()
        .any(|p| !trim_space(&item.get(p).bytes()).is_empty())
}

/// Go `responsesWebSearchHistory` (v8.0.67 aadb34f9, df860eb9). A search that a
/// `pause_turn` or `tool_use` stop left open (`in_progress`, no `results`) replays
/// faithfully:
/// - while its assistant run is the tail of the history (no user turn follows; tool
///   outputs do not end the run), it is sent back as a `server_tool_use` without a
///   result, as Anthropic requires;
/// - when a later item of the same run carries the same ID (the continuation's
///   result), the open item is skipped and the later one sends the pair, with the
///   open item's query when it has none.
///
/// Every other `web_search_call` keeps its one-pair-per-item replay. One pass each
/// way keeps the scan linear in the number of items. An inherited query is kept as the
/// index of the item that carries it, moved along a chain of continuations and read
/// once for the one block that sends it, so a long chain neither copies nor retains a
/// large query per item.
struct WebSearchHistory {
    /// Whether a user turn follows each index.
    boundary_after: Vec<bool>,
    skip: HashSet<usize>,
    /// Continuation index -> index of the item whose query it inherits.
    query_source: HashMap<usize, usize>,
}

fn is_open_web_search(item: &Res<'_>) -> bool {
    item.get("type").str() == "web_search_call"
        && String::from_utf8_lossy(trim_space(&item.get("status").bytes())).go_eq_fold("in_progress")
        && !item.get("results").exists()
}

fn is_user_turn(item: &Res<'_>) -> bool {
    let role = item.get("role").bytes();
    let mut kind = item.get("type").bytes();
    if kind.is_empty() && !role.is_empty() {
        kind = std::borrow::Cow::Borrowed(b"message");
    }
    &*kind == b"message" && &*role != b"assistant"
}

impl WebSearchHistory {
    fn scan(items: &[Res<'_>]) -> Self {
        let mut boundary_after = vec![false; items.len()];
        let mut boundary = false;
        for (index, item) in items.iter().enumerate().rev() {
            boundary_after[index] = boundary;
            boundary |= is_user_turn(item);
        }
        let mut skip = HashSet::new();
        let mut query_source: HashMap<usize, usize> = HashMap::new();
        // The open search of the current run for each ID.
        let mut open: HashMap<Vec<u8>, usize> = HashMap::new();
        for (index, item) in items.iter().enumerate() {
            if is_user_turn(item) {
                open.clear();
                continue;
            }
            if item.get("type").str() != "web_search_call" {
                continue;
            }
            let id = trim_space(&item.get("id").bytes()).to_vec();
            if id.is_empty() {
                continue;
            }
            if let Some(previous) = open.remove(&id) {
                skip.insert(previous);
                // The skipped item's own inheritance moves on; it is never read again.
                let inherited = query_source.remove(&previous);
                let source = if has_web_search_query(&items[previous]) {
                    Some(previous)
                } else {
                    inherited
                };
                if let Some(source) = source {
                    query_source.insert(index, source);
                }
            }
            if is_open_web_search(item) {
                open.insert(id, index);
            }
        }
        Self {
            boundary_after,
            skip,
            query_source,
        }
    }

    fn claude_blocks(&self, index: usize, items: &[Res<'_>]) -> Vec<Vec<u8>> {
        if self.skip.contains(&index) {
            return vec![];
        }
        let item = &items[index];
        let fallback = match self.query_source.get(&index) {
            Some(&source) if !has_web_search_query(item) => web_search_call_query(&items[source]),
            _ => vec![],
        };
        let tail = !self.boundary_after.get(index).copied().unwrap_or(false);
        web_search_call_to_claude(item, &fallback, !(tail && is_open_web_search(item)))
    }
}

fn web_search_call_to_claude(item: &Res<'_>, fallback_query: &[u8], with_result: bool) -> Vec<Vec<u8>> {
    let id = web_search_tool_use_id(&item.get("id").bytes());
    if id.is_empty() {
        return vec![];
    }
    let mut tool_use = br#"{"type":"server_tool_use","id":"","name":"","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", &id);
    gj::set_str(&mut tool_use, "name", "web_search");
    let mut query = web_search_call_query(item);
    if query.is_empty() {
        query = fallback_query.to_vec();
    }
    if !query.is_empty() {
        gj::set_str(&mut tool_use, "input.query", query);
    }
    if !with_result {
        return vec![tool_use];
    }
    let mut result = br#"{"type":"web_search_tool_result","tool_use_id":"","content":[]}"#.to_vec();
    gj::set_str(&mut result, "tool_use_id", &id);
    let results = item.get("results");
    let content = if results.is_object() {
        Some(results.raw.to_vec())
    } else if results.is_array() {
        let mut blocks = vec![];
        results.each(|_, entry| {
            if entry.get("type").str() == "web_search_tool_result_error" {
                blocks.push(entry.raw.to_vec());
            } else if !trim_space(&entry.get("encrypted_content").bytes()).is_empty() {
                let mut block = entry.raw.to_vec();
                gj::set_str(&mut block, "type", "web_search_result");
                blocks.push(block);
            }
            true
        });
        (!blocks.is_empty()).then(|| gj::join(&blocks))
    } else {
        None
    };
    if let Some(content) = content {
        gj::set_raw(&mut result, "content", content);
    }
    vec![tool_use, result]
}

fn attach_citations(block: Vec<u8>, annotations: &Res<'_>) -> Vec<u8> {
    if !annotations.is_array() {
        return block;
    }
    let mut citations = vec![];
    annotations.each(|_, a| {
        if !trim_space(&a.get("encrypted_index").bytes()).is_empty() {
            citations.push(a.raw.to_vec());
        }
        true
    });
    if citations.is_empty() {
        return block;
    }
    let mut out = block.clone();
    if gj::set_raw(&mut out, "citations", gj::join(&citations)) {
        out
    } else {
        block
    }
}

// ---------------------------------------------------------------------------------------
// Tool search (claude_openai-responses_tool_search.go)
//
// Codex declares client-executed tool search as {"type":"tool_search","execution":
// "client"} and keeps deferred tools out of tools[]. The model calls it through a
// tool_search_call item, Codex runs the search and replays a tool_search_output item
// whose tools[] become callable from then on. Claude has no counterpart, so the
// declaration becomes an ordinary tool, the call and output a tool_use/tool_result pair,
// and every tool discovered in history is declared on later requests.
//
// With native tool search, discovered tools are declared with defer_loading and
// referenced through tool_reference blocks. Anthropic keeps the prompt cache when
// deferred tools are added, but not when a request goes from no deferred tool to one,
// so a constant deferred anchor is declared from the first request on and discoveries
// only append after it (97ba1e89).

/// Both the declaration type and the tool name, as Codex names the tool after its type.
pub(crate) const TOOL_SEARCH: &[u8] = b"tool_search";
/// Codex's item id prefix for tool_search_call.
pub(crate) const TOOL_SEARCH_ID_PREFIX: &[u8] = b"tsc_";
/// The constant deferred tool declared with native tool search; nothing references it.
const DEFERRED_ANCHOR_NAME: &str = "tool_search_deferred_anchor";
const DEFERRED_ANCHOR: &[u8] = br#"{"name":"tool_search_deferred_anchor","description":"Placeholder that is never loaded; tool search returns the real tools.","input_schema":{"type":"object","properties":{}},"defer_loading":true}"#;
const TOOL_SEARCH_SCHEMA: &[u8] = br#"{"type":"object","properties":{"query":{"type":"string","description":"Search query for deferred tools."},"limit":{"type":"number","description":"Maximum number of tools to return."}},"required":["query"],"additionalProperties":false}"#;

/// isResponsesClientToolSearch: hosted (server) search cannot run on Claude.
fn is_client_tool_search(tool: &Res<'_>) -> bool {
    trim_space(&tool.get("type").bytes()) == TOOL_SEARCH && trim_space(&tool.get("execution").bytes()) == b"client"
}

/// convertResponsesToolSearchToolToClaude: the client's declared schema, with the
/// required string `query` Codex parses.
fn tool_search_tool_to_claude(tool: &Res<'_>, claude_name: &[u8]) -> Vec<u8> {
    let parameters = tool.get("parameters");
    let mut schema = if parameters.is_object() {
        claude_schema::normalize_tool_input_schema(Some(&parameters.raw))
    } else {
        TOOL_SEARCH_SCHEMA.to_vec()
    };
    if gj::get(&schema, "properties.query.type").str() != "string" {
        gj::set_raw(
            &mut schema,
            "properties.query",
            br#"{"type":"string","description":"Search query for deferred tools."}"#,
        );
    }
    let required = gj::get(&schema, "required");
    if !(required.is_array()
        && required
            .array()
            .iter()
            .any(|r| r.kind == Kind::String && &*r.s == b"query"))
    {
        gj::set_str(&mut schema, "required.-1", "query");
    }
    let mut t = br#"{"name":"","description":"","input_schema":{}}"#.to_vec();
    gj::set_str(&mut t, "name", claude_name);
    gj::set_str(&mut t, "description", tool_description(tool));
    gj::set_raw(&mut t, "input_schema", schema);
    t
}

/// convertResponsesToolSearchCallToClaude: a client tool_search_call as an assistant
/// tool_use, with its raw call id. Hosted calls have no call id.
fn tool_search_call_to_claude(item: &Res<'_>, claude_name: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let call_id = trim_space(&item.get("call_id").bytes()).to_vec();
    if call_id.is_empty() || trim_space(&item.get("execution").bytes()) != b"client" {
        return None;
    }
    let mut tool_use = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", common::sanitize_claude_tool_id(&call_id));
    gj::set_str(&mut tool_use, "name", claude_name);
    let arguments = item.get("arguments");
    let decoded;
    let arguments = if arguments.kind == Kind::String {
        decoded = arguments.s.to_vec();
        gj::parse(&decoded)
    } else {
        arguments
    };
    if arguments.is_object() {
        gj::set_raw(&mut tool_use, "input", &arguments.raw);
    }
    Some((tool_use, call_id))
}

/// The descriptors of the tools a tool_search_output loaded.
fn discovered<'a>(item: &Res<'a>) -> Vec<Descriptor<'a>> {
    let tools = item.get("tools");
    let mut out = vec![];
    append_descriptors(&mut out, &tools, DISCOVERED, true);
    out
}

/// responsesToolSearchOutputText: discovered tools for the model, by name; their
/// definitions are declared in tools[].
fn tool_search_output_text(item: &Res<'_>, names: &ToolNames) -> Vec<u8> {
    let found: Vec<Vec<u8>> = discovered(item).iter().map(|d| names.claude_name(&d.name)).collect();
    if found.is_empty() {
        return b"No matching tools were found.".to_vec();
    }
    [&b"Tools now available to call: "[..], &found.join(&b", "[..]), b"."].concat()
}

/// responsesToolSearchOutputContent: the raw tool_result content of a paired
/// tool_search_output. With native tool search, a tool_reference for each tool that
/// loads only through search, so Claude expands its deferred definition here; tools
/// declared directly need none, and without any the text summary is used.
fn tool_search_output_content(
    item: &Res<'_>,
    names: &ToolNames,
    descriptors: &[Descriptor<'_>],
    winners: &HashMap<Vec<u8>, usize>,
    native: bool,
) -> Vec<u8> {
    if native {
        let mut references = vec![];
        let mut seen = HashSet::new();
        for d in discovered(item) {
            let Some(winner) = winners.get(&d.name).map(|&w| &descriptors[w]) else {
                continue;
            };
            if winner.priority != DISCOVERED || !matches!(winner.kind.as_slice(), b"function" | b"custom") {
                continue;
            }
            let claude_name = names.claude_name(&d.name);
            if !seen.insert(claude_name.clone()) {
                continue;
            }
            let mut reference = br#"{"type":"tool_reference","tool_name":""}"#.to_vec();
            gj::set_str(&mut reference, "tool_name", claude_name);
            references.push(reference);
        }
        if !references.is_empty() {
            return gj::join(&references);
        }
    }
    let mut text = br#"{"text":""}"#.to_vec();
    gj::set_str(&mut text, "text", tool_search_output_text(item, names));
    gj::get(&text, "text").raw.to_vec()
}

#[cfg(test)]
mod cache_marker_tests {
    //! #239: a Responses tool output's `cache_control` reaches Claude where Anthropic
    //! documents breakpoints (prompt caching: tool_result blocks and user content), with
    //! the caller's `ttl`, and never inside `tool_result.content`.
    use crate::translation::{Format, RequestCtx, translate_request};
    use serde_json::{Value, json};

    fn five() -> Value {
        json!({"type":"ephemeral","ttl":"5m"})
    }
    fn hour() -> Value {
        json!({"type":"ephemeral","ttl":"1h"})
    }

    fn convert(input: Value) -> Value {
        try_convert(input).unwrap()
    }

    fn try_convert(input: Value) -> Result<Value, String> {
        let ctx = RequestCtx {
            registry: None,
            model: "claude-sonnet-4-6",
            stream: false,
            tool_search: false,
            system_turns: false,
        };
        let body = json!({
            "model":"claude-sonnet-4-6",
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
            "input":input,
        });
        translate_request(
            Format::OpenAIResponse,
            Format::Claude,
            &ctx,
            body.to_string().as_bytes(),
        )
        .map(|out| serde_json::from_slice(&out).unwrap())
        .map_err(|e| e.0)
    }

    fn user(text: &str) -> Value {
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
    }
    fn call(id: &str) -> Value {
        json!({"type":"function_call","call_id":id,"name":"lookup","arguments":"{}"})
    }
    fn output(id: &str, output: Value, marker: Option<Value>) -> Value {
        let mut item = json!({"type":"function_call_output","call_id":id,"output":output});
        if let Some(marker) = marker {
            item["cache_control"] = marker;
        }
        item
    }
    fn text(text: &str, marker: Option<Value>) -> Value {
        let mut part = json!({"type":"input_text","text":text});
        if let Some(marker) = marker {
            part["cache_control"] = marker;
        }
        part
    }

    /// Every content block of every message, in order.
    fn blocks(sent: &Value) -> Vec<Value> {
        sent["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    fn tool_result(sent: &Value) -> Value {
        let results: Vec<_> = blocks(sent)
            .into_iter()
            .filter(|b| b["type"] == "tool_result")
            .collect();
        assert_eq!(results.len(), 1, "{sent}");
        results[0].clone()
    }

    #[test]
    fn paired_tool_results_carry_the_callers_marker_on_the_outer_block() {
        for (name, parts, item, want) in [
            (
                "part marker",
                json!([text("alpha", Some(five())), text("beta", None)]),
                None,
                Some(five()),
            ),
            (
                "last part marker wins over the item",
                json!([text("alpha", Some(five())), text("beta", Some(hour()))]),
                Some(json!({"type":"ephemeral"})),
                Some(hour()),
            ),
            (
                "item marker without part markers",
                json!([text("alpha", None), text("beta", None)]),
                Some(hour()),
                Some(hour()),
            ),
            ("string output", json!("alpha"), Some(five()), Some(five())),
            (
                "invalid markers are not breakpoints",
                json!([text("alpha", Some(json!({"type":"persistent"})))]),
                Some(Value::Null),
                None,
            ),
        ] {
            let sent = convert(json!([user("q"), call("call_1"), output("call_1", parts, item)]));
            let result = tool_result(&sent);
            assert_eq!(result.get("cache_control").cloned(), want, "{name}: {sent}");
            if let Some(content) = result["content"].as_array() {
                assert!(
                    content.iter().all(|p| p.get("cache_control").is_none()),
                    "{name}: {sent}"
                );
            }
        }
    }

    #[test]
    fn standalone_tool_outputs_keep_part_and_item_markers() {
        for (name, out, item, want) in [
            (
                "each part keeps its own marker",
                json!([text("alpha", Some(five())), text("beta", None)]),
                Some(hour()),
                vec![("alpha", Some(five())), ("beta", Some(hour()))],
            ),
            (
                "a dropped blank part's marker moves to the part before it",
                json!([text("alpha", None), text("  ", Some(hour()))]),
                None,
                vec![("alpha", Some(hour()))],
            ),
            (
                "the earlier marker stays when the blank part follows a marked one",
                json!([text("alpha", Some(five())), text("", Some(hour()))]),
                None,
                vec![("alpha", Some(five()))],
            ),
            (
                "an empty output keeps a dropped part's marker before the item's",
                json!([text("", Some(five()))]),
                Some(hour()),
                vec![("Tool result was empty.", Some(five()))],
            ),
            (
                "an empty output falls back to the item marker",
                json!([text(" ", None)]),
                Some(hour()),
                vec![("Tool result was empty.", Some(hour()))],
            ),
            (
                "string output",
                json!("alpha"),
                Some(five()),
                vec![("alpha", Some(five()))],
            ),
        ] {
            let sent = convert(json!([user("q"), output("unmatched", out, item)]));
            let all = blocks(&sent);
            let got: Vec<_> = all[1..]
                .iter()
                .map(|b| (b["text"].as_str().unwrap().to_owned(), b.get("cache_control").cloned()))
                .collect();
            let want: Vec<_> = want.into_iter().map(|(t, m)| (t.to_owned(), m)).collect();
            assert_eq!(got, want, "{name}: {sent}");
            assert!(all.iter().all(|b| b["type"] != "tool_result"), "{name}: {sent}");
        }
    }

    // `JVBERi0xLjQ=` is `%PDF-1.4`, a base64 PDF that Anthropic documents take.
    fn image(marker: Option<Value>) -> Value {
        let mut part = json!({"type":"input_image","image_url":"https://example.test/shot.png"});
        if let Some(marker) = marker {
            part["cache_control"] = marker;
        }
        part
    }
    fn pdf(marker: Option<Value>) -> Value {
        let mut part =
            json!({"type":"input_file","filename":"report.pdf","file_data":"data:application/pdf;base64,JVBERi0xLjQ="});
        if let Some(marker) = marker {
            part["cache_control"] = marker;
        }
        part
    }

    /// Tool output media (#243) and caller breakpoints (#239) together: images and
    /// documents stay blocks inside `tool_result.content`, unmarked, while the last
    /// marked part, media included, names the breakpoint on the outer block.
    #[test]
    fn paired_media_outputs_keep_their_blocks_and_the_callers_marker() {
        for (name, parts, item, want) in [
            (
                "marked document after a marked image",
                json!([text("see", None), image(Some(five())), pdf(Some(hour()))]),
                None,
                Some(hour()),
            ),
            (
                "marked image before unmarked text",
                json!([image(Some(five())), text("caption", None)]),
                Some(hour()),
                Some(five()),
            ),
            (
                "item marker over unmarked media",
                json!([pdf(None)]),
                Some(five()),
                Some(five()),
            ),
        ] {
            for kind in ["function", "custom"] {
                let (call, mut out) = if kind == "function" {
                    (call("call_1"), output("call_1", parts.clone(), item.clone()))
                } else {
                    (
                        json!({"type":"custom_tool_call","call_id":"call_1","name":"lookup","input":"x"}),
                        output("call_1", parts.clone(), item.clone()),
                    )
                };
                if kind == "custom" {
                    out["type"] = json!("custom_tool_call_output");
                }
                let sent = convert(json!([user("q"), call, out]));
                let result = tool_result(&sent);
                assert_eq!(result.get("cache_control").cloned(), want, "{name} {kind}: {sent}");
                let content = result["content"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{name} {kind}: {sent}"));
                let kinds: Vec<_> = content.iter().map(|b| b["type"].as_str().unwrap()).collect();
                let want_kinds: Vec<_> = parts
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| match p["type"].as_str().unwrap() {
                        "input_image" => "image",
                        "input_file" => "document",
                        _ => "text",
                    })
                    .collect();
                assert_eq!(kinds, want_kinds, "{name} {kind}: {sent}");
                assert!(
                    content.iter().all(|b| b.get("cache_control").is_none()),
                    "{name} {kind}: {sent}"
                );
                if let Some(doc) = content.iter().find(|b| b["type"] == "document") {
                    assert_eq!(doc["source"]["type"], "base64", "{sent}");
                    assert_eq!(doc["source"]["media_type"], "application/pdf", "{sent}");
                    assert_eq!(doc["source"]["data"], "JVBERi0xLjQ=", "{sent}");
                }
            }
        }
    }

    /// An unpaired output's media parts keep their own markers, a dropped blank part's
    /// marker moves onto the media block before it, and the item marker lands on a
    /// trailing media block.
    #[test]
    fn standalone_media_outputs_keep_part_and_item_markers() {
        for (name, out, item, want) in [
            (
                "each media part keeps its own marker",
                json!([image(Some(five())), pdf(Some(hour()))]),
                None,
                vec![("image", Some(five())), ("document", Some(hour()))],
            ),
            (
                "a dropped blank part's marker moves onto the document",
                json!([text("see", None), pdf(None), text(" ", Some(hour()))]),
                None,
                vec![("text", None), ("document", Some(hour()))],
            ),
            (
                "the item marker lands on a trailing image",
                json!([text("see", Some(five())), image(None)]),
                Some(hour()),
                vec![("text", Some(five())), ("image", Some(hour()))],
            ),
        ] {
            let sent = convert(json!([user("q"), output("unmatched", out, item)]));
            let all = blocks(&sent);
            let got: Vec<_> = all[1..]
                .iter()
                .map(|b| (b["type"].as_str().unwrap().to_owned(), b.get("cache_control").cloned()))
                .collect();
            let want: Vec<_> = want.into_iter().map(|(t, m)| (t.to_owned(), m)).collect();
            assert_eq!(got, want, "{name}: {sent}");
        }
    }

    /// A marker never makes an unreadable media part acceptable: the request is refused
    /// whether the output is paired or not, and whichever part carries the marker.
    #[test]
    fn marked_unsupported_tool_output_media_is_still_refused() {
        let audio =
            json!({"type":"input_audio","input_audio":{"data":"aGVsbG8=","format":"wav"},"cache_control":five()});
        let file_id = json!({"type":"input_file","file_id":"file-abc","cache_control":hour()});
        let video = json!({"type":"input_video","video_url":"https://example.test/v.mp4"});
        for (name, parts, refusal) in [
            (
                "marked audio",
                json!([text("a", None), audio]),
                "input_audio in a tool output",
            ),
            ("marked file id only", json!([file_id]), "input_file in a tool output"),
            (
                "video before a marked text",
                json!([video, text("a", Some(five()))]),
                "input_video in a tool output",
            ),
        ] {
            for paired in [true, false] {
                let input = if paired {
                    json!([user("q"), call("call_1"), output("call_1", parts.clone(), Some(hour()))])
                } else {
                    json!([user("q"), output("unmatched", parts.clone(), Some(hour()))])
                };
                match try_convert(input) {
                    Ok(sent) => panic!("{name} paired={paired}: expected a refusal, got {sent}"),
                    Err(message) => assert!(message.contains(refusal), "{name} paired={paired}: {message}"),
                }
            }
        }
    }

    /// A result whose call is not in the turn before it folds to text during pairing
    /// repair; the text keeps the result's breakpoint.
    #[test]
    fn orphan_results_folded_by_pairing_repair_keep_their_marker() {
        for (name, out, want) in [
            ("text", json!("late output"), ("late output", hour())),
            ("empty", json!(""), ("Tool result was empty.", hour())),
        ] {
            let sent = convert(json!([
                user("q"),
                call("call_1"),
                user("interrupting"),
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"noted"}]},
                output("call_1", out, Some(hour())),
            ]));
            let last = sent["messages"].as_array().unwrap().last().unwrap().clone();
            assert_eq!(last["role"], "user", "{name}: {sent}");
            let content = last["content"].as_array().unwrap();
            assert!(content.iter().all(|b| b["type"] != "tool_result"), "{name}: {sent}");
            let folded = content.last().unwrap();
            assert_eq!(folded["text"], want.0, "{name}: {sent}");
            assert_eq!(folded["cache_control"], want.1, "{name}: {sent}");
        }
    }
}
