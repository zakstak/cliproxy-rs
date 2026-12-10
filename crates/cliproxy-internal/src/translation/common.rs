//! Shared translator helpers: internal/translator/common and the translator-facing parts
//! of internal/util. Strings are bytes, as in Go.

use crate::protocol::json::{self as gj, Kind, Res};
pub(crate) use crate::protocol::schema::{
    SCHEMA_MAP_KEYWORDS, SCHEMA_VALUE_KEYWORDS, has_unsupported_unicode_property_escape,
};
use crate::text::GoStr;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// strings.TrimSpace on bytes: Unicode whitespace from both ends; invalid UTF-8 is not
/// whitespace.
pub fn trim_space(s: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < s.len() {
        match gj::decode_rune(&s[start..]) {
            (Some(c), n) if c.is_whitespace() => start += n,
            _ => break,
        }
    }
    let mut end = s.len();
    while end > start {
        let tail = &s[start..end];
        let from = tail.len().saturating_sub(4);
        let Some(i) = (from..tail.len()).rev().find(|&i| tail[i] & 0xC0 != 0x80) else {
            break;
        };
        match gj::decode_rune(&tail[i..]) {
            (Some(c), n) if i + n == tail.len() && c.is_whitespace() => end = start + i,
            _ => break,
        }
    }
    &s[start..end]
}

/// Trimmed, lowercased text for comparisons (strings.ToLower(strings.TrimSpace(x))).
pub fn norm(r: &Res<'_>) -> String {
    r.str().trim().go_lower()
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

// ---------------------------------------------------------------------------------------
// Claude user ID (common/claude_user_id.go)

pub fn derive_claude_user_id(raw: &[u8]) -> Vec<u8> {
    let root = gj::parse(raw);
    for path in ["metadata.user_id", "user"] {
        let v = root.get(path);
        if v.kind == Kind::String && !trim_space(&v.s).is_empty() {
            return v.s.to_vec();
        }
    }
    let mut seed: Vec<u8> = vec![];
    let write = |seed: &mut Vec<u8>, prefix: &str, value: &[u8]| {
        seed.extend_from_slice(prefix.as_bytes());
        seed.extend_from_slice(value);
    };
    let v = root.get("prompt_cache_key");
    if v.exists() && !trim_space(&v.bytes()).is_empty() {
        write(&mut seed, "prompt_cache_key:", trim_space(&v.bytes()));
    }
    if seed.is_empty() {
        for path in ["session_id", "sessionId"] {
            let v = root.get(path);
            if v.exists() && !trim_space(&v.bytes()).is_empty() {
                write(&mut seed, "session_id:", trim_space(&v.bytes()));
                break;
            }
        }
    }
    if seed.is_empty() {
        let conversation = root.get("conversation");
        let id = conversation.get("id").bytes();
        if !trim_space(&id).is_empty() {
            write(&mut seed, "conversation_id:", trim_space(&id));
        } else if conversation.kind == Kind::String {
            let text = conversation.bytes();
            if !trim_space(&text).is_empty() {
                write(&mut seed, "conversation_id:", trim_space(&text));
            }
        } else {
            let v = root.get("conversation_id");
            if v.exists() && !trim_space(&v.bytes()).is_empty() {
                write(&mut seed, "conversation_id:", trim_space(&v.bytes()));
            }
        }
    }
    if seed.is_empty() {
        let content = first_stable_request_content(&root);
        if !content.is_empty() {
            write(&mut seed, "content:", &content);
        }
    }
    if seed.is_empty() {
        let v = root.get("model");
        if v.exists() && !trim_space(&v.bytes()).is_empty() {
            write(&mut seed, "model:", trim_space(&v.bytes()));
        }
        for path in ["instructions", "system", "systemInstruction", "system_instruction"] {
            let v = root.get(path);
            if v.exists() {
                write(&mut seed, &format!(";{path}:"), &v.bytes());
            }
        }
    }
    if seed.is_empty() {
        return b"unknown".to_vec();
    }
    hex(&Sha256::digest(&seed)).into_bytes()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn joined_texts(content: &Res<'_>, accept: impl Fn(&Res<'_>) -> bool) -> Vec<u8> {
    if content.kind == Kind::String {
        return trim_space(&content.bytes()).to_vec();
    }
    if !content.is_array() {
        return vec![];
    }
    let mut texts: Vec<Vec<u8>> = vec![];
    content.each(|_, part| {
        if accept(&part) {
            let text = part.get("text");
            if text.exists() {
                let value = trim_space(&text.bytes()).to_vec();
                if !value.is_empty() {
                    texts.push(value);
                }
            }
        }
        true
    });
    trim_space(&texts.join(&b'\n')).to_vec()
}

fn first_stable_request_content(root: &Res<'_>) -> Vec<u8> {
    let messages = root.get("messages");
    if messages.is_array() {
        let mut content = vec![];
        messages.each(|_, message| {
            if norm(&message.get("role")) == "user" {
                content = joined_texts(&message.get("content"), |p| p.get("type").str() == "text");
                if !content.is_empty() {
                    return false;
                }
            }
            true
        });
        if !content.is_empty() {
            return content;
        }
    }
    let input = root.get("input");
    if input.exists() {
        if input.kind == Kind::String {
            let text = trim_space(&input.bytes()).to_vec();
            if !text.is_empty() {
                return text;
            }
        } else if input.is_array() {
            let mut content = vec![];
            input.each(|_, item| {
                if is_responses_user_item(&item) {
                    content = joined_texts(&item.get("content"), |p| {
                        matches!(&*p.get("type").str(), "input_text" | "output_text" | "text")
                    });
                    if !content.is_empty() {
                        return false;
                    }
                }
                true
            });
            if !content.is_empty() {
                return content;
            }
        }
    }
    let contents = root.get("contents");
    if contents.is_array() {
        let mut content = vec![];
        contents.each(|_, item| {
            let role = norm(&item.get("role"));
            if role.is_empty() || role == "user" {
                let parts = item.get("parts");
                if parts.is_array() {
                    let mut texts: Vec<Vec<u8>> = vec![];
                    parts.each(|_, part| {
                        if is_gemini_thought_part(&part) {
                            return true;
                        }
                        let text = part.get("text");
                        if text.exists() {
                            let value = trim_space(&text.bytes()).to_vec();
                            if !value.is_empty() {
                                texts.push(value);
                            }
                        }
                        true
                    });
                    if !texts.is_empty() {
                        content = texts.join(&b'\n');
                        return false;
                    }
                }
            }
            true
        });
        if !content.is_empty() {
            return content;
        }
    }
    vec![]
}

fn is_responses_user_item(item: &Res<'_>) -> bool {
    match norm(&item.get("role")).as_str() {
        "user" => true,
        "system" | "developer" | "assistant" => false,
        _ => norm(&item.get("type")) == "message",
    }
}

pub fn is_gemini_thought_part(part: &Res<'_>) -> bool {
    part.get("thought").bool()
}

// ---------------------------------------------------------------------------------------
// Cache control (common/cache_control.go)

pub(crate) fn valid_cache_control(cc: &Res<'_>) -> bool {
    if !cc.exists() || cc.kind == Kind::Null || !cc.is_object() {
        return false;
    }
    let t = cc.get("type");
    t.kind == Kind::String && &*t.bytes() == b"ephemeral"
}

pub fn attach_cache_control(mut dst: Vec<u8>, src: &Res<'_>) -> Vec<u8> {
    let cc = src.get("cache_control");
    if valid_cache_control(&cc) {
        gj::set_raw(&mut dst, "cache_control", &cc.raw);
    }
    dst
}

pub fn attach_message_cache_control(msg: Vec<u8>, src: &Res<'_>) -> Vec<u8> {
    let cc = src.get("cache_control");
    if !valid_cache_control(&cc) {
        return msg;
    }
    let content = gj::get(&msg, "content");
    if content.is_array() {
        let arr = content.array();
        if arr.is_empty() || arr[arr.len() - 1].get("cache_control").exists() {
            return msg;
        }
        let path = format!("content.{}.cache_control", arr.len() - 1);
        let mut out = msg.clone();
        return if gj::set_raw(&mut out, &path, &cc.raw) {
            out
        } else {
            msg
        };
    }
    if content.kind != Kind::String {
        return msg;
    }
    let mut part = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut part, "text", content.bytes());
    if !gj::set_raw(&mut part, "cache_control", &cc.raw) {
        return msg;
    }
    let mut out = msg.clone();
    if !gj::set_raw(&mut out, "content", "[]") {
        return msg;
    }
    gj::set_raw(&mut out, "content.-1", part);
    out
}

pub fn attach_tool_message_cache_control(msg: Vec<u8>, src: &Res<'_>) -> Vec<u8> {
    let mut raw_cc = first_part_cache_control(src);
    if raw_cc.is_empty() {
        let cc = src.get("cache_control");
        if valid_cache_control(&cc) {
            raw_cc = cc.raw.to_vec();
        }
    }
    if raw_cc.is_empty() {
        return msg;
    }
    let content = gj::get(&msg, "content");
    if content.is_array() {
        let arr = content.array();
        let Some(target) = arr.iter().position(|b| b.get("type").str() == "tool_result") else {
            return msg;
        };
        let mut out = msg.clone();
        if gj::set_raw(&mut out, &format!("content.{target}.cache_control"), &raw_cc) {
            return out;
        }
    }
    msg
}

fn first_part_cache_control(src: &Res<'_>) -> Vec<u8> {
    let mut content = src.get("content");
    if !content.exists() {
        content = src.clone();
    }
    if content.is_array() {
        let mut raw = vec![];
        content.each(|_, part| {
            let cc = part.get("cache_control");
            if valid_cache_control(&cc) {
                raw = cc.raw.to_vec();
                return false;
            }
            true
        });
        return raw;
    }
    if content.is_object() {
        let cc = content.get("cache_control");
        if valid_cache_control(&cc) {
            return cc.raw.to_vec();
        }
    }
    vec![]
}

// ---------------------------------------------------------------------------------------
// Claude messages (common/claude_messages.go)

/// Merges consecutive same-role Claude messages; assistant tool_use parts move after the
/// other parts of the merged turn.
#[derive(Default)]
pub struct ClaudeMessages {
    messages: Vec<Vec<u8>>,
    role: Vec<u8>,
    content: Vec<Vec<u8>>,
    tool_use: Vec<Vec<u8>>,
}

impl ClaudeMessages {
    pub fn append(&mut self, message: &[u8]) {
        if message.is_empty() {
            return;
        }
        let root = gj::parse(message);
        let role = root.get("role").bytes().into_owned();
        if role != b"user" && role != b"assistant" {
            return;
        }
        let parts = content_parts(&root.get("content"));
        if parts.is_empty() {
            return;
        }
        if !self.role.is_empty() && self.role != role {
            self.flush();
        }
        for part in parts {
            if role == b"assistant" && gj::get(&part, "type").str() == "tool_use" {
                self.tool_use.push(part);
            } else {
                self.content.push(part);
            }
        }
        self.role = role;
    }

    pub fn flush(&mut self) {
        if self.role.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.content);
        parts.append(&mut self.tool_use);
        if !parts.is_empty() {
            let mut message = br#"{"role":"","content":[]}"#.to_vec();
            gj::set_str(&mut message, "role", &self.role);
            gj::set_raw(&mut message, "content", gj::join(&parts));
            self.messages.push(message);
        }
        self.role.clear();
    }

    pub fn messages(mut self) -> Vec<Vec<u8>> {
        self.flush();
        self.messages
    }
}

fn content_parts(content: &Res<'_>) -> Vec<Vec<u8>> {
    if !content.exists() || content.kind == Kind::Null {
        return vec![];
    }
    if content.kind == Kind::String {
        if content.s.is_empty() {
            return vec![];
        }
        let mut part = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut part, "text", content.bytes());
        return vec![part];
    }
    if !content.is_array() {
        return vec![];
    }
    let mut parts = vec![];
    content.each(|_, part| {
        if part.is_object() {
            parts.push(part.raw.to_vec());
        }
        true
    });
    parts
}

// ---------------------------------------------------------------------------------------
// Tool IDs and names (common/request.go, util/claude_tool_id.go)

const TOOLU_LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// `toolu_` plus 24 random alphanumerics (common.GenerateClaudeToolCallID).
pub fn generate_claude_tool_call_id() -> Vec<u8> {
    let mut rng = rand::rng();
    let mut out = b"toolu_".to_vec();
    out.extend((0..24).map(|_| TOOLU_LETTERS[rng.random_range(0..TOOLU_LETTERS.len())]));
    out
}

/// Replaces every rune outside `[a-zA-Z0-9_-]` (each invalid byte counts as one) with `_`
/// (also Codex's sanitizeToolName).
pub fn sanitize(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let (c, n) = gj::decode_rune(&s[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => out.push(c as u8),
            _ => out.push(b'_'),
        }
        i += n;
    }
    out
}

static TOOL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn sanitize_claude_tool_id(id: &[u8]) -> Vec<u8> {
    let s = sanitize(id);
    if s.is_empty() {
        let n = TOOL_ID_COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        return format!("toolu_{}_{n}", now_nanos()).into_bytes();
    }
    s
}

pub fn sanitize_claude_function_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return vec![];
    }
    let mut s = sanitize(name);
    s.truncate(64);
    if s.is_empty() {
        s.push(b'_');
    }
    s
}

// ---------------------------------------------------------------------------------------
// Claude tool schema (util/claude_schema.go)

const EMPTY_SCHEMA: &[u8] = br#"{"type":"object","properties":{}}"#;

/// `json.Unmarshal(raw, &map[string]json.RawMessage)`; `None` for errors and `null`.
fn raw_object(raw: &[u8]) -> Option<BTreeMap<String, Vec<u8>>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    if !root.is_object() {
        return None;
    }
    let mut map = BTreeMap::new();
    root.each(|k, v| {
        map.insert(gj::go_unquote(&k.raw).unwrap_or_default(), v.raw.to_vec());
        true
    });
    Some(map)
}

/// `json.Unmarshal(raw, &[]string)`.
fn raw_strings(raw: &[u8]) -> Option<Vec<String>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    match root.kind {
        Kind::Null => Some(vec![]),
        Kind::Json if root.is_array() => root
            .array()
            .iter()
            .map(|v| match v.kind {
                Kind::String => gj::go_unquote(&v.raw),
                Kind::Null => Some(String::new()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn marshal_raw_map(map: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = vec![b'{'];
    for (i, (k, v)) in map.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, k.as_bytes(), true);
        out.push(b':');
        out.extend(gj::compact(v, true));
    }
    out.push(b'}');
    out
}

/// util.NormalizeClaudeToolInputSchema: always an object schema, with union branch
/// properties (and allOf requirements) folded into the root. Go re-marshals through maps,
/// so keys come out sorted and values compacted and HTML-escaped.
pub fn normalize_claude_tool_input_schema(schema: Option<&[u8]>) -> Vec<u8> {
    let Some(mut root) = schema.filter(|s| !s.is_empty()).and_then(raw_object) else {
        return EMPTY_SCHEMA.to_vec();
    };
    let object = |raw: Option<&Vec<u8>>| raw.and_then(|r| raw_object(r)).unwrap_or_default();
    let mut properties = object(root.get("properties"));
    for union in ["anyOf", "oneOf", "allOf"] {
        let Some(raw) = root.remove(union) else {
            continue;
        };
        let branches = if gj::valid(&raw) && gj::parse(&raw).is_array() {
            gj::parse(&raw).array().iter().map(|b| b.raw.to_vec()).collect()
        } else if gj::valid(&raw) && gj::parse(&raw).kind == Kind::Null {
            vec![]
        } else {
            continue;
        };
        for branch in branches {
            let Some(branch) = raw_object(&branch) else {
                continue;
            };
            if !schema_can_be_object(&branch) {
                continue;
            }
            for (name, property) in object(branch.get("properties")) {
                properties.entry(name).or_insert(property);
            }
            if union == "allOf" {
                merge_required(&mut root, branch.get("required"));
            }
        }
    }
    root.insert("type".into(), br#""object""#.to_vec());
    root.insert("properties".into(), marshal_raw_map(&properties));
    marshal_raw_map(&root)
}

fn schema_can_be_object(schema: &BTreeMap<String, Vec<u8>>) -> bool {
    let Some(raw) = schema.get("type") else {
        return true;
    };
    if gj::valid(raw) {
        let value = gj::parse(raw);
        match value.kind {
            Kind::String => return &*value.s == b"object",
            Kind::Null => return false,
            _ => {}
        }
    }
    raw_strings(raw).is_some_and(|types| types.iter().any(|t| t == "object"))
}

fn merge_required(root: &mut BTreeMap<String, Vec<u8>>, branch: Option<&Vec<u8>>) {
    let mut required = root.get("required").and_then(|r| raw_strings(r)).unwrap_or_default();
    let Some(names) = branch.and_then(|b| raw_strings(b)) else {
        return;
    };
    for name in names {
        if !required.contains(&name) {
            required.push(name);
        }
    }
    if !required.is_empty() {
        root.insert("required".into(), gj::quote_all(&required));
    }
}

// ---------------------------------------------------------------------------------------
// Structured output (common/claude_system.go)

const JSON_OBJECT_INSTRUCTION: &str = "You must format your entire response as a valid JSON object. Do not include any explanations, markdown code blocks (such as ```json), or any text outside of the JSON object.";

pub fn claude_structured_output_instruction(format: &Res<'_>) -> Vec<u8> {
    if !format.exists() {
        return vec![];
    }
    match norm(&format.get("type")).as_str() {
        "json_object" => JSON_OBJECT_INSTRUCTION.into(),
        "json_schema" => {
            let json_schema = format.get("json_schema");
            let mut schema = json_schema.get("schema");
            if !schema.exists() {
                schema = format.get("schema");
            }
            if !schema.exists() {
                return JSON_OBJECT_INSTRUCTION.into();
            }
            let mut out = b"You must format your entire response as valid JSON that conforms strictly to the following JSON schema:\n".to_vec();
            for (key, label) in [("name", "Schema Name: "), ("description", "Schema Description: ")] {
                let mut value = trim_space(&json_schema.get(key).bytes()).to_vec();
                if value.is_empty() {
                    value = trim_space(&format.get(key).bytes()).to_vec();
                }
                if !value.is_empty() {
                    out.extend_from_slice(label.as_bytes());
                    out.extend_from_slice(&value);
                    out.push(b'\n');
                }
            }
            out.extend_from_slice(b"JSON Schema:\n");
            out.extend_from_slice(&schema.raw);
            out.extend_from_slice(b"\nDo not include any explanations, markdown code blocks (such as ```json), or any text outside of the JSON object.");
            out
        }
        _ => vec![],
    }
}

// ---------------------------------------------------------------------------------------
// Request model (common/request.go)

/// `event: <event>\ndata: <payload>\n\n` (common.SSEEventData).
pub fn sse_event(event: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(event.len() + payload.len() + 16);
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\n\n");
    out
}

/// common.RequestModelName: the first non-blank `model` or `request.model` string.
pub fn request_model_name(original: &[u8], request: &[u8]) -> Vec<u8> {
    for raw in [original, request] {
        if raw.is_empty() || !gj::valid(raw) {
            continue;
        }
        let root = gj::parse(raw);
        for path in ["model", "request.model"] {
            let model = root.get(path);
            if model.kind == Kind::String && !trim_space(&model.s).is_empty() {
                return model.s.to_vec();
            }
        }
    }
    vec![]
}

// ---------------------------------------------------------------------------------------
// Go string helpers on bytes

/// strings.TrimLeftFunc(s, unicode.IsSpace).
pub fn trim_left_space(s: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < s.len() {
        match gj::decode_rune(&s[start..]) {
            (Some(c), n) if c.is_whitespace() => start += n,
            _ => break,
        }
    }
    &s[start..]
}

/// Each rune of `s` as Go's `range` and `[]rune` see it: invalid bytes are U+FFFD, one
/// per byte.
pub fn go_runes(s: &[u8]) -> impl Iterator<Item = char> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= s.len() {
            return None;
        }
        let (c, n) = gj::decode_rune(&s[i..]);
        i += n.max(1);
        Some(c.unwrap_or(char::REPLACEMENT_CHARACTER))
    })
}

/// strings.ToLower: Go's simple case mapping, and invalid bytes become U+FFFD once any
/// rune is not ASCII.
pub fn go_lower(s: &[u8]) -> Vec<u8> {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0; 4];
    for c in go_runes(s) {
        out.extend_from_slice(crate::text::to_lower_rune(c).encode_utf8(&mut buf).as_bytes());
    }
    out
}

/// util.IsClaudeCodeAttributionSystemText: Claude Code's billing header line.
pub fn is_claude_code_attribution_text(text: &[u8]) -> bool {
    trim_left_space(text).starts_with(b"x-anthropic-billing-header:")
}

/// util.FixJSON: converts single-quoted strings to double-quoted ones. Go walks `[]rune`,
/// so invalid bytes come out as U+FFFD.
pub fn fix_json(input: &[u8]) -> Vec<u8> {
    let runes: Vec<char> = go_runes(input).collect();
    let mut out = Vec::with_capacity(input.len());
    let mut buf = [0; 4];
    let mut put = |out: &mut Vec<u8>, c: char| out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    let (mut in_double, mut in_single, mut escaped) = (false, false, false);
    let mut i = 0;
    while i < runes.len() {
        let r = runes[i];
        if in_double {
            put(&mut out, r);
            if escaped {
                escaped = false;
            } else if r == '\\' {
                escaped = true;
            } else if r == '"' {
                in_double = false;
            }
        } else if in_single {
            if escaped {
                escaped = false;
                match r {
                    'n' | 'r' | 't' | 'b' | 'f' | '/' | '"' => {
                        out.push(b'\\');
                        put(&mut out, r);
                    }
                    '\\' => out.extend_from_slice(b"\\\\"),
                    '\'' => out.push(b'\''),
                    'u' => {
                        out.extend_from_slice(b"\\u");
                        for _ in 0..4 {
                            match runes.get(i + 1) {
                                Some(&p) if p.is_ascii_hexdigit() => {
                                    put(&mut out, p);
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                    }
                    _ => {
                        out.push(b'\\');
                        put(&mut out, r);
                    }
                }
            } else if r == '\\' {
                escaped = true;
            } else if r == '\'' {
                out.push(b'"');
                in_single = false;
            } else if r == '"' {
                out.extend_from_slice(b"\\\"");
            } else {
                put(&mut out, r);
            }
        } else if r == '"' {
            in_double = true;
            put(&mut out, r);
        } else if r == '\'' {
            in_single = true;
            out.push(b'"');
        } else {
            put(&mut out, r);
        }
        i += 1;
    }
    if in_single {
        out.push(b'"');
    }
    out
}

/// util.CanonicalToolName: trimmed, leading underscores dropped, lowercased.
pub(crate) fn canonical_tool_name(name: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(name);
    let start = trimmed.iter().position(|&c| c != b'_').unwrap_or(trimmed.len());
    go_lower(&trimmed[start..])
}

/// util.ToolNameMapFromClaudeRequest: canonical name -> declared name for the request's
/// tools, first declaration winning. `None` when the request is invalid or names none.
pub fn tool_name_map_from_claude_request(raw: &[u8]) -> Option<HashMap<Vec<u8>, Vec<u8>>> {
    if raw.is_empty() || !gj::valid(raw) {
        return None;
    }
    let tools = gj::get(raw, "tools");
    if !tools.exists() || !tools.is_array() {
        return None;
    }
    let mut out = HashMap::new();
    tools.each(|_, tool| {
        let mut name = trim_space(&tool.get("name").bytes()).to_vec();
        if name.is_empty() {
            name = trim_space(&tool.get("function.name").bytes()).to_vec();
        }
        let key = canonical_tool_name(&name);
        if !name.is_empty() && !key.is_empty() {
            out.entry(key).or_insert(name);
        }
        true
    });
    (!out.is_empty()).then_some(out)
}

/// util.MapToolName: the declared spelling of `name`, or `name` unchanged.
pub fn map_tool_name(map: Option<&HashMap<Vec<u8>, Vec<u8>>>, name: &[u8]) -> Vec<u8> {
    if let (false, Some(map)) = (name.is_empty(), map)
        && let Some(mapped) = map.get(&canonical_tool_name(name))
        && !mapped.is_empty()
    {
        return mapped.clone();
    }
    name.to_vec()
}

/// thinking.GetThinkingText on bytes: `text`, then `thinking` as a string or an object
/// holding `text` or `thinking`.
// ponytail: crate::protocol::thinking::get_thinking_text takes a UTF-8 gjson value; this keeps
// Go's byte handling for translator inputs.
pub fn thinking_text(part: &Res<'_>) -> Vec<u8> {
    let text = part.get("text");
    if text.kind == Kind::String {
        return text.s.to_vec();
    }
    let thinking = part.get("thinking");
    if thinking.kind == Kind::String {
        return thinking.s.to_vec();
    }
    if thinking.is_object() {
        for key in ["text", "thinking"] {
            let inner = thinking.get(key);
            if inner.kind == Kind::String {
                return inner.s.to_vec();
            }
        }
    }
    vec![]
}

/// Anthropic `usage.output_tokens_details.thinking_tokens`: the reasoning share of
/// `output_tokens`, which stays the inclusive total (anthropic-sdk-python 5139cf2e,
/// `types/usage.py`, `types/output_tokens_details.py`). Anthropic types it as an
/// integer, so a missing, null or non-number value reports nothing rather than 0.
pub(crate) fn claude_thinking_tokens(usage: &Res<'_>) -> Option<i64> {
    let thinking = usage.get("output_tokens_details.thinking_tokens");
    (thinking.kind == Kind::Number).then(|| thinking.int())
}

// ---------------------------------------------------------------------------------------
// Claude system text (common/claude_system.go)

/// `<system-reminder>\n{text}\n</system-reminder>` (common.SystemReminderText).
pub fn system_reminder_text(text: &[u8]) -> Vec<u8> {
    [&b"<system-reminder>\n"[..], text, b"\n</system-reminder>"].concat()
}

/// common.ClaudeMessageSystemReminderText: a Claude `system`-role message's text parts
/// (attribution lines dropped) joined with newlines and wrapped as a reminder.
pub fn claude_message_system_reminder_text(content: &Res<'_>) -> Option<Vec<u8>> {
    let mut parts: Vec<Vec<u8>> = vec![];
    let mut keep = |text: Vec<u8>| {
        if !text.is_empty() && !is_claude_code_attribution_text(&text) {
            parts.push(text);
        }
    };
    if content.kind == Kind::String {
        keep(content.s.to_vec());
    } else if content.is_array() {
        content.each(|_, item| {
            if item.get("type").bytes().as_ref() == b"text" {
                keep(item.get("text").bytes().into_owned());
            }
            true
        });
    }
    let text = parts.join(&b'\n');
    (!parts.is_empty() && !trim_space(&text).is_empty()).then(|| system_reminder_text(&text))
}

/// common.AlignClaudeToolResults: when a user turn answers exactly the pending tool uses,
/// its tool_result parts are reordered (in their own slots) to follow the tool_use order.
pub fn align_claude_tool_results<'a>(parts: Vec<Res<'a>>, tool_use_ids: &[Vec<u8>]) -> Vec<Res<'a>> {
    if tool_use_ids.is_empty() {
        return parts;
    }
    let slots: Vec<usize> = (0..parts.len())
        .filter(|&i| parts[i].get("type").bytes().as_ref() == b"tool_result")
        .collect();
    if slots.len() != tool_use_ids.len() {
        return parts;
    }
    let mut used = vec![false; slots.len()];
    let mut order = Vec::with_capacity(slots.len());
    for id in tool_use_ids {
        let found = slots.iter().enumerate().position(|(n, &slot)| {
            !used[n] && !id.is_empty() && parts[slot].get("tool_use_id").bytes().as_ref() == id.as_slice()
        });
        let Some(n) = found else { return parts };
        used[n] = true;
        order.push(slots[n]);
    }
    let mut out = parts.clone();
    for (slot, from) in slots.iter().zip(order) {
        out[*slot] = parts[from].clone();
    }
    out
}

// ---------------------------------------------------------------------------------------
// OpenAI tool-call ordering (common/openai_tools.go)

/// common.AlignOpenAIToolCallMessages: moves each `tool` reply directly after the
/// assistant message that made the call, when every call ID of that assistant message is
/// unambiguous and answered exactly once later on.
pub fn align_openai_tool_call_messages(messages: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    align_openai_tool_call_messages_with(messages, &[])
}

/// AlignOpenAIToolCallMessages with extra call IDs treated as ambiguous (trimmed).
pub fn align_openai_tool_call_messages_with(messages: Vec<Vec<u8>>, extra_ambiguous: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if messages.len() <= 1 {
        return messages;
    }
    struct Assistant {
        index: usize,
        call_ids: Vec<Vec<u8>>,
        has_empty: bool,
    }
    let mut assistants = vec![];
    let mut assistant_by_call: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut ambiguous: HashSet<Vec<u8>> = extra_ambiguous
        .iter()
        .map(|id| trim_space(id).to_vec())
        .filter(|id| !id.is_empty())
        .collect();
    let mut tools_by_call: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    for (i, raw) in messages.iter().enumerate() {
        match gj::get(raw, "role").bytes().as_ref() {
            b"assistant" => {
                let calls = gj::get(raw, "tool_calls");
                if !calls.is_array() {
                    continue;
                }
                let calls = calls.array();
                if calls.is_empty() {
                    continue;
                }
                let mut call_ids = vec![];
                let mut has_empty = false;
                for call in &calls {
                    let id = call.get("id").bytes().into_owned();
                    if id.is_empty() {
                        ambiguous.insert(vec![]);
                        has_empty = true;
                        continue;
                    }
                    if assistant_by_call.insert(id.clone(), i).is_some() {
                        ambiguous.insert(id.clone());
                    }
                    call_ids.push(id);
                }
                if !call_ids.is_empty() || has_empty {
                    assistants.push(Assistant {
                        index: i,
                        call_ids,
                        has_empty,
                    });
                }
            }
            b"tool" => {
                let id = gj::get(raw, "tool_call_id").bytes().into_owned();
                if id.is_empty() {
                    ambiguous.insert(vec![]);
                } else {
                    let indexes = tools_by_call.entry(id.clone()).or_default();
                    indexes.push(i);
                    if indexes.len() > 1 {
                        ambiguous.insert(id);
                    }
                }
            }
            _ => {}
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    'assistants: for a in &assistants {
        if a.has_empty {
            continue;
        }
        let mut matched = vec![];
        for id in &a.call_ids {
            match tools_by_call.get(id).map(Vec::as_slice) {
                Some(&[tool]) if !ambiguous.contains(id) && tool > a.index => matched.push(tool),
                _ => continue 'assistants,
            }
        }
        matched.sort_unstable();
        if matched
            .iter()
            .enumerate()
            .any(|(offset, &tool)| tool != a.index + offset + 1)
        {
            groups.insert(a.index, matched);
        }
    }
    if groups.is_empty() {
        return messages;
    }
    let moved: HashSet<usize> = groups.values().flatten().copied().collect();
    let mut out = Vec::with_capacity(messages.len());
    for (i, message) in messages.iter().enumerate() {
        if moved.contains(&i) {
            continue;
        }
        out.push(message.clone());
        if let Some(tools) = groups.get(&i) {
            out.extend(tools.iter().map(|&t| messages[t].clone()));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Function names and file data (util/util.go, common/file_data.go)

/// util.SanitizeFunctionName: runes outside `[a-zA-Z0-9_.:-]` (each invalid byte counts
/// as one) become `_`, a leading non-letter gets a `_` prefix, at most 64 bytes.
pub fn sanitize_function_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return vec![];
    }
    let mut s: Vec<u8> = go_runes(name)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c as u8
            } else {
                b'_'
            }
        })
        .collect();
    if !(s[0].is_ascii_alphabetic() || s[0] == b'_') {
        s.truncate(63);
        s.insert(0, b'_');
    }
    s.truncate(64);
    s
}

pub(crate) fn go_base64(padded: bool) -> base64::engine::GeneralPurpose {
    use base64::engine::{DecodePaddingMode, GeneralPurposeConfig};
    base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(padded)
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(if padded {
                DecodePaddingMode::RequireCanonical
            } else {
                DecodePaddingMode::RequireNone
            }),
    )
}

pub(crate) fn go_base64_decode(input: &[u8], padded: bool) -> Option<Vec<u8>> {
    let input: Vec<u8> = input.iter().copied().filter(|&c| c != b'\r' && c != b'\n').collect();
    base64::Engine::decode(&go_base64(padded), input).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_urls_require_an_http_authority_and_valid_path() {
        // Media input policy: HTTP(S), a host, a numeric port, and valid path escapes.
        for (url, want) in [
            ("https://[broken", false),
            ("https://ex%zzample.com/", false),
            ("https://ex%41mple.com/", false),
            ("https://example.com:80a/", false),
            ("https://[::1]:x/", false),
            ("https://a:b:c/", false),
            ("https://exa mple.com", false),
            ("https://[1.2.3.4]/", false),
            ("https://[::1%25]/", false),
            ("https://example.com/%zz", false),
            ("https://example.com/a#%zz", false),
            ("https://us er@example.com/", false),
            ("https://user@/", false),
            ("https:///path", false),
            ("https:example.com", false),
            ("ftp://example.com", false),
            ("http://user:pa%20ss@example.com/x", true),
            ("https://[::1]:8443/a", true),
            ("https://[::1%25en0]/", true),
            ("  HTTPS://Example.com/a.png  ", true),
            ("https://例子.测试/图.png", true),
        ] {
            assert_eq!(is_http_url(url.as_bytes()), want, "{url}");
        }
        // A Claude turn whose only part is an unparseable image URL empties and is
        // refused; a valid IPv6 URL is sent.
        let codex = |url: &str| {
            let body = format!(
                r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"url","url":"{url}"}}}}]}}]}}"#
            );
            let ctx = crate::translation::RequestCtx {
                registry: None,
                model: "m",
                stream: false,
                tool_search: false,
                system_turns: false,
            };
            crate::translation::translate_request(
                crate::format::Format::Claude,
                crate::format::Format::Codex,
                &ctx,
                body.as_bytes(),
            )
        };
        for url in ["https://[broken", "https://[::1%25]/a.png"] {
            assert_eq!(codex(url).unwrap_err().0, "unsupported content part: image", "{url}");
        }
        assert!(codex("https://[::1]:8443/a.png").is_ok());
    }

    #[test]
    fn boundary_whitespace_is_trimmed_without_repairing_payload_bytes() {
        assert_eq!(trim_space(" \u{a0}x\u{2003}\n".as_bytes()), b"x");
        // Invalid bytes are not whitespace and stop trimming.
        assert_eq!(trim_space(b" \xff "), b"\xff");
        assert_eq!(trim_space(b"   "), b"");
    }

    #[test]
    fn sanitize_counts_runes_not_bytes() {
        assert_eq!(sanitize_claude_function_name("é.b\u{ff}".as_bytes()), b"__b_");
        assert_eq!(sanitize_claude_function_name(b"\xff\xfe"), b"__");
        assert_eq!(sanitize_claude_function_name(&[b'a'; 70]).len(), 64);
        let id = sanitize_claude_tool_id(b"");
        assert!(id.starts_with(b"toolu_"));
    }
}

/// Writes one SSE event from its fields, for [`claude_messages_json_to_sse`].
type EmitEvent<'a> = dyn FnMut(&[(&str, &[u8])]) + 'a;

/// `ClaudeMessagesJSONToSSE`: a native Messages response (`type: message` with a
/// `content` array) as the SSE events its stream would have carried, for the SSE
/// aggregators, plus its model. Anything else is returned unchanged with no model.
/// Events are written as Go's `json.Marshal` of a map: sorted keys, raw values
/// compacted and HTML-escaped.
pub fn claude_messages_json_to_sse(raw: &[u8]) -> (Cow<'_, [u8]>, Vec<u8>) {
    if !gj::valid(raw) {
        return (Cow::Borrowed(raw), vec![]);
    }
    let root = gj::parse(raw);
    let content = root.get("content");
    if &*root.get("type").s != b"message" || !content.is_array() {
        return (Cow::Borrowed(raw), vec![]);
    }
    let mut out = Vec::with_capacity(raw.len() * 2);
    let mut emit = |fields: &[(&str, &[u8])]| {
        out.extend_from_slice(b"data: {");
        for (i, (key, value)) in fields.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            gj::marshal_str(&mut out, key.as_bytes(), true);
            out.push(b':');
            out.extend_from_slice(value);
        }
        out.extend_from_slice(b"}\n\n");
    };
    let string = |s: &[u8]| {
        let mut v = vec![];
        gj::marshal_str(&mut v, s, true);
        v
    };
    let mut message = raw.to_vec();
    gj::set_raw(&mut message, "content", b"[]");
    gj::set_raw(&mut message, "stop_reason", b"null");
    gj::set_raw(&mut message, "stop_sequence", b"null");
    emit(&[
        ("message", &gj::compact(&message, true)),
        ("type", b"\"message_start\""),
    ]);
    for (index, block) in content.array().iter().enumerate() {
        let index = index.to_string();
        let kind = block.get("type");
        let mut start = block.raw().to_vec();
        let delta = match &*kind.s {
            b"text" => {
                gj::set_str(&mut start, "text", "");
                Some((("text", string(&block.get("text").s)), "\"text_delta\""))
            }
            b"tool_use" => {
                gj::set_raw(&mut start, "input", b"{}");
                let input = block.get("input");
                let input = if input.raw().is_empty() {
                    &b"{}"[..]
                } else {
                    input.raw()
                };
                Some((("partial_json", string(input)), "\"input_json_delta\""))
            }
            b"thinking" => {
                gj::set_str(&mut start, "thinking", "");
                gj::set_str(&mut start, "signature", "");
                Some((("thinking", string(&block.get("thinking").s)), "\"thinking_delta\""))
            }
            _ => None,
        };
        let block_delta = |out: &mut EmitEvent<'_>, (key, value): (&str, &[u8]), kind: &str| {
            let mut delta = b"{".to_vec();
            gj::marshal_str(&mut delta, key.as_bytes(), true);
            delta.push(b':');
            delta.extend_from_slice(value);
            delta.extend_from_slice(b",\"type\":");
            delta.extend_from_slice(kind.as_bytes());
            delta.push(b'}');
            out(&[
                ("delta", &delta),
                ("index", index.as_bytes()),
                ("type", b"\"content_block_delta\""),
            ]);
        };
        emit(&[
            ("content_block", &gj::compact(&start, true)),
            ("index", index.as_bytes()),
            ("type", b"\"content_block_start\""),
        ]);
        if let Some(((key, value), kind)) = delta {
            block_delta(&mut emit, (key, &value), kind);
        }
        if &*kind.s == b"text" {
            for citation in block.get("citations").array() {
                block_delta(
                    &mut emit,
                    ("citation", &gj::compact(citation.raw(), true)),
                    "\"citations_delta\"",
                );
            }
        }
        let signature = block.get("signature");
        if &*kind.s == b"thinking" && signature.exists() {
            block_delta(&mut emit, ("signature", &string(&signature.s)), "\"signature_delta\"");
        }
        emit(&[("index", index.as_bytes()), ("type", b"\"content_block_stop\"")]);
    }
    let usage = root.get("usage");
    let usage = if usage.raw().is_empty() {
        b"{}".to_vec()
    } else {
        gj::compact(usage.raw(), true)
    };
    let value = |r: Res<'_>| gj::AnyValue::from_res(&r).marshal().unwrap_or_else(|| b"null".to_vec());
    let mut delta = b"{\"stop_reason\":".to_vec();
    delta.extend_from_slice(&value(root.get("stop_reason")));
    delta.extend_from_slice(b",\"stop_sequence\":");
    delta.extend_from_slice(&value(root.get("stop_sequence")));
    delta.push(b'}');
    emit(&[("delta", &delta), ("type", b"\"message_delta\""), ("usage", &usage)]);
    emit(&[("type", b"\"message_stop\"")]);
    (Cow::Owned(out), root.get("model").s.to_vec())
}

/// `UserTurnDrops`: a part a translation cannot send is dropped, but a user turn left
/// with nothing to send is refused (`UnsupportedPartError`, a request-scoped 400)
/// rather than forwarded empty. The first dropped type of the first emptied turn is
/// reported.
#[derive(Default)]
pub struct UserTurnDrops {
    turn: Option<String>,
    first: Option<String>,
    /// The first part dropped anywhere, for [`Self::strict_result`].
    any: Option<String>,
    /// The first part refused outright ([`Self::refuse_part`]).
    refused: Option<String>,
}

impl UserTurnDrops {
    pub fn drop_part(&mut self, part_type: &str) {
        if self.turn.is_none() {
            self.turn = Some(part_type.to_owned());
        }
        if self.any.is_none() {
            self.any = Some(part_type.to_owned());
        }
    }

    /// A recognised document or media part that the destination cannot express in a
    /// documented shape refuses the request whatever else its turn holds: sending the
    /// rest would silently change what the caller sent (#243). Use it where no Go
    /// behaviour a client relies on drops the part instead.
    pub fn refuse_part(&mut self, what: &str) {
        if self.refused.is_none() {
            self.refused = Some(what.to_owned());
        }
        if self.any.is_none() {
            self.any = Some(what.to_owned());
        }
    }

    /// Only the [`Self::refuse_part`] refusals, for a caller that forwards an emptied
    /// turn as Go does.
    pub fn refused(&self) -> Result<(), crate::translation::Error> {
        match &self.refused {
            None => Ok(()),
            Some(t) => Err(crate::translation::Error(format!("unsupported content part: {t}"))),
        }
    }

    /// The Codex translators' rule (`docs/codex/CONTRACT.md` "Translated route"): any
    /// part the destination cannot express refuses the request before it is sent, so
    /// no content is lost without the client knowing.
    pub fn strict_result(&self, destination: &str) -> Result<(), crate::translation::Error> {
        match self.any.as_deref() {
            None => Ok(()),
            Some(kind) => {
                let kind = if kind.is_empty() { "unknown" } else { kind };
                Err(crate::translation::Error(format!(
                    "unsupported conversion: `{kind}` cannot be expressed in a {destination} request; remove it or send the request to a provider that accepts it"
                )))
            }
        }
    }

    /// Closes the current user turn, which contributed `sendable` parts.
    pub fn end_turn(&mut self, sendable: usize) {
        let turn = self.turn.take();
        if sendable == 0 && self.first.is_none() {
            self.first = turn;
        }
    }

    pub fn result(&self) -> Result<(), crate::translation::Error> {
        self.refused()?;
        match &self.first {
            None => Ok(()),
            Some(t) if t.is_empty() => Err(crate::translation::Error("unsupported content part".into())),
            Some(t) => Err(crate::translation::Error(format!("unsupported content part: {t}"))),
        }
    }
}

/// `IsHTTPURL`: Go's `url.Parse` succeeds, the host is non-empty and the scheme is http(s).
pub fn is_http_url(value: &[u8]) -> bool {
    // Go keeps invalid UTF-8 bytes; url.Parse accepts any byte >= 0x80 where it accepts
    // U+FFFD, and only the host's emptiness is read.
    let value = String::from_utf8_lossy(trim_space(value));
    crate::config::go_url::parse(&value)
        .is_some_and(|u| !u.host().is_empty() && matches!(u.scheme.as_str(), "http" | "https"))
}
