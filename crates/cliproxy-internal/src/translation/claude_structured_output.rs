//! Claude's native structured output, `output_config.format`, for the `json_schema`
//! formats of Chat Completions and Responses (#316).
//!
//! Sources, read 2026-12-22 (<https://platform.claude.com/docs/en/build-with-claude/>):
//! `structured-outputs` (supported models; no citations or assistant prefill),
//! `structured-outputs/schema-rules` (JSON Schema limits) and
//! `structured-outputs/later-models` (after Claude 5.5, unknown keywords are a 400 too).
//! A request Anthropic might refuse keeps the instruction text it already has, so only
//! what those pages allow outright is sent natively.

use crate::catalog::claude_family_ids;
use crate::protocol::json::{self as gj, Kind, Res};
use crate::translation::common;
use serde_json::{Map, Value};

/// Sends `format`'s schema as `output_config.format` in `out`, a finished Claude request
/// whose last system block is `format`'s instruction, when Claude takes it. The format has
/// no field for the client's name and description, so that block keeps them.
pub(crate) fn apply(out: &mut Vec<u8>, model: &str, format: &Res<'_>) {
    if common::norm(&format.get("type")) != "json_schema" || !supported(model) {
        return;
    }
    let schema = common::structured_output_schema(format);
    let body = gj::parse(out);
    let messages = body.get("messages").array();
    let mut limits = Limits::default();
    // The limits add up over the output schema and every strict tool. Web search answers
    // carry citations.
    let fits = limits.root(&schema.raw)
        && body.get("tools").array().iter().all(|tool| {
            !tool.get("type").str().starts_with("web_search")
                && (tool.get("strict").kind != Kind::True || limits.root(&tool.get("input_schema").raw))
        })
        && messages.last().is_none_or(|m| m.get("role").str() != "assistant")
        && !messages.iter().any(|m| {
            m.get("content")
                .array()
                .iter()
                .any(|part| part.get("citations").exists() || part.get("type").str() == "web_search_tool_result")
        });
    let Some(block) = body.get("system").array().len().checked_sub(1).filter(|_| fits) else {
        return;
    };
    let mut text = b"Your response must follow the JSON schema given as the output format.\n".to_vec();
    text.extend_from_slice(&common::structured_output_labels(format));
    gj::set_str(out, &format!("system.{block}.text"), common::trim_space(&text));
    // The dialect is not a documented keyword; the subset means the same in each.
    let mut schema = schema.raw.to_vec();
    gj::delete(&mut schema, "$schema");
    gj::set_str(out, "output_config.format.type", "json_schema");
    gj::set_raw(out, "output_config.format.schema", schema);
}

/// The models the page lists, without snapshot dates. A name outside it, such as a
/// gateway's own, keeps the instruction, so a new model is added here.
const MODELS: [&str; 20] = [
    "claude-fable-5-2",
    "claude-mythos-5-2",
    "claude-fable-5-1",
    "claude-mythos-5-1",
    "claude-fable-5",
    "claude-mythos-5",
    "claude-mythos-preview",
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-sonnet-5-6",
    "claude-sonnet-5-5",
    "claude-sonnet-5",
    "claude-haiku-5-5",
    "claude-haiku-4-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "claude-opus-4-5",
];

fn supported(model: &str) -> bool {
    MODELS.contains(&model) || claude_family_ids(model).iter().any(|id| MODELS.contains(id))
}

const TYPES: [&str; 7] = ["object", "array", "string", "integer", "number", "boolean", "null"];
const FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

/// What the schemas of one request use of Anthropic's combined limits.
#[derive(Default)]
struct Limits {
    /// `anyOf` and type arrays; at most 16.
    unions: usize,
    /// Subschemas, counted again at each `$ref`. Anthropic does not publish its limit on
    /// the compiled grammar; this bound is ours, and it also ends a recursive `$ref`.
    /// ponytail: a schema under it can still be "too complex for compilation"; retry with
    /// the instruction on that 400 if a real client meets it.
    subschemas: usize,
}

impl Limits {
    /// Whether Claude takes this whole schema. An optional property is refused: Claude can
    /// lose its value (schema-rules, "Property ordering"), and OpenAI's strict mode has none.
    fn root(&mut self, raw: &[u8]) -> bool {
        let Ok(Value::Object(root)) = serde_json::from_slice(raw) else {
            return false;
        };
        let mut top = root.clone();
        top.remove("$schema");
        let definitions = [top.remove("$defs"), top.remove("definitions")];
        self.schema(&root, &Value::Object(top)) && {
            // A definition nothing refers to must be valid too, but adds nothing.
            let unions = self.unions;
            let valid = definitions.iter().flatten().all(|group| {
                group
                    .as_object()
                    .is_some_and(|group| group.values().all(|schema| self.schema(&root, schema)))
            });
            self.unions = unions;
            valid
        }
    }

    fn schema(&mut self, root: &Map<String, Value>, schema: &Value) -> bool {
        let Some(map) = schema.as_object() else {
            return false;
        };
        self.subschemas += 1;
        let types: Vec<&str> = match map.get("type") {
            Some(Value::String(one)) => vec![one],
            Some(Value::Array(many)) => many.iter().map(|t| t.as_str().unwrap_or_default()).collect(),
            _ => vec![],
        };
        self.unions += usize::from(map.contains_key("anyOf") || types.len() > 1);
        if self.subschemas > 256 || self.unions > 16 {
            return false;
        }
        // Only annotations may stand beside these two.
        for keyword in ["anyOf", "$ref"] {
            let Some(value) = map.get(keyword) else { continue };
            return map
                .iter()
                .all(|(k, v)| k == keyword || matches!(k.as_str(), "title" | "description") && v.is_string())
                && match value {
                    Value::Array(branches) if keyword == "anyOf" => {
                        !branches.is_empty() && branches.iter().all(|branch| self.schema(root, branch))
                    }
                    // A plain definition name only: no path or escape to resolve.
                    Value::String(target) if keyword == "$ref" => ["$defs", "definitions"]
                        .iter()
                        .find_map(|group| {
                            let name = target.strip_prefix("#/")?.strip_prefix(group)?.strip_prefix('/')?;
                            root.get(*group)?.get(name).filter(|_| !name.contains(['/', '~', '%']))
                        })
                        .is_some_and(|definition| self.schema(root, definition)),
                    _ => false,
                };
        }
        let is = |name: &str| types.contains(&name);
        let discrete = map.contains_key("enum") || map.contains_key("const");
        let scalar = |v: &Value| !v.is_object() && !v.is_array();
        let required = map.get("required").and_then(Value::as_array);
        (types.len() == 1 || discrete != (types.len() > 1))
            && types.iter().all(|t| TYPES.contains(t))
            && (!is("object") || map.contains_key("properties") && map.contains_key("additionalProperties"))
            && (!is("array") || map.contains_key("items"))
            && map.iter().all(|(keyword, value)| match keyword.as_str() {
                "type" => !types.is_empty(),
                "default" => true,
                "title" | "description" => value.is_string(),
                "properties" => value.as_object().is_some_and(|properties| {
                    is("object")
                        && required.map_or(0, Vec::len) == properties.len()
                        && properties.iter().all(|(name, property)| {
                            self.schema(root, property) && required.is_some_and(|r| r.iter().any(|r| r == name))
                        })
                }),
                "required" => is("object") && required.is_some(),
                "additionalProperties" => is("object") && *value == Value::Bool(false),
                "items" => is("array") && self.schema(root, value),
                "minItems" => is("array") && matches!(value.as_u64(), Some(0 | 1)),
                "enum" => value.as_array().is_some_and(|v| !v.is_empty() && v.iter().all(scalar)),
                "const" => scalar(value),
                "format" => is("string") && value.as_str().is_some_and(|f| FORMATS.contains(&f)),
                _ => false,
            })
    }
}

#[cfg(test)]
mod tests {
    use crate::format::Format;
    use crate::translation::{RequestCtx, translate_request};
    use serde_json::{Value, json};

    fn answer() -> Value {
        json!({"type":"object","properties":{"x":{"type":"string"}},"required":["x"],"additionalProperties":false})
    }

    fn convert(source: Format, model: &str, body: Value) -> Value {
        let ctx = RequestCtx {
            model,
            stream: false,
            registry: None,
            tool_search: false,
            system_turns: false,
        };
        let body = serde_json::to_vec(&body).unwrap();
        serde_json::from_slice(&translate_request(source, Format::Claude, &ctx, &body).unwrap()).unwrap()
    }

    fn chat(model: &str, schema: Value, extra: Value) -> Value {
        let mut body = json!({
            "messages":[{"role":"system","content":"Be brief."},{"role":"user","content":"Hi"}],
            "response_format":{"type":"json_schema","json_schema":{
                "name":"answer","description":"One result","strict":true,"schema":schema}}
        });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        convert(Format::OpenAI, model, body)
    }

    fn responses(model: &str, schema: Value, extra: Value) -> Value {
        let mut body = json!({
            "instructions":"Be brief.","input":"Hi",
            "text":{"format":{"type":"json_schema","name":"answer","description":"One result","strict":true,"schema":schema}}
        });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        convert(Format::OpenAIResponse, model, body)
    }

    /// Whether the request went out natively; either way the last system block keeps the
    /// name and description, and only the instruction repeats the schema.
    fn native(out: &Value) -> bool {
        let system = out["system"].as_array().unwrap();
        let last = system.last().unwrap()["text"].as_str().unwrap();
        assert!(
            last.contains("Schema Name: answer") && last.contains("Schema Description: One result"),
            "{out}"
        );
        let native = out["output_config"].get("format").is_some();
        assert_ne!(
            native,
            last.contains("conforms strictly to the following JSON schema"),
            "{out}"
        );
        native
    }

    #[test]
    fn both_client_formats_send_the_schema_natively_beside_the_effort() {
        let mut schema = answer();
        schema["$schema"] = json!("http://json-schema.org/draft-07/schema#");
        for out in [
            chat("claude-opus-5-6", schema.clone(), json!({"reasoning_effort":"high"})),
            responses(
                "claude-opus-5-6",
                schema.clone(),
                json!({"reasoning":{"effort":"high"}}),
            ),
        ] {
            assert!(native(&out));
            assert_eq!(
                out["output_config"],
                json!({"effort":"high","format":{"type":"json_schema","schema":answer()}})
            );
            assert_eq!(out["system"].as_array().unwrap().len(), 2, "{out}");
            assert_eq!(out["system"][0]["text"], "Be brief.");
        }
    }

    #[test]
    fn only_documented_models_get_it() {
        for (model, want) in [
            ("claude-sonnet-4-6", true),
            ("claude-opus-4-5-20251101", true),
            ("claude-opus-5-5[1m]", true),
            ("claude-haiku-4-5-20251001", true),
            ("claude-fable-5-2", true),
            ("claude-mythos-5-2", true),
            ("claude-sonnet-5-5", true),
            ("claude-opus-4-20250514", false),
            ("claude-opus-4-1-20250805", false),
            ("claude-sonnet-4-20250514", false),
            ("claude-3-7-sonnet-20250219", false),
            ("claude-opus-4-5-custom", false),
            ("some-gateway-model", false),
        ] {
            assert_eq!(native(&chat(model, answer(), json!({}))), want, "chat {model}");
            assert_eq!(
                native(&responses(model, answer(), json!({}))),
                want,
                "responses {model}"
            );
        }
    }

    #[test]
    fn a_schema_claude_might_refuse_keeps_the_instruction() {
        let object = |property: Value| json!({"type":"object","properties":{"x":property},"required":["x"],"additionalProperties":false});
        let with = |key: &str, value: Value| {
            let mut schema = answer();
            schema[key] = value;
            schema
        };
        let refs = |group: &str, definition: Value| {
            let mut schema = object(json!({"$ref":format!("#/{group}/node"),"description":"d"}));
            schema[group] = json!({"node":definition});
            schema
        };
        let nullable = |count: usize| {
            let names: Vec<String> = (0..count).map(|i| format!("p{i}")).collect();
            let properties: serde_json::Map<String, Value> = names
                .iter()
                .map(|n| (n.clone(), json!({"type":["string","null"]})))
                .collect();
            json!({"type":"object","properties":properties,"required":names,"additionalProperties":false})
        };
        for (schema, want) in [
            (object(json!({"type":"array","minItems":1,"items":answer()})), true),
            (
                object(json!({"type":"string","enum":["a","b"],"title":"T","default":"a"})),
                true,
            ),
            (object(json!({"const":1})), true),
            (object(json!({"type":"string","format":"date-time"})), true),
            (
                object(json!({"description":"d","anyOf":[{"type":"integer"},{"type":"null"}]})),
                true,
            ),
            (refs("$defs", answer()), true),
            (refs("definitions", answer()), true),
            (nullable(16), true),
            (nullable(17), false),
            // An optional property, and objects that are not closed.
            (with("required", json!([])), false),
            (with("additionalProperties", json!(true)), false),
            (
                json!({"type":"object","properties":{"x":{"type":"string"}},"required":["x"]}),
                false,
            ),
            // Documented as a 400, or accepted without being enforced.
            (object(json!({"oneOf":[{"type":"integer"},{"type":"null"}]})), false),
            (object(json!({"type":"string","anyOf":[{"type":"string"}]})), false),
            (object(json!({"allOf":[{"type":"string"}]})), false),
            (object(json!({"type":"integer","minimum":1})), false),
            (object(json!({"type":"string","maxLength":5})), false),
            (object(json!({"type":"string","pattern":"^a"})), false),
            (object(json!({"type":"string","format":"regex"})), false),
            (object(json!({"type":"string","nullable":true})), false),
            (
                object(json!({"type":"array","minItems":2,"items":{"type":"string"}})),
                false,
            ),
            (object(json!({"enum":[{"a":1}]})), false),
            (object(json!({"$ref":"http://example.test/s"})), false),
            (object(json!({"$ref":"#/$defs/missing"})), false),
            (refs("$defs", object(json!({"$ref":"#/$defs/node"}))), false),
            (
                json!({"type":"object","properties":{"x":{"$ref":"#/$defs/a~1b"}},"required":["x"],"additionalProperties":false,
                    "$defs":{"a~1b":{"type":"string"},"a/b":{"$ref":"#/$defs/a~1b"}}}),
                false,
            ),
            (with("$defs", json!({"unused":{"not":{}}})), false),
            (object(json!({})), false),
            (object(json!(true)), false),
        ] {
            assert_eq!(
                native(&chat("claude-opus-5-6", schema.clone(), json!({}))),
                want,
                "{schema}"
            );
            assert_eq!(
                native(&responses("claude-opus-5-6", schema.clone(), json!({}))),
                want,
                "{schema}"
            );
        }
    }

    #[test]
    fn the_rest_of_the_request_decides_too() {
        // Strict tools share the limits; only Chat sends Claude `strict`.
        let mut optional = answer();
        optional["required"] = json!([]);
        for (strict, parameters, want) in [
            (true, answer(), true),
            (false, optional.clone(), true),
            (true, optional, false),
        ] {
            let tools =
                json!({"tools":[{"type":"function","function":{"name":"f","strict":strict,"parameters":parameters}}]});
            assert_eq!(
                native(&chat("claude-opus-5-6", answer(), tools.clone())),
                want,
                "{tools}"
            );
        }
        for extra in [
            json!({"tools":[{"type":"web_search"}]}),
            json!({"input":[
                {"role":"user","content":"Hi"},
                {"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"q"},
                    "results":[{"type":"web_search_result","url":"https://example.test","title":"T","encrypted_content":"e"}]},
                {"role":"user","content":"Go on"}]}),
            json!({"input":[
                {"role":"user","content":"Hi"},
                {"role":"assistant","content":[{"type":"output_text","text":"Cited.","annotations":[
                    {"type":"web_search_result_location","url":"https://example.test","encrypted_index":"e"}]}]},
                {"role":"user","content":"Go on"}]}),
        ] {
            assert!(
                !native(&responses("claude-opus-5-6", answer(), extra.clone())),
                "{extra}"
            );
        }
        let prefill = json!({"messages":[{"role":"user","content":"Hi"},{"role":"assistant","content":"{"}]});
        assert!(!native(&chat("claude-opus-4-5", answer(), prefill)));
    }

    #[test]
    fn formats_without_a_schema_keep_the_json_instruction() {
        for format in [
            json!({"type":"json_object"}),
            json!({"type":"json_schema","json_schema":{"name":"answer"}}),
        ] {
            let out = chat("claude-opus-5-6", answer(), json!({"response_format":format}));
            assert!(out.get("output_config").is_none(), "{out}");
            assert!(
                out["system"][1]["text"].as_str().unwrap().contains("valid JSON object"),
                "{out}"
            );
        }
    }
}
