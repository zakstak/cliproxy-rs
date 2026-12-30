//! Claude executor: Anthropic Messages and count_tokens with OAuth tokens or API keys.
//!
//! The request pipeline follows claude_executor_execute.go / _stream.go / _tokens.go
//! in order: client detection, session identity, translation, cloaking, diagnostics,
//! cache policy, betas, MCP aliases, credential identity, CCH signing, headers, and
//! the native transport. Responses restore aliases and record billing continuity.
//!
//! First-party Anthropic gets the native Claude Code transport (tls.rs); every other
//! origin gets Go's standard transport (proxy.rs), exactly as Go's fallback round
//! tripper does.
//!
//! Thinking (`crate::protocol::thinking`), signature sanitizing (`crate::protocol::signature`)
//! and request translation (`crate::translation::translate_request`) are the shared modules.
//!
//! Payload rules (`crate::protocol::payload`) are the last change to the body, as in Go
//! v8.0.35 (868e137): only beta extraction, CCH signing and read-only checks follow.
//!
//! Usage reports go through `ExecRequest::usage` with Go's reporter calls: the body
//! sent, the upstream body and lines, the TTFT marks, `Publish` on native Execute,
//! required usage on translated Execute and ExecuteStream (no `EnsurePublished`), and
//! tokenless failures where Go's `TrackFailure` or apply_patch hooks publish them. Go 6fecc6e has no Vertex delegation to
//! this executor: `claudeCCHUpstreamVertex` has no caller, so CCH signing stays
//! Anthropic-only.
//!
//! In Home mode, device profiles come from Home KV (`profile::resolve_required`) and
//! so do credential identities (`crate::providers::oauth`); request logs belong to the server.

mod alias;
pub(crate) mod betas;
mod cloak;
mod compaction;
mod detect;
mod headers;
mod identity;
#[cfg(test)]
pub(crate) mod kv_test;
mod profile;
mod replay;
mod session;
mod settings;
mod signals;
mod signing;
mod stream;
mod telemetry;
mod thread;
mod tool_search;
mod translation;

use crate::text::GoStr;
use std::sync::Arc;

use crate::config::Config;
use crate::credential::{Credential, MetadataPatch};
use crate::execution::{
    CaptureEvent, CaptureSink, ExecError, ExecRequest, ExecResponse, FailureScope, Operation, ResponseBody,
    UpstreamRequest,
};
use crate::format::Format;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;

use crate::protocol::rawjson;
use crate::providers::oauth::{self, OAuth};
use crate::providers::proxy::{GoClients, GoHeaders, Proxy, Route};
/// Retained Claude quota evidence for local cooldowns (cb70eacf).
pub use crate::providers::quota::{rejected_cooldown_signals, sanitize_cooldown_signals};
use crate::providers::tls::Transport;
use crate::providers::upstream::{Decoded, decode_upstream};
use crate::providers::{quota, tokens};
use settings::Settings;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// The message of the executor's own 404 for a thread continuation whose state is gone.
pub use thread::NOT_FOUND as THREAD_NOT_FOUND;
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Advertised in `CLIProxyAPI/<version>` when a caller-owned request has no User-Agent.
pub(crate) const PROXY_VERSION: &str = env!("CARGO_PKG_VERSION");

pub use crate::providers::proxy::Hooks;

/// The fields of a `"type": "claude"` credential this executor needs.
pub struct ClaudeView<'a> {
    pub access_token: &'a str,
    pub email: &'a str,
}

impl<'a> ClaudeView<'a> {
    pub fn new(credential: &'a Credential) -> Result<Self, ExecError> {
        let access_token = credential
            .attributes
            .get("api_key")
            .map(String::as_str)
            .filter(|t| !t.is_empty())
            .or_else(|| credential.str("access_token"))
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ExecError::local(401, FailureScope::Credential, "claude credential has no access_token"))?;
        Ok(Self {
            access_token,
            email: credential.str("email").unwrap_or_default(),
        })
    }
}

/// The first-party Anthropic transport.
enum Native {
    /// Production or TLS tests: native and OAuth profiles per effective proxy.
    Transport(Arc<Transport>),
    /// Unit tests against plain HTTP mocks.
    Fixed(wreq::Client),
}

pub struct ClaudeExecutor {
    native: Native,
    /// Go standard-transport clients for every other origin.
    go: Arc<GoClients>,
    base_url: String,
    oauth: OAuth,
    replay: Arc<replay::ReplayCache>,
    /// Passive quota snapshots per credential, for the management credential entry.
    quota: Arc<crate::providers::quota::Observations>,
    /// Tool aliases thread continuations restore (thread.rs).
    thread_aliases: Arc<thread::Aliases>,
}

impl ClaudeExecutor {
    /// Production executor: native wire profile with the process-global transport.
    pub fn new(base_url: impl Into<String>) -> wreq::Result<Self> {
        Ok(Self::with_transport(
            Arc::new(Transport::new(Hooks::default())),
            Hooks::default(),
            base_url,
        ))
    }

    /// The production profile with test trust roots and dial overrides (TLS tests).
    /// OAuth refresh uses the same transport, so it cannot escape the hooks.
    pub fn with_hooks(hooks: Hooks, base_url: impl Into<String>) -> Self {
        Self::with_transport(Arc::new(Transport::new(hooks.clone())), hooks, base_url)
    }

    fn with_transport(transport: Arc<Transport>, hooks: Hooks, base_url: impl Into<String>) -> Self {
        Self {
            oauth: OAuth::with_transport(transport.clone()),
            replay: replay::shared(),
            quota: Arc::default(),
            thread_aliases: Arc::default(),
            native: Native::Transport(transport),
            go: Arc::new(GoClients::new(hooks).timed()),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// A caller-built client for every unproxied request (plain mocks). First-party
    /// requests keep the native header order on it, but not the native TLS profile.
    pub fn with_client(client: wreq::Client, base_url: impl Into<String>) -> Self {
        Self {
            oauth: OAuth::new(client.clone()),
            replay: replay::shared(),
            quota: Arc::default(),
            thread_aliases: Arc::default(),
            go: Arc::new(GoClients::with_default(client.clone())),
            native: Native::Fixed(client),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// The latest quota signals each Claude credential's responses carried (Go
    /// `QuotaState.ObserveResponseHeadersForProvider`).
    pub fn quota(&self) -> &crate::providers::quota::Observations {
        &self.quota
    }

    /// Overrides the OAuth service (local token/profile mocks).
    pub fn with_oauth(mut self, oauth: OAuth) -> Self {
        self.oauth = oauth;
        self
    }

    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        oauth::needs_prepare(credential, now)
    }

    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        self.oauth.prepare(credential, &Proxy::effective(credential, cfg)).await
    }

    fn native_client(&self, proxy: &Proxy, handshake: Option<std::time::Duration>) -> Result<wreq::Client, ExecError> {
        match &self.native {
            Native::Fixed(client) => Ok(client.clone()),
            Native::Transport(t) => t
                .clients(proxy, handshake)
                .map(|clients| clients.native.clone())
                .map_err(|_| ExecError::local(502, FailureScope::Transport, "upstream request failed")),
        }
    }

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        tracing::trace!(target: "cpa_latency", stage = "executor");
        // Go executorForAuth: an API-key credential runs with cfg.ForAPIKey(), which
        // zeroes the v8 OAuth-only provider settings.
        let scoped = if crate::catalog::dynamic::auth_kind(credential) == Some("apikey") {
            cfg.for_api_key()
        } else {
            std::borrow::Cow::Borrowed(cfg)
        };
        let cfg = &*scoped;
        // Go never checks for a token here: an empty key counts locally, or reaches the
        // upstream unauthenticated and gets its answer.
        let mut req = req;
        if req.operation == Operation::Generate {
            if let Err(e) = crate::providers::compaction_capsule::expand_request(&mut req, "claude") {
                // Go rejects the capsule before it creates the usage reporter.
                req.usage.discard();
                return Err(ExecError::local(400, FailureScope::Request, e));
            }
            if req.alt.as_deref() == Some("responses/compact")
                || crate::providers::compaction_capsule::has_trigger(&req.body)
                || crate::providers::compaction_capsule::has_trigger(&req.original_body)
            {
                return Box::pin(self.compact(credential, req, cfg)).await;
            }
        }
        // Both paths are boxed: a request future of about 10 KB inline in every caller's
        // state (the dispatch loop, Home, the WebSocket session) overflowed a 2 MiB
        // worker stack in debug builds once the summary turn added a second one.
        Box::pin(self.run(credential, req, cfg, false)).await
    }

    /// `executeClaudeCompaction` / `executeClaudeCompactionStream`: a non-stream Claude
    /// summary of the conversation, sealed into a compaction item.
    async fn compact(
        &self,
        credential: &Credential,
        mut req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let model = base_model(&req.model);
        let stream = req.stream;
        req.body = compaction::summary_payload(crate::providers::compaction_capsule::source_payload(
            &req.body,
            &req.original_body,
        ))
        .into();
        req.original_body = Bytes::new();
        req.alt = None;
        req.stream = false;
        req.source_format = Format::OpenAIResponse;
        req.response_format = Format::Claude;
        let answer = self.run(credential, req, cfg, true).await?;
        let ResponseBody::Buffered(payload) = answer.body else {
            return Err(crate::providers::compaction_capsule::statusless(
                "extract summary: no summary text found in upstream response",
            ));
        };
        let text = crate::providers::compaction_capsule::summary_text(&payload)
            .map_err(|e| crate::providers::compaction_capsule::statusless(format!("extract summary: {e}")))?;
        let sealed = crate::providers::compaction_capsule::seal(&text, &model)
            .map_err(|e| crate::providers::compaction_capsule::statusless(format!("seal compaction capsule: {e}")))?;
        let usage = compaction::Usage::of(&payload);
        let mut headers = answer.headers;
        if !stream {
            return Ok(ExecResponse {
                status: 200,
                headers,
                body: ResponseBody::Buffered(compaction::response(&model, &sealed, usage).into()),
                omitted: Default::default(),
            });
        }
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/event-stream"),
        );
        let chunks: Vec<Result<Bytes, ExecError>> = compaction::stream_chunks(&model, &sealed, usage)
            .into_iter()
            .map(|chunk| Ok(Bytes::from(chunk)))
            .collect();
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Stream(futures_util::stream::iter(chunks).boxed()),
            omitted: Default::default(),
        })
    }

    /// One Execute / ExecuteStream / CountTokens after compaction; `compaction_summary`
    /// marks the summary turn of [`Self::compact`].
    async fn run(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        compaction_summary: bool,
    ) -> Result<ExecResponse, ExecError> {
        if req.response_format != Format::Claude
            && crate::translation::pair(req.response_format, Format::Claude).is_none()
        {
            return Err(ExecError::local(
                501,
                FailureScope::Request,
                "Claude response translation pair is not registered",
            ));
        }
        let mut ctx = Ctx::new(self, credential, &req, cfg);
        ctx.compaction_summary = compaction_summary;
        match req.operation {
            Operation::Generate => self.generate(ctx, req).await,
            Operation::CountTokens => self.count_tokens(ctx, req).await,
        }
    }

    /// Execute / ExecuteStream around the compat thinking replay: restore before
    /// translation; `generate_with` clears applied replay the upstream rejected.
    async fn generate(&self, ctx: Ctx<'_>, mut req: ExecRequest) -> Result<ExecResponse, ExecError> {
        ctx.tool_search_fallback(&mut req);
        let attr = |k: &str| ctx.credential.attributes.get(k).map(String::as_str).unwrap_or_default();
        let gate = replay::Gate {
            credential: ctx.credential,
            api_key: &ctx.api_key,
            base_url: attr("base_url"),
            base_model: &ctx.base_model,
            is_compat: ctx.is_compat,
            oauth_token: ctx.oauth_token,
        };
        let scope = replay::prepare(&self.replay, &gate, &mut req).await;
        let result = self.generate_with(ctx, req, scope.as_ref()).await;
        match (result, scope) {
            // wrapClaudeThinkingReplayStream wraps the stream ExecuteStream returns,
            // after translation; the response waits for the cache writes it caused.
            (Ok(mut response), Some(scope)) => {
                let writes = scope.writes.clone();
                match response.body {
                    ResponseBody::Stream(events) => {
                        response.body = ResponseBody::Stream(writes.gate(scope.wrap(events)));
                    }
                    body => {
                        response.body = body;
                        writes.settle().await;
                    }
                }
                Ok(response)
            }
            (Err(error), Some(scope)) => {
                scope.writes.settle().await;
                Err(error)
            }
            (result, None) => result,
        }
    }

    async fn generate_with(
        &self,
        ctx: Ctx<'_>,
        req: ExecRequest,
        replay: Option<&replay::Scope>,
    ) -> Result<ExecResponse, ExecError> {
        let upstream_stream = req.stream || req.response_format != Format::Claude;
        let tool_search = ctx.tool_search();
        let system_turns = ctx.system_turns(&req, false);
        let translated = translation::request(
            &req,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            tool_search,
            system_turns,
        )?;
        let original_translated = translation::original(
            &req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
            system_turns,
        )?;
        tracing::trace!(target: "cpa_latency", stage = "translated");
        let mut prepared = ctx
            .prepare_messages(&req, &translated, &original_translated, upstream_stream)
            .await?;
        drop(original_translated);
        // Only a translated client needs the translation again, for its response; a
        // Claude client's copy would otherwise wait out the upload and the upstream's
        // time to first byte.
        let translated = if req.response_format == Format::Claude {
            drop(translated);
            Bytes::new()
        } else {
            translated
        };
        // reporter.SetTranslatedReasoningEffort on the body sent upstream, and the
        // service tier it carries after payload rules (#178).
        if req.usage.enabled() {
            req.usage.request(Format::Claude, prepared.body.as_bytes());
            req.usage.request_sent(prepared.body.as_bytes());
        }
        if req.usage.wants_claude_cache()
            && let Some(telemetry) = telemetry::collect(&ctx, &req, &prepared)
        {
            req.usage.claude_cache(telemetry);
        }
        let response = self
            .send(&ctx, &mut prepared, "/v1/messages", Some(&req.usage), req.capture())
            .await;
        let response = response.inspect_err(|error| {
            // shouldClearKimiThinkingReplayAfterError (Go's name): an upstream rejection of applied replay.
            if let Some(scope) = replay.filter(|s| s.applied)
                && replay::upstream_rejects(error)
            {
                scope.clear();
            }
        })?;
        let reverse = prepared.reverse.clone();
        let completion = ctx.completion(&mut prepared);
        let request_id = header_value(&response.headers, "request-id");
        let fast = ctx.first_party && prepared.fast;
        let wrap = |e| fast_request_error(fast, e);
        let body = match response.body {
            ResponseBody::Stream(raw) if upstream_stream && req.stream && req.operation == Operation::Generate => {
                let done: stream::OnComplete = Box::new(move |message_id| {
                    completion.complete(&message_id, &request_id);
                });
                // ExecuteStream publishes through its stream buffer only (no
                // EnsurePublished): a stream that never carried usage records nothing.
                req.usage.usage_required();
                let (usage, capture) = (req.usage.clone(), req.capture().clone());
                let relayed = if req.response_format == Format::Claude {
                    stream::relay(raw, reverse, done, usage, capture)
                } else {
                    stream::relay_translated(raw, reverse, done, usage, capture)
                };
                ResponseBody::Stream(relayed.map(move |r| r.map_err(|e| fast_request_error(fast, e))).boxed())
            }
            ResponseBody::Stream(raw) => {
                let capture = req.capture();
                let data = collect(raw).await.map_err(|e| {
                    capture_error(capture, &e);
                    wrap(e)
                })?;
                capture.record(CaptureEvent::ResponseChunk(&data));
                if upstream_stream {
                    // Translated Execute publishes with streamUsage.Publish only: no usage
                    // seen, no record. A restore failure below keeps the usage seen so far
                    // (streamUsage.PublishFailure), which the server does for Claude.
                    req.usage.usage_required();
                    stream::validate_buffered(&data).map_err(|e| {
                        capture_error(capture, &e);
                        wrap(e)
                    })?;
                    let id = stream::buffered_message_id(&data);
                    if !id.is_empty() {
                        completion.complete(&id, &request_id);
                    }
                    let mut out = Vec::with_capacity(data.len());
                    for (i, line) in data.split(|b| *b == b'\n').enumerate() {
                        if i > 0 {
                            out.push(b'\n');
                        }
                        // ObserveResponseModel and ObserveClaudeStream, before restore.
                        req.usage.response_line(Format::Claude, line);
                        out.extend(stream::restore_line(line, &reverse).map_err(|m| {
                            let error =
                                plain_error(format!("restore Claude OAuth tool name from streaming response: {m}"));
                            capture_error(capture, &error);
                            wrap(error)
                        })?);
                    }
                    if let Some(scope) = replay {
                        scope.store_response(&out);
                    }
                    ResponseBody::Buffered(Bytes::from(out))
                } else {
                    // ObserveResponseModel and ParseClaudeUsage of the upstream body.
                    req.usage.response_body(Format::Claude, &data);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let id = rawjson::string(&text, "id").trim().to_owned();
                    completion.complete(&id, &request_id);
                    // A failed restore returns before ParseClaudeUsage: Go's deferred
                    // TrackFailure publishes no tokens. The error is plain (wrapped for a
                    // fast request with the 2xx status), so Go records no status.
                    let restored = alias::restore_response(&text, &reverse).map_err(|m| {
                        let message = format!("restore Claude OAuth tool name from response: {m}");
                        req.usage.publish_failure(0, &message);
                        capture.record(CaptureEvent::ResponseError(&message));
                        wrap(plain_error(message))
                    })?;
                    if let Some(scope) = replay {
                        scope.store_response(restored.as_bytes());
                    }
                    // reporter.Publish(ParseClaudeUsage(data)): native Execute always
                    // publishes, with whatever usage the body carried.
                    req.usage.publish();
                    ResponseBody::Buffered(Bytes::from(restored))
                }
            }
            ResponseBody::Buffered(_) => unreachable!("send returns raw streams"),
        };
        let response = ExecResponse {
            status: response.status,
            headers: response.headers,
            body,
            omitted: Default::default(),
        };
        if req.response_format == Format::Claude {
            return Ok(response);
        }
        // Translated clients: framed events through the registered stream translator.
        let response = match response.body {
            ResponseBody::Buffered(_) => response,
            ResponseBody::Stream(events) => ExecResponse {
                body: ResponseBody::Stream(events),
                ..response
            },
        };
        translation::response(req, translated, response, tool_search).await
    }

    async fn count_tokens(&self, ctx: Ctx<'_>, mut req: ExecRequest) -> Result<ExecResponse, ExecError> {
        ctx.tool_search_fallback(&mut req);
        let local = ctx.api_key.trim().is_empty() || !ctx.first_party;
        // A local count sends nothing upstream, so it keeps the top-level system shape.
        let system_turns = !local && ctx.system_turns(&req, true);
        let translated = translation::request(
            &req,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
            system_turns,
        )?;
        // sdktranslator.TranslateTokenCount(to=claude, responseFormat, count, raw).
        let render = |raw: &[u8]| {
            let count = rawjson::get(&String::from_utf8_lossy(raw), "input_tokens").i64();
            Bytes::from(crate::translation::translate_token_count(
                req.response_format,
                Format::Claude,
                count,
                raw,
            ))
        };
        let original = translation::count_original(
            &req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
            system_turns,
        )?;
        if local {
            let mut body = ctx.apply_thinking(&req, String::from_utf8_lossy(&translated).into_owned())?;
            if ctx.rebuild_mid_system() {
                body = rebuild_mid_system(&body);
            }
            let body = sanitize_for_upstream(body, &ctx.base_model, ctx.is_compat);
            let body = cloak::strip_prompt_cache_options(ctx.count_rules(&req, body, &original));
            return Ok(ExecResponse {
                status: 200,
                headers: Default::default(),
                body: ResponseBody::Buffered(render(&tokens::count(
                    body.as_bytes(),
                    tokens::Origin::of(ctx.first_party),
                )?)),
                omitted: Default::default(),
            });
        }
        let mut prepared = ctx.prepare_count(&req, &translated, &original).await?;
        let capture = req.capture();
        let response = self
            .send(&ctx, &mut prepared, "/v1/messages/count_tokens", None, capture)
            .await?;
        let body = match response.body {
            ResponseBody::Stream(raw) => collect(raw).await.inspect_err(|e| capture_error(capture, e))?,
            ResponseBody::Buffered(b) => b,
        };
        capture.record(CaptureEvent::ResponseChunk(&body));
        Ok(ExecResponse {
            status: response.status,
            headers: response.headers,
            body: ResponseBody::Buffered(render(&body)),
            omitted: Default::default(),
        })
    }

    /// Sends one Messages or count_tokens request. `usage` receives Go's TTFT marks
    /// (`TrackHTTPClient`): the round trip starts, then the first raw body byte arrives,
    /// before decoding and for any status.
    // ponytail: Go's http.Client drains up to 2 KiB of a redirect response's body
    // through the tracked transport, so a redirect with a body marks the first byte at
    // that hop; this marks it on the final response only.
    async fn send(
        &self,
        ctx: &Ctx<'_>,
        prepared: &mut Prepared,
        path: &str,
        usage: Option<&crate::execution::UsageSink>,
        capture: &CaptureSink,
    ) -> Result<RawResponse, ExecError> {
        let usage = usage.filter(|u| u.enabled());
        let url = format!("{}{path}?beta=true", ctx.base_url);
        let fast = ctx.first_party && prepared.fast;
        // The body moves into the request; nothing reads it after the send.
        let body = Bytes::from(std::mem::take(&mut prepared.body));
        let prepared = &*prepared;
        let mut headers = GoHeaders::new();
        for (name, value) in &prepared.headers {
            headers.add_raw(name, value.as_str());
        }
        // Go's fallbackRoundTripper, per hop: the native Claude Code transport and
        // ordered writer for Anthropic, http.DefaultTransport (or the proxy transport)
        // for every other origin, behind one redirect-following http.Client.
        let route = |hop: &url::Url| {
            Ok(if tokens::first_party(hop.as_str()) {
                Route {
                    client: self.native_client(&ctx.proxy, ctx.handshake)?,
                    order: Some(prepared.order.clone()),
                }
            } else {
                Route {
                    client: self.go.get(&ctx.proxy),
                    order: None,
                }
            })
        };
        // helps.RecordAPIRequest: the header map the executor built (Go spelling, the
        // transport's own headers excluded), unmasked; every physical send. The log may
        // keep the body for the whole exchange, so it gets the body being sent rather
        // than a copy.
        if capture.enabled() {
            let (auth_type, auth_value) = crate::catalog::dynamic::account_info(ctx.credential);
            capture.record_request(
                UpstreamRequest {
                    url: &url,
                    method: "POST",
                    headers: &prepared.headers,
                    body: &body,
                    provider: "claude",
                    auth_id: &ctx.credential.id,
                    auth_label: &ctx.credential.label,
                    auth_type,
                    auth_value: &auth_value,
                },
                &body,
            );
        }
        if let Some(usage) = usage {
            usage.round_trip_started();
        }
        tracing::trace!(target: "cpa_latency", stage = "prepared");
        let mut upstream = crate::providers::proxy::send_routed(&route, &url, headers, body, None, usage)
            .await
            .map_err(|e| {
                capture_error(capture, &e);
                fast_request_error(fast, e)
            })?;
        if capture.enabled() {
            capture.record(CaptureEvent::ResponseMetadata(
                upstream.status,
                &go_headers(&upstream.headers),
            ));
        }
        if let Some(usage) = usage.cloned() {
            let mut marked = false;
            upstream.body = upstream
                .body
                .inspect(move |chunk| {
                    if !marked && chunk.as_ref().is_ok_and(|c| !c.is_empty()) {
                        marked = true;
                        usage.first_byte();
                    }
                })
                .boxed();
        }
        // MarkResult observes the headers of every upstream answer to a Messages request
        // from a Claude credential, whatever its status or body (Go records them before
        // reading the body); count_tokens results skip observation in Go's conductor.
        // ponytail: Go keys the model state by the conductor's state model; the executor
        // sees the upstream base model, as Codex's observation does.
        if path == "/v1/messages" && ctx.credential.provider.trim().eq_ignore_ascii_case("claude") {
            self.quota
                .observe_model(&ctx.credential.id, &ctx.base_model, &upstream.headers);
        }
        finish(
            decode_upstream(upstream).await,
            fast,
            ctx.settings.model_level_cooling,
            capture,
        )
        .await
    }
}

/// `httpResp.Header.Clone()` for request logs: Go's canonical names, every value.
fn go_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                crate::providers::proxy::canonical_header(name.as_str()),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// `helps.RecordAPIResponseError` with the error's text.
fn capture_error(capture: &CaptureSink, error: &ExecError) {
    if capture.enabled() {
        capture.record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
    }
}

/// The response half of Go's Execute, ExecuteStream and countTokensUpstream: the
/// decoded 2xx body, or the error Go builds from a non-2xx answer. An undecodable or
/// unreadable error body keeps the upstream status and says why.
/// Request logs record a decode failure, an unreadable error body, and the error body
/// itself, at Go's sites.
async fn finish(
    decoded: Decoded,
    fast: bool,
    model_level_cooling: bool,
    capture: &CaptureSink,
) -> Result<RawResponse, ExecError> {
    let Decoded { status, headers, body } = decoded;
    if (200..300).contains(&status) {
        let body = body.map_err(|m| {
            capture.record(CaptureEvent::ResponseError(&m));
            fast_request_error(fast, plain_error(m))
        })?;
        return Ok(RawResponse {
            status,
            headers,
            body: ResponseBody::Stream(body),
        });
    }
    let data = match body {
        Err(m) => {
            capture.record(CaptureEvent::ResponseError(&m));
            let message = format!("failed to decode error response body: {m}");
            let error = upstream_error(status, headers, Bytes::from(message), false, model_level_cooling);
            return Err(fast_request_error(fast, error));
        }
        Ok(mut body) => {
            // ponytail: Go reads error bodies without a bound; 16 MiB covers any real
            // provider error without letting a hostile upstream exhaust a small VPS.
            let mut data = BytesMut::new();
            loop {
                match body.next().await {
                    Some(Ok(chunk)) if data.len() < crate::providers::proxy::MAX_ERROR_BODY => {
                        data.extend_from_slice(&chunk)
                    }
                    Some(Ok(_)) | None => break data.freeze(),
                    Some(Err(e)) => {
                        let reason = if e.scope == FailureScope::Transport {
                            "unexpected EOF".into()
                        } else {
                            String::from_utf8_lossy(&e.body).into_owned()
                        };
                        capture.record(CaptureEvent::ResponseError(&reason));
                        break Bytes::from(format!("failed to read error response body: {reason}"));
                    }
                }
            }
        }
    };
    capture.record(CaptureEvent::ResponseChunk(&data));
    Err(upstream_error(status, headers, data, fast, model_level_cooling))
}

/// What a completed Messages response records: billing continuity
/// (`commitClaudeContinuity`) and, for a thread turn, the tool aliases a continuation
/// of it will need (`rememberClaudeOAuthToolAliases`).
struct Completion {
    continuity: session::Continuity,
    thread: Option<(thread::Thread, Arc<alias::Reverse>, Arc<thread::Aliases>)>,
}

impl Completion {
    fn complete(&self, message_id: &str, request_id: &str) {
        let c = &self.continuity;
        session::commit(&c.key, c.sequence, message_id, request_id, &c.prompt_id);
        if let Some((thread, aliases, store)) = &self.thread {
            store.remember(thread, aliases, message_id);
        }
    }
}

struct RawResponse {
    status: u16,
    headers: http::HeaderMap,
    body: ResponseBody,
}

fn header_value(headers: &http::HeaderMap, name: &str) -> String {
    detect::header(headers, name).to_owned()
}

async fn collect(mut raw: crate::execution::ExecStream) -> Result<Bytes, ExecError> {
    let mut out = BytesMut::new();
    while let Some(chunk) = raw.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out.freeze())
}

/// A non-2xx upstream answer. `headers` are already decoded (no Content-Encoding or
/// Content-Length). Fast requests to Anthropic answer the client as sent
/// (`newClaudeFastDirectResponseError`); everything else is classified
/// (`classifyClaudeUpstreamErrorWithCooling`).
fn upstream_error(
    status: u16,
    headers: http::HeaderMap,
    body: Bytes,
    fast: bool,
    model_level_cooling: bool,
) -> ExecError {
    if fast {
        // Only a genuine shared-window 429 leaves the request's scope.
        let rate_limited = status == 429;
        return ExecError {
            status,
            scope: if rate_limited && quota::shared_rejection(&headers) {
                FailureScope::Credential
            } else {
                FailureScope::Request
            },
            retry_after: rate_limited
                .then(|| quota::rate_limit_reset_for_error(&headers, &body))
                .flatten(),
            headers: Box::new(headers),
            body,
            direct: true,
            delivered_status: None,
            delivery: crate::execution::Delivery::Classified,
            addon: None,
            diagnostic: None,
            sourced: None,
            renewal_rejection: None,
        };
    }
    let error = ExecError {
        status,
        scope: crate::providers::upstream::scope_for(status),
        retry_after: None,
        headers: Box::new(headers),
        body: if body.is_empty() {
            Bytes::from(format!("status {status}"))
        } else {
            body
        },
        direct: false,
        delivered_status: None,
        delivery: crate::execution::Delivery::Classified,
        addon: None,
        diagnostic: None,
        sourced: None,
        renewal_rejection: None,
    };
    quota::classify(error, model_level_cooling)
}

/// A Go error with no status or scope (`fmt.Errorf`): the handler answers 500, and the
/// conductor neither cools the credential nor treats the request as unservable.
pub(crate) fn plain_error(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Transport, message)
}

/// `wrapClaudeFastRequestError`: any other failure of a fast request stops at the
/// caller instead of failing over. Only a cause that is explicitly credential-scoped
/// (a classified shared-window 429) keeps that scope; status-derived scope does not.
fn fast_request_error(fast: bool, mut error: ExecError) -> ExecError {
    if fast {
        let shared_window =
            error.scope == FailureScope::Credential && error.status == 429 && quota::shared_rejection(&error.headers);
        if !shared_window {
            error.scope = FailureScope::Request;
        }
    }
    error
}

/// Request facts shared by every stage.
struct Ctx<'a> {
    credential: &'a Credential,
    settings: Settings,
    api_key: String,
    base_url: String,
    first_party: bool,
    proxy: Proxy,
    /// `requests.tls-handshake-timeout-seconds` for the native transport.
    handshake: Option<std::time::Duration>,
    base_model: String,
    /// The summary turn of a Responses compaction (`claudeCompactionSummaryFromContext`).
    compaction_summary: bool,
    /// Normalized execution-session ID (websocket executions), or empty.
    execution: String,
    /// `cliproxyauth.ResolvedModelInfo`: the capabilities dispatch bound to this attempt.
    resolved: Option<crate::protocol::thinking::ModelCaps>,
    /// `helps.APIKeyModelIsCompat`.
    is_compat: bool,
    /// The Codex client rewrite settings of this config snapshot (Go `e.cfg`).
    codex: crate::protocol::codex_client::Settings,
    /// `requests.payload` rules of this config snapshot (parsed once per snapshot).
    payload_rules: std::sync::Arc<crate::protocol::payload::Rules>,
    /// Real Claude OAuth token (`sk-ant-oat`).
    oauth_token: bool,
    /// `fp.ProfileClaudeCodeCLI`: OAuth token or `fingerprint-profile: claude-code-cli`.
    cli_profile: bool,
    /// Bearer vs x-api-key on first-party (`claudeCredentialUsesOAuth`).
    bearer: bool,
    /// Local date for the currentDate reminder, unless the session pinned one.
    // ponytail: only UTC and the process zone are resolvable without a tz database;
    // other IANA names fall back to local time, as Go does for unknown zones.
    today: String,
    /// The thread continuation aliases of the executor serving the request.
    thread_aliases: Arc<thread::Aliases>,
}

struct Prepared {
    body: String,
    headers: Vec<(String, String)>,
    order: Vec<String>,
    /// The tool aliases of the request, shared with the response relay and, for a
    /// thread turn, with the thread alias store.
    reverse: Arc<alias::Reverse>,
    continuity: session::Continuity,
    /// Set for a thread turn whose aliases its continuation may need.
    thread: Option<thread::Thread>,
    fast: bool,
}

/// `config.NormalizeClaudeFingerprintProfile`: unknown values are the default ("").
fn normalize_fingerprint_profile(raw: &str) -> &'static str {
    match raw.trim().go_lower().as_str() {
        "claude-code-cli" | "oauth-cli" => "claude-code-cli",
        _ => "",
    }
}

/// The executor keeps bodies as text; shared byte APIs never split UTF-8 they were given.
/// `String::from_utf8_lossy` with the fast validator first: request bodies are
/// almost always valid UTF-8, and the lossy decoder's own check is several times slower.
fn utf8(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), std::borrow::Cow::Borrowed)
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `helps.SetStringIfDifferent`.
fn set_string_if_different(body: String, path: &str, value: &str) -> String {
    let current = rawjson::get(&body, path);
    if current.kind() == rawjson::Kind::String && current.str() == value {
        return body;
    }
    rawjson::set_str(&body, path, value)
}

/// `upstream.claude.tool-search` (Go `ClientToolSearchEnabled`), for translations outside
/// this executor that Go reads it in.
pub fn tool_search_enabled(cfg: &Config) -> bool {
    Settings::from_config(cfg).tool_search
}

/// `ClaudeExecutor.SupportsNativeToolSearch` under `cfg` (the Codex catalog's
/// per-credential check): whether a credential takes Codex tool_search natively for an
/// upstream model.
pub fn native_tool_search(cfg: &Config) -> impl Fn(&Credential, &str) -> bool + use<> {
    let settings = Settings::from_config(cfg);
    move |credential, upstream_model| supports_native_tool_search(&settings, credential, upstream_model)
}

/// `supportsNativeToolSearch`: Anthropic's origin (or no base URL), else a key or
/// credential trusted with `native-tool-search`, for a model that has tool search, while
/// `upstream.claude.tool-search` is on.
fn supports_native_tool_search(settings: &Settings, credential: &Credential, upstream_model: &str) -> bool {
    if !settings.tool_search || tool_search::model_lacks(upstream_model) {
        return false;
    }
    let attr = |k: &str| credential.attributes.get(k).map(String::as_str).unwrap_or_default();
    let base = attr("base_url").trim();
    if base.is_empty() || tokens::first_party(base) || attr("native_tool_search").trim().go_eq_fold("true") {
        return true;
    }
    // claudeCreds: the configured key, else the OAuth access token.
    let api_key = match attr("api_key") {
        "" => credential.str("access_token").unwrap_or_default(),
        key => key,
    };
    settings
        .key_for(api_key, attr("base_url"))
        .is_some_and(|k| k.native_tool_search)
}

/// `thinking.ParseSuffix`: `model(level)` → `model`.
fn base_model(model: &str) -> String {
    crate::protocol::thinking::parse_suffix(model).model_name
}

/// `sanitizeClaudeMessagesForClaudeUpstreamWithDebug`: Claude-family targets (and
/// compat models, which keep empty thinking blocks) go through the shared Messages
/// signature sanitizer; then empty web_search domain lists are removed.
fn sanitize_for_upstream(mut body: String, base_model: &str, preserve_empty_thinking: bool) -> String {
    use crate::protocol::signature::{
        Provider, provider_from_model_name, sanitize_claude_messages_for_claude_upstream,
    };
    if (provider_from_model_name(base_model) == Provider::Claude || preserve_empty_thinking)
        && let Some(sanitized) =
            sanitize_claude_messages_for_claude_upstream(body.as_bytes(), base_model, preserve_empty_thinking).0
    {
        body = text(sanitized);
    }
    // sanitizeClaudeWebSearchDomains: one pass over the tools, then the deletes.
    let mut empty = Vec::new();
    for (t, tool) in rawjson::get(&body, "tools").items().iter().enumerate() {
        if !tool.get("type").str().starts_with("web_search_") {
            continue;
        }
        for field in ["allowed_domains", "blocked_domains"] {
            let v = tool.get(field);
            if v.kind() == rawjson::Kind::Array && v.array().is_empty() {
                empty.push(format!("tools.{t}.{field}"));
            }
        }
    }
    for path in empty {
        body = rawjson::delete(&body, &path);
    }
    body
}

/// Anthropic refuses zero-length text blocks (Go ffbb016c), so they leave the messages,
/// with any marker they carry (an empty block cannot be cached), and so does an assistant
/// turn that held nothing else. Any other turn of only empty text stays as sent: without
/// its blocks Anthropic refuses it too.
///
/// Runs with [`sanitize_for_upstream`] before cloaking, which places system turns after
/// the leading user turns: a turn dropped later could leave one between two user turns,
/// which Anthropic refuses.
fn drop_empty_text(body: String) -> String {
    if !body.contains(r#""""#) || !rawjson::valid(&body) {
        return body;
    }
    let Some(cuts) = empty_text_cuts(&body) else {
        return body;
    };
    let mut out = String::with_capacity(body.len());
    let mut at = 0;
    for cut in cuts {
        out.push_str(&body[at..cut.start]);
        at = cut.end;
    }
    out.push_str(&body[at..]);
    out
}

/// The byte ranges [`drop_empty_text`] removes, in order. `None` leaves the body alone.
fn empty_text_cuts(body: &str) -> Option<Vec<std::ops::Range<usize>>> {
    // Each dropped item goes with one separator: the one before it, or the one after it
    // while no earlier item is kept.
    let cut = |items: &[rawjson::Value], dropped: &[bool], cuts: &mut Vec<_>| {
        let mut kept_end = None;
        for (i, item) in items.iter().enumerate() {
            let start = rawjson::offset(body, item)?;
            let end = start + item.json().len();
            if !dropped[i] {
                kept_end = Some(end);
            } else if let Some(previous) = kept_end {
                cuts.push(previous..end);
                kept_end = Some(end);
            } else {
                let next = items.get(i + 1).map_or(Some(end), |next| rawjson::offset(body, next))?;
                cuts.push(start..next);
            }
        }
        Some(())
    };
    let messages = rawjson::get(body, "messages").items();
    let mut turns = Vec::with_capacity(messages.len());
    let mut cuts = Vec::new();
    for message in &messages {
        let blocks = message.get("content").items();
        let empty: Vec<bool> = blocks
            .iter()
            .map(|b| b.get("type").str() == "text" && b.get("text").json() == r#""""#)
            .collect();
        let all = !empty.is_empty() && empty.iter().all(|e| *e);
        if !all {
            cut(&blocks, &empty, &mut cuts)?;
        }
        turns.push(all && message.get("role").str() == "assistant");
    }
    cut(&messages, &turns, &mut cuts)?;
    cuts.sort_by_key(|cut| cut.start);
    Some(cuts)
}

/// `extractAndRemoveBetas`.
fn extract_betas(body: String) -> (Vec<String>, String) {
    let v = rawjson::get(&body, "betas");
    if !v.exists() {
        return (Vec::new(), body);
    }
    let betas = if v.kind() == rawjson::Kind::Array {
        v.array()
            .iter()
            .map(|b| b.str().trim().to_owned())
            .filter(|b| !b.is_empty())
            .collect()
    } else {
        Some(v.str().trim().to_owned())
            .filter(|b| !b.is_empty())
            .into_iter()
            .collect()
    };
    (betas, rawjson::delete(&body, "betas"))
}

impl<'a> Ctx<'a> {
    fn new(exec: &ClaudeExecutor, credential: &'a Credential, req: &ExecRequest, cfg: &Config) -> Self {
        let settings = Settings::from_config(cfg);
        let attr = |k: &str| credential.attributes.get(k).map(String::as_str).unwrap_or_default();
        let api_key = if attr("api_key").is_empty() {
            credential.str("access_token").unwrap_or_default().to_owned()
        } else {
            attr("api_key").to_owned()
        };
        let base_url = if attr("base_url").is_empty() {
            exec.base_url.clone()
        } else {
            attr("base_url").trim_end_matches('/').to_owned()
        };
        let oauth_token = api_key.contains("sk-ant-oat");
        // claudeFingerprintProfileFromConfig: the credential's own value, else the key's.
        let own = Some(attr("fingerprint_profile"))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ["fingerprint_profile", "fingerprint-profile"]
                    .iter()
                    .filter_map(|k| credential.str(k))
                    .find(|s| !s.trim().is_empty())
            })
            .map(normalize_fingerprint_profile)
            .unwrap_or_default();
        let profile = if own.is_empty() {
            settings
                .key_for(&api_key, attr("base_url"))
                .map(|k| normalize_fingerprint_profile(&k.fingerprint_profile))
                .unwrap_or_default()
        } else {
            own
        };
        let api_key_kind = attr("auth_kind") == "apikey";
        let bearer = oauth_token || (!api_key_kind && attr("api_key").trim().is_empty());
        let base = base_model(&req.model);
        // Go `cliproxyauth.ResolvedModelInfo(req)`, bound by dispatch per attempt.
        let resolved = req
            .resolved_model
            .as_ref()
            .map(|r| crate::protocol::thinking::ModelCaps::from(&r.info));
        Self {
            credential,
            first_party: tokens::first_party(&base_url),
            proxy: Proxy::effective(credential, cfg),
            handshake: crate::providers::tls::handshake_timeout(cfg),
            compaction_summary: false,
            execution: session::normalize(req.execution_session.as_deref().unwrap_or_default()),
            is_compat: req.resolved_model.as_ref().is_some_and(|r| r.is_compat()),
            codex: crate::protocol::codex_client::Settings::from_config(cfg),
            payload_rules: crate::protocol::payload::Rules::of(cfg),
            resolved,
            base_model: base,
            cli_profile: oauth_token || profile == "claude-code-cli",
            oauth_token,
            bearer,
            settings,
            api_key,
            base_url,
            today: String::new(),
            thread_aliases: exec.thread_aliases.clone(),
        }
        .with_today(credential, chrono::Utc::now())
    }

    /// What a completed response of `prepared` records.
    fn completion(&self, prepared: &mut Prepared) -> Completion {
        Completion {
            continuity: prepared.continuity.clone(),
            thread: prepared
                .thread
                .take()
                .map(|thread| (thread, prepared.reverse.clone(), self.thread_aliases.clone())),
        }
    }

    /// `claudeCodeTimezone`: credential `timezone`, then header defaults, else local.
    fn with_today(mut self, credential: &Credential, now: chrono::DateTime<chrono::Utc>) -> Self {
        // Go's tests swap the clock (`claudeCodeCurrentTimeFunc`); so do these.
        #[cfg(test)]
        let now = tests::clock().unwrap_or(now);
        let own = credential
            .attributes
            .get("timezone")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let zone = own
            .or_else(|| {
                credential
                    .str("timezone")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| self.settings.header_defaults.timezone.trim().to_owned());
        self.today = if matches!(zone.as_str(), "UTC" | "Etc/UTC") {
            now.format("%Y-%m-%d").to_string()
        } else {
            now.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()
        };
        self
    }

    /// `helps.ApplyRequestThinking` with provider `claude`.
    fn apply_thinking(&self, req: &ExecRequest, body: String) -> Result<String, ExecError> {
        use crate::protocol::thinking::{RequestThinking, apply_request_thinking};
        apply_request_thinking(&RequestThinking {
            registry: req.registry.as_deref(),
            body: body.as_bytes(),
            payload: &req.body,
            original: &req.original_body,
            model: &req.model,
            from: req.source_format.as_str(),
            to: Format::Claude.as_str(),
            provider: "claude",
            resolved: self.resolved.as_ref().map(Some),
            has_request_transformer: crate::translation::pair(req.source_format, Format::Claude).is_some(),
            updates_changed: false,
        })
        .map(text)
        .map_err(|e| {
            if e.code.is_some() {
                ExecError::local(e.status(), FailureScope::Request, e.message)
            } else {
                plain_error(e.message)
            }
        })
    }

    /// `resolveClaudeWirePolicy`: (cloak, strict, sensitive words, cache user id).
    fn wire_policy(&self, confirmed: bool) -> (bool, bool, Vec<String>, bool) {
        let attr = |k: &str| {
            let a = self.credential.attributes.get(k).map(|s| s.trim()).unwrap_or_default();
            if a.is_empty() {
                self.credential.str(k).unwrap_or_default().trim().to_owned()
            } else {
                a.to_owned()
            }
        };
        let attr_mode = attr("cloak_mode");
        let attr_strict = attr("cloak_strict_mode").eq_ignore_ascii_case("true");
        let attr_words: Vec<String> = Some(attr("cloak_sensitive_words"))
            .filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(|w| w.trim().to_owned()).collect())
            .unwrap_or_default();
        let attr_cache = attr("cloak_cache_user_id").eq_ignore_ascii_case("true");
        let mut mode = if self.settings.disable_cloak_mode {
            "never".to_owned()
        } else {
            "auto".to_owned()
        };
        let (mut strict, mut words, mut cache) = (attr_strict, attr_words.clone(), attr_cache);
        if !attr_mode.is_empty() {
            mode = attr_mode.clone();
        }
        let base = self
            .credential
            .attributes
            .get("base_url")
            .map(String::as_str)
            .unwrap_or_default();
        let key_cloak = self.settings.key_for(&self.api_key, base).and_then(|k| k.cloak.clone());
        if let Some(c) = &key_cloak {
            if !c.mode.trim().is_empty() {
                mode = c.mode.trim().to_owned();
            }
            strict |= c.strict_mode;
            if !c.sensitive_words.is_empty() {
                words = c.sensitive_words.clone();
            }
            if let Some(v) = c.cache_user_id {
                cache = v;
            }
        }
        let configured =
            key_cloak.is_some() || !attr_mode.is_empty() || attr_strict || !attr_words.is_empty() || attr_cache;
        let mut cloak = (self.cli_profile || configured) && !confirmed;
        if !confirmed {
            match mode.trim().go_lower().as_str() {
                "always" => cloak = true,
                "never" => cloak = false,
                _ => {}
            }
        }
        (cloak, strict, words, cache)
    }

    /// Go `derived_session_id` metadata, as the server's `session.Enrich` set it.
    fn derived_session(&self, req: &ExecRequest) -> String {
        req.derived_session.clone().unwrap_or_default()
    }

    // ponytail: every rewrite that changes the body still returns a new copy of it, so a
    // cloaked request holds several copies of its body at once. Recording the edits from
    // one walk and splicing them into one output, as signals.rs does for cache_control,
    // would remove those copies.
    async fn prepare_messages(
        &self,
        req: &ExecRequest,
        translated: &[u8],
        original_translated: &[u8],
        upstream_stream: bool,
    ) -> Result<Prepared, ExecError> {
        let original = utf8(&req.original_body);
        let detection = detect::detect(&req.headers, &original, false, &self.settings);
        let confirmed = detection.confirmed;
        let derived = self.derived_session(req);
        let translated = utf8(translated).into_owned();
        let session_id = if self.cli_profile {
            session::agent_session_uuid(
                &session::Inputs {
                    headers: &req.headers,
                    original: &original,
                    translated: &utf8(&req.body),
                    derived: &derived,
                    execution: &self.execution,
                },
                confirmed,
            )
        } else {
            String::new()
        };
        let mut body = translated;
        body = set_string_if_different(body, "model", &self.base_model);
        body = self.apply_thinking(req, body)?;
        if self.first_party {
            body = drop_empty_text(sanitize_for_upstream(body, &self.base_model, self.is_compat));
        }
        // A Claude client's own thinking, untouched by a model suffix or the summary
        // pipeline (both absent counts): forced tool use leaves it as sent. Values, not
        // bytes: the thinking pipeline may re-encode the caller's object unchanged.
        let thinking = |b: &str| serde_json::from_str::<serde_json::Value>(rawjson::get(b, "thinking").json()).ok();
        let caller_thinking = req.source_format == Format::Claude && thinking(&original) == thinking(&body);
        if self.rebuild_mid_system() {
            body = rebuild_mid_system(&body);
        }
        let (cloak, strict, words, cache_user_id) = self.wire_policy(confirmed);
        let cch = signing::enabled(&self.api_key, self.cli_profile, self.first_party);
        // v8.0.27 (eb6a768): the caller owns every breakpoint in explicit cache mode.
        let explicit = cloak::explicit_cache_mode(&[&original, &utf8(&req.body), &body]);
        let probe_before = signals::probe_or_helper(&body);
        let mut continuity = session::Continuity::default();
        let mut cloaked = false;
        if cloak {
            if !strict && let Some(message) = cloak::invalid_system_block(&body) {
                return Err(ExecError::local(400, FailureScope::Request, message));
            }
            let mut subagent = false;
            let (mut prev, mut prompt) = (String::new(), String::new());
            if !probe_before {
                subagent = signals::subagent(&req.headers, &body);
                let (existing_prev, existing_prompt) = signals::billing_tags(&body);
                (prev, prompt, continuity) =
                    self.continuity_tags(&req.headers, &body, &session_id, &existing_prev, &existing_prompt);
            }
            let version = profile::default_version(&self.settings);
            let workload = detect::header(&req.headers, "x-cpa-claude-workload").to_owned();
            // 6d57ac9: a session keeps the date of its first request. Without
            // continuity (probes, helpers, no session) the date is today's.
            let date = session::pin_date(&continuity.key, &self.today);
            body = cloak::install_system(
                body,
                &cloak::SystemPlan {
                    strict,
                    billing: cloak::Billing {
                        signed: cch,
                        version: &version,
                        message: "",
                        entrypoint: "cli",
                        workload: &workload,
                        subagent,
                        prev_req: &prev,
                        prompt_id: &prompt,
                        human_turn: !probe_before && !subagent,
                    },
                    date: &date,
                    explicit,
                },
            );
            // The first user turn now holds more than the empty text it may have had.
            if self.first_party {
                body = drop_empty_text(body);
            }
            // Cross-model refusal fallback is opt-in (Go v8.0.67 fa11a573): without
            // `upstream.claude.server-side-fallback` the request keeps the caller's
            // `fallbacks`, or none. A caller's value, even `[]` or `"default"`, is kept.
            if self.settings.server_side_fallback && !probe_before && !rawjson::get(&body, "fallbacks").exists() {
                let model = rawjson::string(&body, "model").trim().go_lower();
                if cloak::is_opus55(&model) {
                    body = rawjson::set_raw(&body, "fallbacks", r#"[{"model":"claude-opus-4-8"}]"#);
                } else if cloak::is_fable51(&model) {
                    body = rawjson::set_raw(&body, "fallbacks", r#"[{"model":"claude-opus-5"}]"#);
                }
            }
            if !probe_before {
                body = cloak_thinking_display(body);
            }
            if !explicit && (probe_before || (subagent && !signals::subagent_requests_1h(&req.headers, &body))) {
                body = cloak::strip_ttl(body);
            }
            if !self.cli_profile && needs_fake_user_id(&body) {
                // Go `injectFakeUserID`: Home KV in Home mode, and its errors fail the
                // request.
                let user_id = if cache_user_id {
                    session::cached_user_id_required(&self.api_key).await
                } else {
                    session::cached_session_id_required(&self.api_key)
                        .await
                        .map(|session| cloak::fake_user_id(&session))
                };
                let user_id = user_id.map_err(|e| ExecError::local(500, FailureScope::Transport, e))?;
                body = rawjson::set_str(&body, "metadata.user_id", &user_id);
            }
            cloaked = true;
        }
        let probe = probe_before || signals::probe_or_helper(&body);
        let eligible = cloaked && self.first_party;
        let caller_owned_cm = rawjson::get(&body, "context_management").exists();
        let mut injected_cm = false;
        let mut diagnostics = session::Continuity::default();
        if continuity.initialized {
            diagnostics = continuity.clone();
        }
        if eligible {
            if let Some(updated) = cloak::inject_context_management(&body) {
                body = updated;
                injected_cm = true;
            }
            if self.cli_profile && !probe {
                if !continuity.initialized {
                    let begun = session::begin(&self.continuity_identity(), &session_id, false, "");
                    diagnostics = begun;
                    diagnostics.initialized = !diagnostics.key.is_empty();
                }
                if diagnostics.initialized || !diagnostics.key.is_empty() {
                    body = inject_diagnostics(&body, &diagnostics.previous_message_id);
                }
            }
        }
        body = self.ensure_max_tokens(body, req.registry.as_deref());
        if !caller_thinking {
            body = disable_thinking_if_tool_choice_forced(body);
        }
        body = cloak::reconcile_context_management(body, eligible, caller_owned_cm, injected_cm);
        body = normalize_sampling(body, confirmed);
        // `shouldEnsureCacheControl`.
        let cpa_owns_cache = !explicit && !confirmed && (cloaked || cloak::count_cache_controls(&body) == 0);
        // A top-level 1h breakpoint keeps its duration: CPA's own bare markers come before
        // it and would void it as 5m ones (1h must precede 5m). Upgraded after the
        // four-marker limit, which bounds that work.
        let top = rawjson::get(&body, "cache_control");
        let top_ttl = if cpa_owns_cache && cloak::valid_cache_control(&top) {
            top.get("ttl").str().trim().to_owned()
        } else {
            String::new()
        };
        let top_1h = top_ttl == "1h";
        if cpa_owns_cache {
            body = cloak::ensure_cache_control(cloak::materialize_top_level_cache(body));
        }
        // The caller's TTL choices, read before the four-marker limit can drop an early
        // breakpoint that carried one (Go bb282dba).
        // A top-level marker counts too: materializing it may keep a block's own marker.
        let (caller_5m, caller_1h) = if cpa_owns_cache {
            let (has_5m, has_1h) = cloak::explicit_ttls(&body);
            (has_5m || top_ttl == "5m", has_1h || top_1h)
        } else {
            (false, false)
        };
        body = cloak::enforce_cache_limit(body, 4);
        if top_1h {
            body = cloak::upgrade_ttl(body, "1h");
        }
        body = cloak::strip_prompt_cache_options(body);
        let subagent = signals::subagent(&req.headers, &body);
        let subagent_1h = subagent && signals::subagent_requests_1h(&req.headers, &body);
        // `applyClaudeCacheControlTTLPolicy` (Go bb282dba). A caller marker's `ttl` is
        // never rewritten here. When the caller chose 5m and nowhere 1h, CPA's markers
        // stay 5m too: a 1h marker before theirs would bill their prefix at the 1h rate.
        if probe || (subagent && !subagent_1h) {
            if !explicit {
                body = cloak::strip_ttl(body);
            }
        } else if cpa_owns_cache {
            let (has_5m, has_1h) = cloak::explicit_ttls(&body);
            let caller_5m_only = (has_5m || caller_5m) && !has_1h && !caller_1h;
            if self.cli_profile && !caller_5m_only {
                body = cloak::upgrade_ttl(body, "1h");
            } else if has_1h {
                body = cloak::upgrade_ttl_before_last_1h(body);
            }
        }
        if !explicit {
            body = cloak::normalize_ttl(body);
        }
        // Execute only: ExecuteStream forwards the body's own `stream` field.
        let stream_field = rawjson::get(&body, "stream");
        if !req.stream && (!detection.helper_profile || stream_field.exists() || upstream_stream) {
            let want = if upstream_stream { "true" } else { "false" };
            if stream_field.json() != want {
                body = rawjson::set_raw(&body, "stream", want);
            }
        }
        let thread = thread::Thread::of(&body);
        let mut reverse = Arc::default();
        if self.cli_profile && cloaked {
            // `prepareClaudeOAuthToolNamesForRequest`: a continuation without tools
            // reuses its thread's aliases and is sent as is.
            if let Some(restored) = thread
                .as_ref()
                .and_then(|thread| self.thread_aliases.for_continuation(thread, &body))
            {
                reverse = restored?;
            } else {
                let secret = Some(req.caller.principal.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(alias::DEFAULT_SECRET);
                let aliases;
                (body, aliases) = alias::remap(&body, secret);
                reverse = Arc::new(aliases);
            }
        }
        if !self.first_party {
            body = sanitize_for_upstream(body, &self.base_model, self.is_compat);
        }
        if self.cli_profile {
            body = self.apply_identity(&body, &session_id)?;
        }
        if cloaked
            && !words.is_empty()
            && let Some(m) = cloak::SensitiveWords::new(&words)
        {
            body = m.obfuscate(&body);
        }
        if cch {
            let fallback = if !detection.helper_profile || rawjson::get(&body, "system").exists() {
                self.fallback_billing(&req.headers, &body, &detection.entrypoint, &continuity, confirmed)
            } else {
                String::new()
            };
            body = signing::placeholder(body, &fallback);
        }
        if self.compaction_summary {
            body = compaction::finalize(body);
        }
        body = cloak::normalize_scope(body, false);
        // 868e137: the payload rules match the fully prepared body and apply once. Only
        // header extraction, signing and read-only checks follow.
        let (edited, touched) = crate::protocol::payload::apply_tracked(
            &self.payload_rules,
            &crate::protocol::payload::Request {
                target_executor: "claude",
                model: &self.base_model,
                requested_model: &req.requested_model,
                protocol: Format::Claude.as_str(),
                from_protocol: req.source_format.as_str(),
                root: "",
                original: original_translated,
                request_path: &req.request_path,
                headers: Some(&req.headers),
            },
            body.into_bytes(),
            &["diagnostics"],
        );
        body = text(edited);
        if touched.contains("diagnostics") {
            diagnostics = session::Continuity::default();
        }
        let (extra_betas, stripped) = extract_betas(body);
        body = cloak::strip_prompt_cache_options(stripped);
        if cch {
            body = signing::sign(body)
                .map_err(|e| ExecError::local(500, FailureScope::Request, format!("sign Claude CCH: {e}")))?;
        }
        validate_mid_system(&body, confirmed, self.first_party)?;
        let fast = betas::uses_fast_mode(&body, &betas::requested("", &[]));
        let (headers, order) = self
            .headers(
                req,
                &body,
                &extra_betas,
                upstream_stream,
                false,
                confirmed && !cloaked,
                detection.helper_profile,
                &session_id,
                cloaked,
            )
            .await?;
        let fast = fast
            || headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("anthropic-beta") && v.split(',').any(|b| b.trim() == betas::FAST_MODE)
            });
        Ok(Prepared {
            body,
            headers,
            order,
            reverse,
            continuity: diagnostics,
            thread,
            fast,
        })
    }

    /// The payload rules on a finished count_tokens body (868e137), against the client's
    /// original request translated as the working one ([`translation::count_original`]).
    fn count_rules(&self, req: &ExecRequest, body: String, original: &[u8]) -> String {
        let edited = crate::protocol::payload::apply(
            &self.payload_rules,
            &crate::protocol::payload::Request {
                target_executor: "claude",
                model: &self.base_model,
                requested_model: &req.requested_model,
                protocol: Format::Claude.as_str(),
                from_protocol: req.source_format.as_str(),
                root: "",
                original,
                request_path: &req.request_path,
                headers: Some(&req.headers),
            },
            body.into_bytes(),
        );
        text(edited)
    }

    async fn prepare_count(
        &self,
        req: &ExecRequest,
        translated: &[u8],
        baseline: &[u8],
    ) -> Result<Prepared, ExecError> {
        let original = utf8(&req.original_body);
        let detection = detect::detect(&req.headers, &original, true, &self.settings);
        let confirmed = detection.confirmed;
        let session_id = if self.cli_profile {
            let derived = self.derived_session(req);
            session::agent_session_uuid(
                &session::Inputs {
                    headers: &req.headers,
                    original: &original,
                    translated: &utf8(&req.body),
                    derived: &derived,
                    execution: &self.execution,
                },
                confirmed,
            )
        } else {
            String::new()
        };
        let mut body = utf8(translated).into_owned();
        body = set_string_if_different(body, "model", &self.base_model);
        body = self.apply_thinking(req, body)?;
        // Only Anthropic's own origin is counted upstream.
        body = drop_empty_text(sanitize_for_upstream(body, &self.base_model, self.is_compat));
        if self.rebuild_mid_system() {
            body = rebuild_mid_system(&body);
        }
        let (cloak, strict, words, _) = self.wire_policy(confirmed);
        let explicit = cloak::explicit_cache_mode(&[&original, &utf8(&req.body), &body]);
        if cloak {
            if !strict && let Some(message) = cloak::invalid_system_block(&body) {
                return Err(ExecError::local(400, FailureScope::Request, message));
            }
            body = cloak::relocate_system_for_count(&body, strict, explicit);
            // The first user turn now holds more than the empty text it may have had.
            body = drop_empty_text(body);
            if !words.is_empty()
                && let Some(m) = cloak::SensitiveWords::new(&words)
            {
                body = m.obfuscate(&body);
            }
        }
        body = cloak::enforce_cache_limit(body, 4);
        if !explicit {
            body = cloak::normalize_ttl(body);
        }
        let (mut extra_betas, stripped) = extract_betas(body);
        body = stripped;
        extra_betas.push(betas::TOKEN_COUNTING.into());
        if self.cli_profile && cloak {
            let secret = Some(req.caller.principal.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(alias::DEFAULT_SECRET);
            body = alias::remap(&body, secret).0;
        }
        body = cloak::strip_prompt_cache_options(body);
        if self.first_party || self.cli_profile {
            for field in ["metadata", "context_management", "diagnostics"] {
                body = rawjson::delete(&body, field);
            }
        }
        if self.cli_profile {
            body = strip_attribution_system(&body);
        }
        // The proxy's own count betas leave out prompt-caching-scope, so Anthropic refuses
        // any scope beside them. A count does not depend on it.
        body = cloak::normalize_scope(body, cloak || (self.cli_profile && !confirmed));
        validate_mid_system(&body, confirmed, self.first_party)?;
        body = cloak::strip_prompt_cache_options(self.count_rules(req, body, baseline));
        let (headers, order) = self
            .headers(
                req,
                &body,
                &extra_betas,
                false,
                true,
                confirmed && !cloak,
                false,
                &session_id,
                cloak,
            )
            .await?;
        Ok(Prepared {
            body,
            headers,
            order,
            reverse: Default::default(),
            continuity: Default::default(),
            thread: None,
            fast: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn headers(
        &self,
        req: &ExecRequest,
        body: &str,
        extra_betas: &[String],
        stream: bool,
        count_tokens: bool,
        confirmed: bool,
        helper: bool,
        session_id: &str,
        cloak: bool,
    ) -> Result<(Vec<(String, String)>, Vec<String>), ExecError> {
        let cpa_session = crate::protocol::session::cpa_session_id(req.session.as_deref()).unwrap_or_default();
        // Only a fingerprinted request replaces the caller's identity; an API key without
        // cloaking forwards the caller's own User-Agent, refused or not.
        if self.cli_profile || cloak {
            profile::note_refused(self.credential, &req.headers, &self.settings);
        }
        // Go: stabilizeDeviceProfile && confirmedClaudeCode, and the error (Home KV
        // unreachable in Home mode) fails the request before it is sent.
        let device_profile = if self.settings.header_defaults.stabilize_device_profile && confirmed {
            let profile = profile::resolve_required(&self.credential.id, &self.api_key, &req.headers, &self.settings)
                .await
                .map_err(|e| ExecError::local(500, FailureScope::Transport, e))?;
            Some(profile)
        } else {
            None
        };
        // Go `applyClaudeHeaders`, after the device profile and the passthrough
        // return: without a session, the key's cached session ID.
        let cached_session_id = if headers::needs_cached_session(self.cli_profile || cloak, confirmed, session_id) {
            session::cached_session_id_required(&self.api_key)
                .await
                .map_err(|e| ExecError::local(500, FailureScope::Transport, e))?
        } else {
            String::new()
        };
        let h = headers::build(&headers::Plan {
            api_key: &self.api_key,
            bearer: self.bearer,
            first_party: self.first_party,
            count_tokens,
            stream,
            extra_betas,
            body,
            incoming: &req.headers,
            confirmed,
            helper,
            cli_fingerprint: self.cli_profile || cloak,
            use_oauth_betas: self.cli_profile,
            session_id,
            settings: &self.settings,
            attributes: &self.credential.attributes,
            cpa_session: &cpa_session,
            device_profile,
            cached_session_id: &cached_session_id,
        });
        Ok(headers::wire(h, self.first_party, count_tokens))
    }

    fn rebuild_mid_system(&self) -> bool {
        self.credential
            .attributes
            .get("rebuild_mid_system_message")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            || self
                .settings
                .key_for(
                    &self.api_key,
                    self.credential
                        .attributes
                        .get("base_url")
                        .map(String::as_str)
                        .unwrap_or_default(),
                )
                .is_some_and(|k| k.rebuild_mid_system_message)
    }

    /// Whether a translated Responses or Chat request keeps mid-session instructions
    /// as `role: system` turns ([`crate::translation::RequestCtx::system_turns`]).
    /// Only the cloaked wire sends the turns as they are: an uncloaked request keeps
    /// the caller's own shape, strict cloaking drops caller system text,
    /// `rebuild-mid-system-message` folds the turns into `system`, and a legacy model
    /// rejects them. A tool added mid-conversation also needs Anthropic's own origin and
    /// the Messages beta list, so without them a request that adds one keeps everything
    /// top-level.
    fn system_turns(&self, req: &ExecRequest, count: bool) -> bool {
        if !matches!(req.source_format, Format::OpenAIResponse | Format::OpenAI)
            || self.rebuild_mid_system()
            || cloak::legacy_model(&self.base_model)
        {
            return false;
        }
        let confirmed = detect::detect(&req.headers, &utf8(&req.original_body), count, &self.settings).confirmed;
        let (cloak, strict, ..) = self.wire_policy(confirmed);
        cloak
            && !strict
            && (req.source_format == Format::OpenAI
                || (!count && self.first_party)
                || !adds_tools_mid_conversation(&utf8(&req.body)))
    }

    /// `upstream.claude.tool-search` of this run's config snapshot: Go pins it in the
    /// request context, so the fallback and both translations agree across a reload.
    fn tool_search(&self) -> bool {
        self.settings.tool_search
    }

    fn supports_native_tool_search(&self) -> bool {
        supports_native_tool_search(&self.settings, self.credential, &self.base_model)
    }

    /// `applyNativeToolSearchFallback`: a Responses request with tool_search whose
    /// credential cannot use native tool search loses it before translation, so it
    /// translates as it did before tool_search support.
    fn tool_search_fallback(&self, req: &mut ExecRequest) {
        if req.source_format != Format::OpenAIResponse
            || !self.tool_search()
            || !(tool_search::has(&req.body) || tool_search::has(&req.original_body))
            || self.supports_native_tool_search()
        {
            return;
        }
        if let Some(body) = tool_search::stripped(&req.body) {
            req.body = body;
        }
        if let Some(body) = tool_search::stripped(&req.original_body) {
            req.original_body = body;
        }
        tracing::debug!(
            "claude executor: native tool search unavailable, removed tool_search from request (model={})",
            self.base_model
        );
    }

    /// `claudeDiagnosticsCredentialIdentity`.
    fn continuity_identity(&self) -> String {
        if !self.credential.id.trim().is_empty() {
            return format!("id:{}", self.credential.id.trim());
        }
        let account = identity::account_uuid(self.credential);
        if !account.is_empty() {
            return format!("account:{account}");
        }
        String::new()
    }

    /// `resolveClaudeContinuityTags`.
    fn continuity_tags(
        &self,
        headers: &http::HeaderMap,
        body: &str,
        session_id: &str,
        existing_prev: &str,
        existing_prompt: &str,
    ) -> (String, String, session::Continuity) {
        let session = if session_id.is_empty() {
            session::agent_session_uuid(
                &session::Inputs {
                    headers,
                    original: body,
                    translated: body,
                    derived: "",
                    execution: &self.execution,
                },
                false,
            )
        } else {
            session_id.to_owned()
        };
        // ClaudeRequestHasExecutionMetadata.
        let has_execution_metadata = !self.execution.is_empty();
        let new_turn = signals::new_prompt_turn(body);
        let begun = session::begin(&self.continuity_identity(), &session, new_turn, existing_prompt);
        if begun.key.is_empty() {
            return Default::default();
        }
        let prompt = if !existing_prompt.is_empty() {
            existing_prompt.to_owned()
        } else if !begun.previous_message_id.is_empty()
            && !begun.prompt_id.is_empty()
            && (has_execution_metadata || !new_turn)
        {
            begun.prompt_id.clone()
        } else if !has_execution_metadata {
            session::deterministic_prompt_id(&format!("cpa:prompt:{}", cloak::fingerprint_message(body)))
        } else {
            begun.prompt_id.clone()
        };
        let use_stored = has_execution_metadata || !existing_prev.is_empty();
        let prev = if use_stored && !begun.previous_request_id.is_empty() {
            begun.previous_request_id.clone()
        } else {
            existing_prev.to_owned()
        };
        let continuity = session::Continuity {
            key: begun.key,
            sequence: begun.sequence,
            previous_message_id: if use_stored {
                begun.previous_message_id
            } else {
                String::new()
            },
            previous_request_id: if use_stored {
                begun.previous_request_id
            } else {
                String::new()
            },
            prompt_id: prompt.clone(),
            initialized: true,
        };
        (prev, prompt, continuity)
    }

    /// `claudeCCHFallbackBillingHeader`.
    fn fallback_billing(
        &self,
        headers: &http::HeaderMap,
        body: &str,
        entrypoint: &str,
        continuity: &session::Continuity,
        confirmed: bool,
    ) -> String {
        let probe = signals::probe_or_helper(body);
        let (mut prev, mut prompt) = signals::billing_tags(body);
        if !probe {
            if prev.is_empty() {
                prev = continuity.previous_request_id.clone();
            }
            if prompt.is_empty() {
                prompt = continuity.prompt_id.clone();
            }
        }
        let message = cloak::fingerprint_message(body);
        cloak::billing_header(&cloak::Billing {
            signed: true,
            // A forwarded newer release signs with its own version, as its User-Agent
            // says (docs/DIFFERENCES-FROM-GO.md).
            version: &profile::billing_version(detect::header(headers, "user-agent"), confirmed, &self.settings),
            message: &message,
            entrypoint,
            workload: detect::header(headers, "x-cpa-claude-workload"),
            subagent: signals::subagent(headers, body),
            prev_req: &prev,
            prompt_id: &prompt,
            human_turn: false,
        })
    }

    fn apply_identity(&self, body: &str, session_id: &str) -> Result<String, ExecError> {
        let synthesize = self.cli_profile && !self.oauth_token;
        let (device, account) = identity::wire_identity(self.credential, &self.api_key, synthesize);
        // applyClaudeCLIIdentity wraps every ApplyClaudeCredentialMetadata error once more.
        identity::apply(body, &device, &account, session_id).map_err(|e| match e {
            identity::ApplyError::Plain(e) => plain_error(format!("apply Claude credential metadata: {e}")),
            identity::ApplyError::Request(e) => ExecError::local(
                400,
                FailureScope::Request,
                format!("apply Claude credential metadata: {e}"),
            ),
        })
    }

    /// `ensureModelMaxTokens`: only a model some Claude credential registered gets a
    /// default `max_tokens`, its registered completion limit or 1024.
    fn ensure_max_tokens(&self, body: String, registry: Option<&crate::catalog::dynamic::Registry>) -> String {
        let Some(registry) = registry else { return body };
        let model = self.base_model.trim();
        if !rawjson::valid(&body)
            || rawjson::get(&body, "max_tokens").exists()
            || !registry
                .model_providers(model)
                .iter()
                .any(|p| p.eq_ignore_ascii_case("claude"))
        {
            return body;
        }
        let max = registry
            .info(model, Some("claude"))
            .map(|spec| spec.max_completion_tokens)
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        rawjson::set_raw(&body, "max_tokens", &max.to_string())
    }
}

/// `defaultModelMaxTokens`.
const DEFAULT_MAX_TOKENS: i64 = 1024;

/// Fill `thinking.display: updates` for progress-display models with active thinking.
fn cloak_thinking_display(body: String) -> String {
    if rawjson::get(&body, "thinking.display").exists() || !betas::progress_display(&rawjson::string(&body, "model")) {
        return body;
    }
    match rawjson::string(&body, "thinking.type").trim().go_lower().as_str() {
        "adaptive" | "enabled" => rawjson::set_str(&body, "thinking.display", "updates"),
        _ => body,
    }
}

/// `injectFakeUserID`: a caller's valid Claude Code user ID is kept.
/// `injectFakeUserID`: a missing or invalid `metadata.user_id` is replaced.
fn needs_fake_user_id(body: &str) -> bool {
    let existing = rawjson::string(body, "metadata.user_id");
    !rawjson::get(body, "metadata").exists() || existing.is_empty() || !detect::valid_user_id(&existing)
}

/// `injectClaudeDiagnosticsWithState`: after context_management when present.
fn inject_diagnostics(body: &str, previous_message_id: &str) -> String {
    let value = if previous_message_id.is_empty() {
        r#"{"previous_message_id":null}"#.to_owned()
    } else {
        format!(
            r#"{{"previous_message_id":{}}}"#,
            rawjson::js_string(previous_message_id)
        )
    };
    if rawjson::get(body, "diagnostics").exists() {
        return rawjson::set_raw(body, "diagnostics", &value);
    }
    let cm = rawjson::get(body, "context_management");
    if let Some(start) = rawjson::offset(body, &cm) {
        let end = start + cm.json().len();
        return format!("{},\"diagnostics\":{value}{}", &body[..end], &body[end..]);
    }
    rawjson::set_raw(body, "diagnostics", &value)
}

/// `disableThinkingIfToolChoiceForced`, for thinking the proxy wrote: on translated
/// routes, or from a model suffix or summary request. Forced tool use is refused with
/// manual thinking on every model (platform docs, "Thinking with tool use"), and a forced
/// call returns no thinking block anyway. A Claude client's own thinking (or none) goes
/// upstream as sent with its effort, and the provider decides
/// (docs/DIFFERENCES-FROM-GO.md).
fn disable_thinking_if_tool_choice_forced(body: String) -> String {
    if !matches!(rawjson::get(&body, "tool_choice.type").str(), "any" | "tool") {
        return body;
    }
    let mut body = rawjson::delete(&body, "thinking");
    body = rawjson::delete(&body, "output_config.effort");
    let oc = rawjson::get(&body, "output_config");
    let mut members = 0;
    oc.each(|_, _| {
        members += 1;
        true
    });
    if oc.kind() == rawjson::Kind::Object && members == 0 {
        body = rawjson::delete(&body, "output_config");
    }
    body
}

/// `normalizeClaudeSamplingForUpstream`.
fn normalize_sampling(mut body: String, native: bool) -> String {
    let thinking = matches!(
        rawjson::string(&body, "thinking.type").trim().go_lower().as_str(),
        "enabled" | "adaptive" | "auto"
    );
    if !native {
        body = rawjson::delete_owned(body, "temperature");
        body = rawjson::delete_owned(body, "top_p");
        if thinking {
            body = rawjson::delete_owned(body, "top_k");
        }
        return body;
    }
    if thinking {
        let t = rawjson::get(&body, "temperature");
        if t.exists() && t.f64() != 1.0 {
            body = rawjson::delete(&body, "temperature");
        }
        let p = rawjson::get(&body, "top_p");
        if p.exists() && p.f64() < 0.95 {
            body = rawjson::delete(&body, "top_p");
        }
        return rawjson::delete_owned(body, "top_k");
    }
    if rawjson::get(&body, "temperature").exists() && rawjson::get(&body, "top_p").exists() {
        body = rawjson::delete(&body, "top_p");
    }
    body
}

fn has_mid_system(body: &str) -> bool {
    rawjson::get(body, "messages")
        .items()
        .iter()
        .any(|m| m.get("role").str().trim().go_eq_fold("system"))
}

/// Whether a Responses request has an `additional_tools` item after its first
/// conversation item, which the translation would define in place.
fn adds_tools_mid_conversation(body: &str) -> bool {
    signals::may_contain(body, &["\"additional_tools\""])
        && rawjson::get(body, "input")
            .items()
            .iter()
            .skip_while(|i| {
                i.get("type").str() == "additional_tools" || matches!(i.get("role").str(), "system" | "developer")
            })
            .any(|i| i.get("type").str() == "additional_tools")
}

/// `validateClaudeMidSystemMessageModel`.
fn validate_mid_system(body: &str, confirmed: bool, first_party: bool) -> Result<(), ExecError> {
    if confirmed || !first_party || !cloak::legacy_system_reminder(body) || !has_mid_system(body) {
        return Ok(());
    }
    let model = rawjson::string(body, "model");
    let model = if model.is_empty() { "unknown".to_owned() } else { model };
    Err(ExecError::local(
        400,
        FailureScope::Request,
        format!(
            "invalid_request_error: role 'system' is not supported on this model. Model {model:?} predates mid-conversation system turns, so system instructions must stay in the top-level system field for it."
        ),
    ))
}

/// `rebuildMidSystemMessagesToTopLevel`: fold role=system turns into `system`.
fn rebuild_mid_system(body: &str) -> String {
    let messages = rawjson::get(body, "messages");
    if messages.kind() != rawjson::Kind::Array {
        return body.to_owned();
    }
    let mut moved = Vec::new();
    let mut kept = Vec::new();
    for m in messages.array() {
        if m.get("role").str().trim().go_eq_fold("system") {
            moved.extend(system_text_parts(&m.get("content")));
        } else {
            kept.push(m.json().to_owned());
        }
    }
    if moved.is_empty() {
        return body.to_owned();
    }
    let mut parts = system_text_parts(&rawjson::get(body, "system"));
    parts.extend(moved);
    let body = rawjson::set_raw(body, "system", &format!("[{}]", parts.join(",")));
    rawjson::set_raw(&body, "messages", &format!("[{}]", kept.join(",")))
}

/// `claudeSystemTextParts`: strings become text blocks, text objects stay raw.
fn system_text_parts(content: &rawjson::Value<'_>) -> Vec<String> {
    let block = |text: &str| rawjson::set_str(r#"{"type":"text","text":""}"#, "text", text);
    match content.kind() {
        rawjson::Kind::String if !content.str().trim().is_empty() => vec![block(content.str())],
        rawjson::Kind::Array => content
            .array()
            .iter()
            .filter_map(|item| match item.kind() {
                rawjson::Kind::String if !item.str().trim().is_empty() => Some(block(item.str())),
                rawjson::Kind::Object
                    if item.get("type").str() == "text" && !item.get("text").str().trim().is_empty() =>
                {
                    Some(item.json().to_owned())
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `util.StripClaudeCodeAttributionSystem`.
fn strip_attribution_system(body: &str) -> String {
    let system = rawjson::get(body, "system");
    let attribution = |t: &str| t.trim_start().starts_with(cloak::BILLING_PREFIX);
    match system.kind() {
        rawjson::Kind::String if attribution(system.str()) => rawjson::delete(body, "system"),
        rawjson::Kind::Array => {
            let blocks = system.array();
            let kept: Vec<String> = blocks
                .iter()
                .filter(|b| !(b.get("type").str() == "text" && attribution(b.get("text").str())))
                .map(|b| b.json().to_owned())
                .collect();
            if kept.len() == blocks.len() {
                body.to_owned()
            } else if kept.is_empty() {
                rawjson::delete(body, "system")
            } else {
                rawjson::set_raw(body, "system", &format!("[{}]", kept.join(",")))
            }
        }
        _ => body.to_owned(),
    }
}

#[cfg(test)]
mod tests;
