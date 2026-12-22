//! Catalog schema and capability behavior. Payload contracts remain in docs/codex/CONTRACT.md.
use super::*;
use serde_json::{Value, json};

struct CatalogRegistry;
impl Registry for CatalogRegistry {
    fn lookup(&self, _: &str, _: Option<&str>) -> Option<ModelFacts> {
        None
    }
    fn providers(&self, _: &str) -> Vec<String> {
        vec!["claude".into()]
    }
    fn web_search(&self, _: &str) -> Option<bool> {
        Some(false)
    }
}

fn model() -> Value {
    json!({"slug":"custom","display_name":"Custom","description":"Description","base_instructions":"Instructions","minimal_client_version":"0","visibility":"list","default_reasoning_level":"low","context_window":1024,"max_context_window":2048,"priority":0,"supported_reasoning_levels":[{"effort":"low"}]})
}

#[test]
fn catalog_reports_available_models_and_version_supported_capabilities() {
    // `ultra` is a mode; an operator's own levels may still list it. `persistent` is a
    // mode this proxy does not list.
    for thinking in [
        json!({"levels":["low","medium","max"],"modes":["ultra","persistent"]}),
        json!({"levels":["low","medium","max","ultra"]}),
    ] {
        catalog_lists_the_efforts_of(&thinking);
    }
}

fn catalog_lists_the_efforts_of(thinking: &Value) {
    let available = [json!({"id":"custom","display_name":"Operator model","description":"Operator description","max_context_length":16384,"thinking":thinking}), json!({"id":"gpt-image-2.5"}), json!({"id":""})]
        .map(|v| GoValue::from_json(&v).into_object().unwrap());
    for version in ["0.143.99", "0.144.0"] {
        let output = build_response(&available, &CatalogRegistry, None, None, None, true, version);
        let output: Value = serde_json::from_slice(&marshal_compact(&output)).unwrap();
        let models = output["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        let custom = models.iter().find(|m| m["slug"] == "custom").unwrap();
        assert_eq!(custom["display_name"], "Operator model");
        assert_eq!(custom["description"], "Operator description");
        assert_eq!(custom["context_window"], 16384);
        assert_eq!(custom["multi_agent_version"], "v2");
        let efforts = custom["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["effort"].as_str().unwrap())
            .collect::<Vec<_>>();
        let expected: &[&str] = if version == "0.144.0" {
            &["low", "medium", "max", "ultra"]
        } else {
            &["low", "medium"]
        };
        assert_eq!(efforts, expected);
        assert_eq!(custom["default_reasoning_level"], "medium");
        assert_eq!(
            models.iter().find(|m| m["slug"] == "gpt-image-2.5").unwrap()["visibility"],
            "hide"
        );
    }
}

/// A model several providers serve keeps the levels and modes they share.
#[test]
fn shared_models_keep_the_modes_every_provider_declares() {
    let support = |modes: &[&str]| ThinkingSupport {
        levels: vec!["low".into()],
        modes: modes.iter().map(|m| (*m).to_owned()).collect(),
        ..Default::default()
    };
    let shared = |a: &[&str], b: &[&str]| intersect_thinking(&support(a), &support(b)).modes;
    assert_eq!(shared(&["ultra", "persistent"], &["ultra"]), ["ultra"]);
    assert!(shared(&["ultra"], &[]).is_empty());
}

#[test]
fn catalog_validation_checks_schema_and_relations_without_pinning_error_prose() {
    assert!(validate(&serde_json::to_vec(&json!({"models":[model()]})).unwrap()).is_ok());
    assert!(validate(crate::protocol::codex_client::CLIENT_MODELS_JSON.as_bytes()).is_ok());
    for bad in [
        json!({}),
        json!({"models":[]}),
        json!({"models":{}}),
        json!({"models":[model(),model()]}),
    ] {
        assert!(validate(&serde_json::to_vec(&bad).unwrap()).is_err());
    }
    for key in [
        "slug",
        "display_name",
        "description",
        "base_instructions",
        "minimal_client_version",
        "visibility",
        "default_reasoning_level",
        "context_window",
        "max_context_window",
        "priority",
        "supported_reasoning_levels",
    ] {
        let mut missing = model();
        missing.as_object_mut().unwrap().remove(key);
        assert!(
            validate(&serde_json::to_vec(&json!({"models":[missing]})).unwrap()).is_err(),
            "missing {key}"
        );
    }
    for (key, value) in [
        ("context_window", json!(0)),
        ("context_window", json!(4096)),
        ("priority", json!(-1)),
        ("priority", json!(0.5)),
        ("default_reasoning_level", json!("unknown")),
        ("supported_reasoning_levels", json!([{"effort":"low"},{"effort":"low"}])),
    ] {
        let mut invalid = model();
        invalid[key] = value;
        assert!(
            validate(&serde_json::to_vec(&json!({"models":[invalid]})).unwrap()).is_err(),
            "invalid {key}"
        );
    }
    assert!(validate(b"{").is_err());
}

#[test]
fn extended_reasoning_levels_start_at_the_client_capability_version() {
    for (version, enabled) in [
        ("0.143.99", false),
        ("0.143", false),
        ("0.144", true),
        ("0.144.0", true),
        ("v0.144.0-rc1", true),
        ("0.145.0", true),
    ] {
        assert_eq!(extended_levels(version), enabled, "{version}");
    }
}

/// Go `isCodexClientImageOrVideoModel`, with the GPT Image 2.6 IDs of CLIProxyAPI
/// PR #7261 (docs/DIFFERENCES-FROM-GO.md): hidden from the client catalog, prefixed or
/// not; the bare `gpt-image-2.6` is no known image model.
#[test]
fn gpt_image_built_ins_are_hidden_image_models() {
    for id in [
        "gpt-image-2.5-flare",
        "gpt-image-2.5-sunburst",
        "gpt-image-2.5",
        "gpt-image-2.6-flare",
        "gpt-image-2.6-sunburst",
    ] {
        assert!(image_or_video(id), "{id}");
        assert!(image_or_video(&format!("codex/{id}")), "codex/{id}");
        let mut entry = Map::new();
        apply_visibility(&mut entry, id);
        assert!(
            matches!(entry.get("visibility"), Some(GoValue::String(s)) if s == "hide"),
            "{id}"
        );
    }
    assert!(!image_or_video("gpt-image-2.6"));
}

/// Grok Imagine Video 1.5 Lite (#87) is hidden from Codex clients like the other xAI
/// video models. Go v8.0.67 added the model without hiding it (docs/DIFFERENCES-FROM-GO.md).
#[test]
fn grok_video_lite_is_a_hidden_video_model() {
    for id in [
        "grok-imagine-video",
        "grok-imagine-video-1.5",
        "grok-imagine-video-1.5-preview",
        "grok-imagine-video-1.5-lite",
    ] {
        assert!(image_or_video(id), "{id}");
        assert!(image_or_video(&format!("xai/{id}")), "xai/{id}");
    }
    assert!(!image_or_video("grok-imagine-video-2-lite"));
}

fn template(slug: &str, modalities: Value, extra: Value) -> Value {
    let mut entry = model();
    entry["slug"] = json!(slug);
    entry["display_name"] = json!(slug);
    entry["input_modalities"] = modalities;
    entry["supports_image_detail_original"] = json!(true);
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn build_with(catalog: &Value, ids: &[&str]) -> Vec<Value> {
    build_with_registry(catalog, ids, &CatalogRegistry)
}

fn build_with_registry(catalog: &Value, ids: &[&str], registry: &dyn Registry) -> Vec<Value> {
    build_with_audio(catalog, ids, registry, None)
}

fn build_with_audio(
    catalog: &Value,
    ids: &[&str],
    registry: &dyn Registry,
    audio: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Value> {
    let templates = parse_templates(&serde_json::to_vec(catalog).unwrap()).unwrap();
    let available = ids
        .iter()
        .map(|id| GoValue::from_json(&json!({"id": id})).into_object().unwrap())
        .collect::<Vec<_>>();
    let models = build_models(&templates, &available, registry, None, None, audio, false, "0.172.0").unwrap();
    let output = GoValue::Array(models.into_iter().map(GoValue::Object).collect());
    serde_json::from_slice(&output.marshal()).unwrap()
}

/// A model this proxy serves but the catalog has no template for is synthesized from
/// the `gpt-5.5` template. The remote catalog may mark that template `supported_in_api:
/// false` or hidden; an API-key Codex client would then drop every synthesized model
/// (openai/codex 44ccf394573c `ModelPreset::filter_by_auth`). Image and video IDs stay
/// hidden. Go CLIProxyAPI c39b20d4 (issue #8008) fixes the same gap.
#[test]
fn synthesized_entries_stay_listed_for_api_key_clients() {
    let catalog = json!({"models": [
        template("gpt-5.5", json!(["text", "image"]), json!({"supported_in_api": false, "visibility": "hide"})),
    ]});
    // `clip` is an operator alias of a video model.
    struct Aliased;
    impl Registry for Aliased {
        fn lookup(&self, id: &str, _: Option<&str>) -> Option<ModelFacts> {
            (id == "clip").then(|| ModelFacts {
                id: id.into(),
                kind: "xai".into(),
                metadata_model_id: "grok-imagine-video".into(),
                ..ModelFacts::default()
            })
        }
        fn providers(&self, _: &str) -> Vec<String> {
            vec!["xai".into()]
        }
        fn web_search(&self, _: &str) -> Option<bool> {
            Some(false)
        }
    }
    let models = build_with_registry(&catalog, &["gpt-5.5", "custom", "gpt-image-2", "clip"], &Aliased);
    let find = |slug: &str| models.iter().find(|m| m["slug"] == slug).unwrap();
    assert_eq!(find("clip")["visibility"], "hide");
    // The template's own model keeps its first-party flags.
    assert_eq!(find("gpt-5.5")["supported_in_api"], false);
    assert_eq!(find("gpt-5.5")["visibility"], "hide");
    assert_eq!(find("custom")["supported_in_api"], true);
    assert_eq!(find("custom")["visibility"], "list");
    assert_eq!(find("gpt-image-2")["visibility"], "hide");
}

/// Named templates advertise only text and image input, like registry modalities, unless
/// the model's routes have documented audio input: the client strips audio from history
/// only when the entry omits it (openai/codex 193a81d544 `strip_unsupported_media`). Go
/// CLIProxyAPI 5fec95cf (issue #8036) records a remote catalog that listed audio for
/// `gpt-6.2-sol`.
#[test]
fn named_templates_drop_unsupported_input_modalities() {
    let catalog = json!({"models": [
        template("gpt-5.5", json!(["text", "image"]), json!({})),
        template("audio-vision", json!(["text", "image", "audio"]), json!({})),
        template("audio-text", json!(["text", "audio"]), json!({})),
        template("audio-only", json!(["audio"]), json!({})),
        template("keeps-detail-off", json!(["text", "image"]), json!({"supports_image_detail_original": false})),
        template("no-input", json!([]), json!({})),
    ]});
    let models = build_with(
        &catalog,
        &[
            "audio-vision",
            "audio-text",
            "audio-only",
            "keeps-detail-off",
            "no-input",
        ],
    );
    let find = |slug: &str| models.iter().find(|m| m["slug"] == slug).unwrap();
    assert_eq!(find("audio-vision")["input_modalities"], json!(["text", "image"]));
    assert_eq!(find("audio-vision")["supports_image_detail_original"], true);
    assert_eq!(find("audio-text")["input_modalities"], json!(["text"]));
    assert!(find("audio-text").get("supports_image_detail_original").is_none());
    assert_eq!(find("audio-only")["input_modalities"], json!([]));
    assert!(find("audio-only").get("supports_image_detail_original").is_none());
    assert_eq!(find("no-input")["input_modalities"], json!([]));
    assert!(find("no-input").get("supports_image_detail_original").is_none());
    // Filtering does not turn on a flag the template left off.
    assert_eq!(find("keeps-detail-off")["supports_image_detail_original"], false);
}

/// A synthesized entry whose registry entry declares no input modalities keeps the
/// synthesis template's, narrowed the same way.
#[test]
fn synthesized_entries_drop_unsupported_template_modalities() {
    let catalog = json!({"models": [template("gpt-5.5", json!(["text", "image", "audio"]), json!({}))]});
    let models = build_with(&catalog, &["custom"]);
    assert_eq!(models[0]["slug"], "custom");
    assert_eq!(models[0]["input_modalities"], json!(["text", "image"]));
    assert_eq!(models[0]["supports_image_detail_original"], true);
}

/// A Codex-only registry whose entries list text, image and audio input, and whose
/// `alias` resolves to `gpt-6.3-astra`.
struct CodexRegistry;
impl Registry for CodexRegistry {
    fn lookup(&self, id: &str, _: Option<&str>) -> Option<ModelFacts> {
        let metadata = if id == "alias" { "gpt-6.3-astra" } else { id };
        Some(ModelFacts {
            id: id.into(),
            kind: "openai".into(),
            metadata_model_id: metadata.into(),
            input_modalities: vec!["text".into(), "image".into(), "audio".into()],
            ..ModelFacts::default()
        })
    }
    fn providers(&self, _: &str) -> Vec<String> {
        vec!["codex".into()]
    }
    fn web_search(&self, _: &str) -> Option<bool> {
        Some(true)
    }
}

/// #302: audio stays only where the caller's route check allows it, and only when the
/// source lists it: a template or operator catalog entry without audio is never widened.
#[test]
fn audio_is_kept_only_for_allowed_routes_that_declare_it() {
    let catalog = json!({"models": [
        template("gpt-5.5", json!(["text", "image", "audio"]), json!({})),
        template("gpt-6.3-astra", json!(["text", "image", "audio"]), json!({})),
        template("gpt-6.2-astra", json!(["text", "image"]), json!({})),
    ]});
    let ids = ["gpt-6.3-astra", "alias", "gpt-6.2-astra", "custom"];
    let allowed = |_: &str| true;
    let registry = CodexRegistry;
    let models = build_with_audio(&catalog, &ids, &registry, Some(&allowed));
    let find = |models: &[Value], slug: &str| models.iter().find(|m| m["slug"] == slug).unwrap().clone();
    assert_eq!(
        find(&models, "gpt-6.3-astra")["input_modalities"],
        json!(["text", "image", "audio"])
    );
    assert_eq!(
        find(&models, "alias")["input_modalities"],
        json!(["text", "image", "audio"])
    );
    // The template lists no audio, so none is added.
    assert_eq!(
        find(&models, "gpt-6.2-astra")["input_modalities"],
        json!(["text", "image"])
    );
    // `custom` is synthesized from the `gpt-5.5` template; its registry entry lists audio
    // and its route allows it.
    assert_eq!(
        find(&models, "custom")["input_modalities"],
        json!(["text", "image", "audio"])
    );

    // A route the caller does not allow, or no route check at all.
    let denied = |_: &str| false;
    for audio in [Some(&denied as &dyn Fn(&str) -> bool), None] {
        let models = build_with_audio(&catalog, &ids, &registry, audio);
        for slug in ids {
            assert_eq!(
                find(&models, slug)["input_modalities"],
                json!(["text", "image"]),
                "{slug}"
            );
        }
    }

    // An operator catalog whose Astra entry omits audio is honoured.
    let narrowed = json!({"models": [
        template("gpt-5.5", json!(["text", "image"]), json!({})),
        template("gpt-6.3-astra", json!(["text", "image"]), json!({})),
    ]});
    let models = build_with_audio(&narrowed, &["gpt-6.3-astra"], &CodexRegistry, Some(&allowed));
    assert_eq!(models[0]["input_modalities"], json!(["text", "image"]));
}

/// The synthesis template's own audio never reaches a synthesized entry whose registry
/// entry declares nothing, even on an allowed route.
#[test]
fn synthesis_template_audio_is_not_inherited_on_allowed_routes() {
    let catalog = json!({"models": [template("gpt-5.5", json!(["text", "image", "audio"]), json!({}))]});
    let allowed = |_: &str| true;
    let models = build_with_audio(&catalog, &["custom"], &CatalogRegistry, Some(&allowed));
    assert_eq!(models[0]["input_modalities"], json!(["text", "image"]));
}

/// The embedded client catalog carries the first-party GPT-6.3 Astra template with audio
/// input (openai/codex 219674a394, unchanged at f97d449bb661) and keeps every other
/// first-party model at text and image.
#[test]
fn embedded_catalog_lists_astra_audio_from_the_first_party_template() {
    let catalog: Value = serde_json::from_str(crate::protocol::codex_client::CLIENT_MODELS_JSON).unwrap();
    for model in catalog["models"].as_array().unwrap() {
        let want = if model["slug"] == "gpt-6.3-astra" {
            json!(["text", "image", "audio"])
        } else {
            json!(["text", "image"])
        };
        assert_eq!(model["input_modalities"], want, "{}", model["slug"]);
    }
}
