//! Local JSON Schema references, using small schemas and semantic assertions.
use cliproxy_internal::protocol::schema_refs as gs;
use serde_json::{Value, json};

fn inline(schema: Value) -> Value {
    serde_json::from_slice(&gs::inline_local_refs(&serde_json::to_vec(&schema).unwrap())).unwrap()
}

#[test]
fn local_references_inline_targets_and_keep_sibling_constraints() {
    let schema = json!({"$defs":{"label":{"type":"string","minLength":2,"description":"definition"}},"type":"object","properties":{"name":{"$ref":"#/$defs/label","description":"caller","maxLength":8}}});
    let result = inline(schema);
    assert_eq!(
        result["properties"]["name"],
        json!({"type":"string","minLength":2,"maxLength":8,"description":"caller"})
    );
}

#[test]
fn pointer_escapes_and_chained_references_resolve() {
    let result = inline(
        json!({"$defs":{"a/b~c":{"type":"integer"},"alias":{"$ref":"#/$defs/a~1b~0c"}},"properties":{"value":{"$ref":"#/$defs/alias"}}}),
    );
    assert_eq!(result["properties"]["value"], json!({"type":"integer"}));
}

#[test]
fn unresolved_external_and_cyclic_references_remain_valid_and_bounded() {
    for schema in [
        json!({"$ref":"https://example.invalid/schema","description":"remote"}),
        json!({"$ref":"#/$defs/missing","description":"missing"}),
        json!({"$defs":{"node":{"type":"object","properties":{"next":{"$ref":"#/$defs/node"}}}},"$ref":"#/$defs/node"}),
    ] {
        let output = inline(schema);
        assert!(output.is_object());
        assert!(output.to_string().len() < 4096, "cycles must degrade to a bounded hint");
    }
}

#[test]
fn schemas_without_references_keep_their_wire_bytes() {
    let input = br#"{ "properties": {"x":{"type":"string"}}, "default":{"$ref":"literal client data"} }"#;
    let output = gs::inline_local_refs(input);
    let parsed: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(parsed["default"], json!({"$ref":"literal client data"}));
    let plain = br#"{ "type" : "string", "description" : "\u0061" }"#;
    assert_eq!(gs::inline_local_refs(plain), plain);
}

/// A chain of 1,000 definitions in a 5-deep schema expands to about 2,000 nesting levels
/// within the inlining budget. Inlining runs on its own deep stack, so a caller on a 2 MiB
/// worker stack completes instead of aborting.
#[test]
fn a_definition_chain_expands_on_a_small_stack() {
    const N: usize = 1000;
    let mut defs = String::new();
    for i in 0..N {
        defs += &format!(
            r##""D{i}":{{"type":"object","properties":{{"a":{{"$ref":"#/$defs/D{}"}}}}}},"##,
            i + 1
        );
    }
    defs += &format!(r#""D{N}":{{"type":"string"}}"#);
    let schema = format!(
        r##"{{"type":"object","properties":{{"x":{{"type":"object","properties":{{"y":{{"$ref":"#/$defs/D0"}}}}}}}},"$defs":{{{defs}}}}}"##
    );
    let inlined = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || gs::inline_local_refs(schema.as_bytes()))
        .unwrap()
        .join()
        .unwrap();
    let expanded = inlined.windows(5).filter(|w| w == br#""a":{"#).count();
    assert!(expanded >= N, "{expanded} of {N} references expanded");
}

fn inline_cyclic(schema: &Value) -> Option<Value> {
    gs::inline_cyclic_refs(&serde_json::to_vec(schema).unwrap()).map(|out| serde_json::from_slice(&out).unwrap())
}

#[test]
fn recursive_schemas_are_inlined_until_they_repeat() {
    let node = |children: Value| {
        json!({"type": "object", "description": "A node.", "properties": {
            "label": {"type": "string"},
            "children": {"type": "array", "items": children}
        }})
    };
    let mut definition = node(json!({"$ref": "#/$defs/node"}));
    definition["properties"]["label"] = json!({"$ref": "#/$defs/label"});
    let tree = json!({
        "$defs": {"label": {"type": "string"}, "node": definition},
        "type": "object",
        "properties": {"tree": {"$ref": "#/$defs/node"}}
    });
    assert_eq!(
        inline_cyclic(&tree),
        Some(json!({"type": "object", "properties": {
            "tree": node(json!({"type": "object", "description": "A node. (See: node)"}))
        }}))
    );

    assert_eq!(
        inline_cyclic(&json!({"type": "object", "$ref": "#"})),
        Some(json!({"type": "object"}))
    );
    // Client data that looks like keywords is kept and does not count.
    let example = json!([{"$id": "root", "next": {"$ref": "other"}}]);
    assert_eq!(
        inline_cyclic(&json!({"properties": {"next": {"$ref": "#"}}, "examples": example})),
        Some(json!({"properties": {"next": {"description": "See: #"}}, "examples": example}))
    );

    for schema in [
        json!({"type": "object", "properties": {"next": {"$ref": "#"}}}),
        json!({"$ref": "#/$defs/a", "$defs": {"a": {"properties": {"a": {"$ref": "#/$defs/a"}}}}}),
        json!({"properties": {"tree": {"items": {"$ref": "#/properties/tree"}}}}),
        json!({"items": {"$ref": "#/definitions/a"}, "definitions": {
            "a": {"anyOf": [{"type": "string"}, {"$ref": "#/definitions/b"}]},
            "b": {"items": {"$ref": "#/definitions/a"}}
        }}),
        // Property names, not keywords.
        json!({"properties": {"$id": {"type": "string"}, "next": {"$ref": "#"}}, "dependentRequired": {"$id": ["next"]}}),
    ] {
        let out = inline_cyclic(&schema).unwrap_or_else(|| panic!("no cycle found in {schema}"));
        assert!(!out.to_string().contains("$ref"), "{schema} became {out}");
    }
}

#[test]
fn schemas_that_are_not_simple_local_cycles_are_left_alone() {
    let cycle = json!({"items": {"$ref": "#"}});
    assert!(inline_cyclic(&cycle).is_some());
    for (key, value) in [
        ("$id", json!("https://example.invalid/tree")),
        ("$anchor", json!("tree")),
        ("$dynamicAnchor", json!("tree")),
        ("$recursiveAnchor", json!(true)),
        ("not", json!({"$dynamicRef": "#tree"})),
        ("not", json!({"$recursiveRef": "#"})),
        ("not", json!({"$ref": "#tree"})),
        ("not", json!({"$ref": "other.json#/$defs/tree"})),
    ] {
        let mut schema = cycle.clone();
        schema[key] = value;
        assert_eq!(inline_cyclic(&schema), None, "{schema}");
    }
    // A scope inside a definition too large to expand still counts.
    let large = json!({"allOf": [{"$id": "https://example.invalid/default"}], "enum": ["x".repeat(262_144)]});
    assert_eq!(
        inline_cyclic(&json!({
            "properties": {"next": {"$ref": "#"}, "value": {"$ref": "#/components/schemas/default"}},
            "components": {"schemas": {"default": large}}
        })),
        None
    );
    // Shared and chained references, more than the inlining budget holds, and client data.
    let text = "x".repeat(100_000);
    for schema in [
        json!({"$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"type": "string"}}, "items": [{"$ref": "#/$defs/a"}, {"$ref": "#/$defs/b"}]}),
        json!({"$defs": {"a": {"pattern": text}}, "anyOf": vec![json!({"$ref": "#/$defs/a"}); 5]}),
        json!({"properties": {"x": {"default": {"$ref": "#"}}}}),
    ] {
        assert_eq!(inline_cyclic(&schema), None);
    }
}

/// Definitions that all refer to each other have exponentially many reference paths.
#[test]
fn inlining_cross_references_stays_within_the_budget() {
    let refs: Vec<_> = (0..30).map(|i| json!({"$ref": format!("#/$defs/d{i}")})).collect();
    let defs: serde_json::Map<_, _> = (0..30).map(|i| (format!("d{i}"), json!({"anyOf": refs}))).collect();
    let out = inline_cyclic(&json!({"$defs": defs, "items": {"$ref": "#/$defs/d0"}})).unwrap();
    assert!(out.to_string().len() < 1 << 20);
}
