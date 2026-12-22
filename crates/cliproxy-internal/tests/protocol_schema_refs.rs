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

fn break_cycles(schema: &Value) -> Option<Value> {
    gs::break_ref_cycles(&serde_json::to_vec(schema).unwrap()).map(|out| serde_json::from_slice(&out).unwrap())
}

/// Whether following every reference ends: a cycle is the only way these small schemas
/// nest past 100 levels.
fn expands(root: &Value, value: &Value, depth: usize) -> bool {
    let next = |v| expands(root, v, depth + 1);
    depth < 100
        && match value {
            Value::Array(items) => items.iter().all(next),
            Value::Object(node) => {
                let target = node.get("$ref").and_then(|r| root.pointer(&r.as_str()?[1..]));
                target.is_none_or(next) && node.values().all(next)
            }
            _ => true,
        }
}

#[test]
fn only_the_reference_that_closes_a_cycle_is_cut() {
    let tree = json!({
        "$defs": {
            "label": {"type": "string"},
            "node": {
                "type": "object",
                "description": "A node.",
                "properties": {
                    "label": {"$ref": "#/$defs/label"},
                    "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}
                }
            }
        },
        "type": "object",
        "properties": {"tree": {"$ref": "#/$defs/node"}}
    });
    let mut want = tree.clone();
    want["$defs"]["node"]["properties"]["children"]["items"] =
        json!({"type": "object", "description": "A node. (See: node)"});
    assert_eq!(break_cycles(&tree), Some(want));
}

#[test]
fn every_kind_of_local_cycle_ends() {
    for schema in [
        json!({"type": "object", "properties": {"next": {"$ref": "#"}}}),
        json!({"$ref": "#"}),
        json!({"$ref": "#/$defs/a", "$defs": {"a": {"type": "object", "properties": {"a": {"$ref": "#/$defs/a"}}}}}),
        // The target contains the reference without being a definition.
        json!({"properties": {"tree": {"type": "array", "items": {"$ref": "#/properties/tree"}}}}),
        // Entered below the definition the cycle goes through.
        json!({"$ref": "#/$defs/a/properties/b", "$defs": {"a": {"properties": {"b": {"items": {"$ref": "#/$defs/a"}}}}}}),
        // Mutual, through an array, and beside sibling keywords that hold another cycle.
        json!({"definitions": {
            "a": {"anyOf": [{"type": "string"}, {"$ref": "#/definitions/b"}]},
            "b": {"$ref": "#/definitions/a", "properties": {"b": {"$ref": "#/definitions/b"}}}
        }}),
        // Definitions kept under a keyword JSON Schema does not know.
        json!({"components": {"schemas": {"a": {"items": {"$ref": "#/components/schemas/a"}}}}}),
        json!({"components": {"schemas": {"default": {"items": {"$ref": "#/components/schemas/default"}}}}}),
        // Names that are not keywords.
        json!({"items": {"$ref": "#"}, "dependentRequired": {"$id": ["a"]}}),
        // A property may be named like a keyword.
        json!({"properties": {"default": {"items": {"$ref": "#"}}, "$id": {"type": "string"}, "$ref": {"$ref": "#"}}}),
    ] {
        assert!(!expands(&schema, &schema, 0), "{schema}");
        let out = break_cycles(&schema).unwrap_or_else(|| panic!("no cycle found in {schema}"));
        assert!(expands(&out, &out, 0), "{schema} became {out}");
        assert_eq!(break_cycles(&out), None, "{out}");
    }
}

#[test]
fn schemas_that_are_not_simple_local_cycles_are_left_alone() {
    let cycle = json!({"items": {"$ref": "#"}});
    assert!(break_cycles(&cycle).is_some());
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
        assert_eq!(break_cycles(&schema), None, "{schema}");
    }
    for schema in [
        // Shared and chained references without a cycle.
        json!({"$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"type": "string"}}, "items": [{"$ref": "#/$defs/a"}, {"$ref": "#/$defs/b"}]}),
        // Client data, not a reference.
        json!({"properties": {"x": {"default": {"$ref": "#"}, "enum": [{"$ref": "#"}]}}}),
        json!({"$ref": "#/$defs/missing"}),
        // A definition refers to the schema that holds it, which does not apply it.
        json!({"type": "string", "minLength": 2, "$defs": {"alias": {"$ref": "#"}}}),
        json!({"properties": {"x": {"type": "string", "$defs": {"alias": {"$ref": "#/properties/x"}}}, "y": {"$ref": "#/properties/x/$defs/alias"}}}),
        // `%20` names the property ` `, so this is no cycle.
        json!({"properties": {" ": {"type": "string"}, "%20": {"$ref": "#/properties/%20"}}}),
    ] {
        assert_eq!(break_cycles(&schema), None, "{schema}");
    }
    assert_eq!(
        gs::break_ref_cycles(br##"{"items":{"$ref":"#"}"##),
        None,
        "invalid JSON"
    );
}

#[test]
fn a_cycle_through_an_escaped_ref_keyword_is_cut() {
    assert_eq!(
        gs::break_ref_cycles(br##"{"items":{"\u0024ref":"#"}}"##).unwrap(),
        br##"{"items":{"description":"See: #"}}"##
    );
}

/// Definitions that all refer to each other have exponentially many reference paths, and a
/// target's type can be large. Neither is copied out, and a long chain of references does
/// not exhaust the stack.
#[test]
fn breaking_cycles_is_bounded() {
    let defs: serde_json::Map<_, _> = (0..30)
        .map(|i| {
            let refs: Vec<_> = (0..30).map(|j| json!({"$ref": format!("#/$defs/d{j}")})).collect();
            (format!("d{i}"), json!({"type": "object", "anyOf": refs}))
        })
        .collect();
    let schema = json!({"$defs": defs});
    let out = break_cycles(&schema).unwrap();
    assert!(out.to_string().len() < 4 * schema.to_string().len());

    let large = json!({"type": "x".repeat(100_000), "items": vec![json!({"$ref": "#"}); 100]});
    assert!(break_cycles(&large).unwrap().to_string().len() < 200_000);

    let mut chain: serde_json::Map<_, _> = (0..50_000)
        .map(|i| (format!("d{i}"), json!({"$ref": format!("#/$defs/d{}", i + 1)})))
        .collect();
    chain.insert("d50000".into(), json!({"$ref": "#/$defs/d0"}));
    assert_eq!(break_cycles(&json!({"$ref": "#/$defs/d0", "$defs": chain})), None);
}
