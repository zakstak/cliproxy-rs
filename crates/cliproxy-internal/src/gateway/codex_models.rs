//! `GET /v1/models?client_version=…`: the catalog official Codex clients load
//! (OpenAIAPIHandler.OpenAIModels with `client_version`, sdk/api/handlers/openai/
//! codex_client_models.go), built by `crate::protocol::codex_catalog` from the models this
//! proxy serves now.

use std::collections::BTreeMap;

use crate::catalog::ModelInfo;
use crate::config::Config;
use crate::protocol::codex_catalog::{self, ModelFacts};
use crate::protocol::json::GoValue;
use axum::response::Response;

use crate::gateway::respond;
use crate::runtime::Runtime;
use crate::runtime::registry::{Registry, Spec};

/// Providers whose Go executor implements `SupportsApplyPatch` (AI Studio and Gemini CLI
/// do not).
const APPLY_PATCH_PROVIDERS: [&str; 10] = [
    "codex",
    "claude",
    "gemini",
    "vertex",
    "antigravity",
    "openai-compatibility",
    "kimi",
    "meta",
    "devin",
    "xai",
];

fn flag(cfg: &Config, path: &[&str]) -> bool {
    path.iter()
        .try_fold(&cfg.document, |v, k| v.get(*k))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false)
}

/// The catalog response, written like Go's `WriteModelListResponse`.
pub fn response(rt: &Runtime, client_version: &str) -> Response {
    crate::gateway::model_updater::codex_client_catalog_wanted();
    let cfg = rt.config();
    let registry = rt.registry();
    let available: Vec<BTreeMap<String, GoValue>> = registry
        .available_with(|c, m| rt.suspension(c, m))
        .map(openai_map)
        .collect();
    let facts = Facts(&registry);
    let apply_patch = |model: &str| {
        let providers = registry.providers(model);
        !providers.is_empty()
            && providers
                .iter()
                .all(|p| rt.executors.supports(p) && APPLY_PATCH_PROVIDERS.contains(&p.as_str()))
    };
    let capability: Option<&dyn Fn(&str) -> bool> = if flag(&cfg, &["client", "codex", "enable-apply-patch"]) {
        Some(&apply_patch)
    } else {
        None
    };
    // Go `SupportsNativeToolSearchForModel`, consulted while upstream.claude.tool-search
    // is on: every enabled credential serving the model (else its unprefixed ID) is a
    // Claude credential with native tool search for its execution model.
    let native = flag(&cfg, &["upstream", "claude", "tool-search"]).then(|| {
        (
            rt.store().snapshot(),
            crate::runtime::registry::global_aliases(&cfg),
            crate::providers::claude::native_tool_search(&cfg),
        )
    });
    let native_search = |model: &str| {
        let Some((credentials, aliases, claude_native)) = &native else {
            return false;
        };
        let serving = |model: &str| -> Vec<&crate::credential::Credential> {
            credentials
                .iter()
                .filter(|c| !model.is_empty() && !c.disabled && registry.client_supports(&c.id, model))
                .map(|c| &**c)
                .collect()
        };
        let mut model = model.trim();
        let mut found = serving(model);
        if found.is_empty()
            && let Some((_, base)) = model.split_once('/')
        {
            model = base.trim();
            found = serving(model);
        }
        !found.is_empty()
            && found.iter().all(|c| {
                c.provider == "claude" && rt.executors.supports(&c.provider) && {
                    let (models, _) = crate::runtime::registry::execution_models(aliases, c, model);
                    let upstream = models.first().map(|m| m.trim()).filter(|m| !m.is_empty());
                    claude_native(c, upstream.unwrap_or(model))
                }
            })
    };
    let tool_search: Option<&dyn Fn(&str) -> bool> = if native.is_some() { Some(&native_search) } else { None };
    // Audio input is advertised only where every credential dispatch would admit for the
    // model is a Codex credential whose every upstream model has documented audio input
    // on its profile (`CodexExecutor::documents_audio_input`). Admission and upstream
    // models are dispatch's own (`gateway::dispatch` `route` and `run_routed`), so a
    // prefix, alias or mixed pool that reaches another model or profile keeps text and
    // image. `auto`, with or without a thinking suffix, never qualifies: dispatch
    // replaces it with whichever model is newest when the request arrives.
    let credentials = rt.store().snapshot();
    let aliases = crate::runtime::registry::global_aliases(&cfg);
    let audio_routes = |model: &str| {
        let model = model.trim();
        let providers = registry.providers(model);
        // Dispatch's own suffix split (`gateway::dispatch` `route`).
        let base = match model.rfind('(') {
            Some(i) if model.ends_with(')') => &model[..i],
            _ => model,
        };
        if providers.is_empty() || base == "auto" {
            return false;
        }
        let selection = crate::runtime::Selection {
            providers,
            model: model.to_owned(),
            ..crate::runtime::Selection::default()
        };
        let admit = crate::runtime::admission(&registry, &aliases, &selection, &rt.executors);
        let mut admitted = credentials
            .iter()
            .filter(|c| !c.disabled && admit(c).is_some())
            .peekable();
        admitted.peek().is_some()
            && admitted.all(|c| {
                let (upstream, _) = crate::runtime::registry::execution_models(&aliases, c, model);
                c.provider == "codex"
                    && !upstream.is_empty()
                    && upstream
                        .iter()
                        .all(|m| crate::providers::codex::CodexExecutor::documents_audio_input(c, m))
            })
    };
    let body = codex_catalog::build_response(
        &available,
        &facts,
        capability,
        tool_search,
        Some(&audio_routes),
        flag(&cfg, &["client", "codex", "optimize-multi-agent-v2"]),
        client_version,
    );
    respond::gin_json(
        200,
        String::from_utf8_lossy(&codex_catalog::marshal_compact(&body)).into_owned(),
    )
}

/// `convertModelToMap(model, "openai")`.
fn openai_map(m: &Spec) -> BTreeMap<String, GoValue> {
    let mut out = BTreeMap::new();
    let mut text = |k: &str, v: &str, always: bool| {
        if always || !v.is_empty() {
            out.insert(k.to_owned(), GoValue::String(v.to_owned()));
        }
    };
    text("id", &m.id, true);
    text("object", "model", true);
    text("owned_by", &m.owned_by, true);
    text("type", &m.kind, false);
    text("display_name", &m.display_name, false);
    text("version", &m.version, false);
    text("description", &m.description, false);
    for (key, value) in [
        ("created", m.created),
        ("context_length", m.context_length),
        ("max_context_length", m.max_context_length),
        ("max_completion_tokens", m.max_completion_tokens),
    ] {
        if value > 0 {
            out.insert(key.to_owned(), GoValue::Number(value.to_string()));
        }
    }
    if !m.supported_parameters.is_empty() {
        out.insert(
            "supported_parameters".to_owned(),
            GoValue::Array(
                m.supported_parameters
                    .iter()
                    .map(|p| GoValue::String(p.clone()))
                    .collect(),
            ),
        );
    }
    out
}

/// The models this runtime can serve, for the Codex client's `spawn_agent` tool.
pub(crate) fn spawn_agent_models(rt: &Runtime) -> String {
    use crate::protocol::codex_catalog::Registry as _;
    use crate::protocol::codex_client::{self, AvailableModel};

    let registry = rt.registry();
    let available = registry
        .available_with(|c, m| rt.suspension(c, m))
        .map(|spec| AvailableModel {
            id: spec.id.clone(),
            display_name: spec.display_name.clone(),
            description: spec.description.clone(),
        })
        .collect::<Vec<_>>();
    let facts = Facts(&registry);
    codex_client::spawn_agent_models(&available, &|id| {
        let info = facts.lookup(id, None)?;
        Some(codex_client::ModelFacts {
            description: info.description,
            thinking_levels: info.thinking.map(|t| [t.levels, t.modes].concat()).unwrap_or_default(),
        })
    })
}

struct Facts<'a>(&'a Registry);

fn from_spec(s: &Spec) -> ModelFacts {
    ModelFacts {
        id: s.id.clone(),
        kind: s.kind.clone(),
        owned_by: s.owned_by.clone(),
        display_name: s.display_name.clone(),
        description: s.description.clone(),
        context_length: s.context_length,
        metadata_model_id: s.metadata_model_id.clone(),
        thinking: s.thinking.clone(),
        explicit_thinking: s.explicit_thinking,
        input_modalities: s.supported_input_modalities.clone(),
        explicit_input_modalities: s.explicit_input_modalities,
    }
}

fn from_static(info: &ModelInfo) -> ModelFacts {
    let text = |k: &str| {
        info.raw
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    ModelFacts {
        id: info.id.clone(),
        kind: info.kind.clone(),
        owned_by: text("owned_by"),
        display_name: text("display_name"),
        description: text("description"),
        context_length: info
            .raw
            .get("context_length")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or_default(),
        thinking: info.thinking.clone(),
        input_modalities: info
            .raw
            .get("supportedInputModalities")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_owned)).collect())
            .unwrap_or_default(),
        ..ModelFacts::default()
    }
}

impl codex_catalog::Registry for Facts<'_> {
    /// Go `LookupModelInfo`: registered models, then the static catalog.
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelFacts> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        self.0
            .info(id, provider)
            .map(|s| from_spec(&s))
            .or_else(|| crate::catalog::pinned().lookup(id).map(from_static))
    }

    fn providers(&self, id: &str) -> Vec<String> {
        self.0.providers(id)
    }

    fn web_search(&self, id: &str) -> Option<bool> {
        self.0.responses_web_search(id)
    }
}
