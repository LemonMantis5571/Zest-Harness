//! OpenAI Chat Completions-compatible provider.
//!
//! The rest of Zest keeps its durable conversation in the existing raw content
//! block shape. This module translates that shape at the HTTP boundary so the
//! agent loop and tool runner remain provider-neutral.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use futures_util::StreamExt;
use rig_core::completion::message::{DocumentSourceKind, ToolResultContent};
use serde::Serialize;
use serde_json::{json, Value};

use super::{
    catalogue, Completion, EffortPolicy, ModelSpec, Provider, RateLimitSnapshot, StreamEvent,
    SystemPrompt, TurnRequest,
};
use crate::anthropic::sse::SseParser;
use crate::anthropic::types::{Message, ToolDef, Usage};
use crate::auth::AuthStatus;
use crate::cancel::{wait_cancel, CancelToken};
use crate::error::{HarnessError, Result};
use crate::retry::{self, RetryPolicy};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a hosted endpoint may take to start answering.
const RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(120);
/// The same for a server on this machine or the local network. Ollama, LM
/// Studio and llama.cpp send headers only once the model is loaded and the
/// prompt processed, which on a CPU or a cold start can take minutes.
const LOCAL_RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(600);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize)]
struct Request {
    model: String,
    messages: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
}

fn is_deepseek_target(provider_id: &str, model: &str) -> bool {
    let p = provider_id.trim().to_ascii_lowercase();
    let m = model.trim().to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(m.as_str());
    p == "deepseek" || bare.starts_with("deepseek-")
}

fn prefers_completion_cap_field(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(lower.as_str());
    bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
        || bare.starts_with("gpt-5")
        || bare.starts_with("gpt-6")
}

#[derive(Debug, Clone, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

pub struct OpenAiCompatibleProvider {
    id: String,
    client: OpenAiCompatibleClient,
    default_model: String,
    models: Vec<ModelSpec>,
    has_key: bool,
    requires_key: bool,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        id: impl Into<String>,
        api_key: String,
        base_url: impl Into<String>,
        default_model: impl Into<String>,
    ) -> Result<Self> {
        let has_key = !api_key.trim().is_empty();
        Ok(Self {
            id: id.into(),
            client: OpenAiCompatibleClient::new(api_key, base_url)?,
            default_model: default_model.into(),
            models: Vec::new(),
            has_key,
            requires_key: has_key,
        })
    }

    pub fn with_models(mut self, models: Vec<ModelSpec>) -> Self {
        self.models = models;
        self
    }

    pub fn without_key_requirement(mut self) -> Self {
        self.requires_key = false;
        self
    }

    pub fn with_key_requirement(mut self) -> Self {
        self.requires_key = true;
        self
    }
}

#[async_trait]
impl Provider for OpenAiCompatibleProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn reviews_auto_approvals(&self) -> bool {
        true
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn models(&self) -> Vec<ModelSpec> {
        if self.models.is_empty() {
            catalogue(&self.default_model, &[], &[], EffortPolicy::Unsupported)
        } else {
            self.models.clone()
        }
    }

    fn auth_status(&self) -> AuthStatus {
        if self.has_key || !self.requires_key {
            AuthStatus::Ready { account: None }
        } else {
            AuthStatus::Unconfigured
        }
    }

    async fn stream_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        let use_completion_cap = prefers_completion_cap_field(&req.model);
        let wire = Request {
            model: req.model.clone(),
            messages: convert_messages(
                req.system.as_ref().map(SystemPrompt::text).as_deref(),
                &req.messages,
            )?,
            // This provider has no cached prefix to protect, so a maintenance
            // turn simply withholds the tools rather than sending them with a
            // `none` choice these endpoints do not all agree on.
            tools: if req.allow_tool_use {
                req.tools.iter().map(convert_tool).collect()
            } else {
                Vec::new()
            },
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            max_tokens: (!use_completion_cap).then_some(req.max_tokens),
            max_completion_tokens: use_completion_cap.then_some(req.max_tokens),
            // DeepSeek vision/flash models enable high-effort thinking by default,
            // which delays streaming and can exhaust short max_tokens budgets.
            thinking: (!req.thinking && is_deepseek_target(&self.id, &req.model))
                .then(|| json!({"type": "disabled"})),
        };
        self.client
            .stream_cancellable(&wire, on_event, req.cancel.as_ref())
            .await
    }
}

pub struct OpenAiCompatibleClient {
    http: reqwest::Client,
    api_key: String,
    base_url: String,
    headers_timeout: Duration,
    /// A server on this machine or network. Its header timeout is not retried:
    /// a second attempt re-sends the whole prompt and starts the wait over.
    local_server: bool,
    retry: RetryPolicy,
}

/// Loopback, private-network and link-local hosts are "local" for timeouts.
fn is_local_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let local_v4 = |ip: std::net::Ipv4Addr| {
        let [a, b, ..] = ip.octets();
        // 100.64.0.0/10 is carrier-grade NAT, which is also where Tailscale
        // puts the machines on a tailnet.
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || (a == 100 && (64..128).contains(&b))
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => local_v4(ip),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some_and(local_v4)
        }
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host == "localhost"
                || host == "host.docker.internal"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
        }
    }
}

impl OpenAiCompatibleClient {
    pub fn new(api_key: String, base_url: impl Into<String>) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| HarnessError::Other(format!("invalid OpenAI-compatible base URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(HarnessError::Other(
                "OpenAI-compatible base URL must be an http(s) URL with a host".into(),
            ));
        }
        let local_server = is_local_host(&parsed);
        let headers_timeout = if local_server {
            LOCAL_RESPONSE_HEADERS_TIMEOUT
        } else {
            RESPONSE_HEADERS_TIMEOUT
        };
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .build()?,
            api_key,
            base_url,
            headers_timeout,
            local_server,
            retry: RetryPolicy::default(),
        })
    }

    /// Replace the retry budget, e.g. with [`RetryPolicy::immediate`] in tests.
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    async fn stream_cancellable(
        &self,
        req: &Request,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<Completion> {
        // Retried only while nothing reached the user; see `try_once`.
        let mut attempt = OpenAiAttempt {
            client: self,
            req,
            cancel,
        };
        retry::run_with_retry(&self.retry, &mut attempt, on_event, cancel).await
    }

    /// One request and its stream. A stream that fails after visible text
    /// returns that text, stopped with [`super::STREAM_INTERRUPTED`]; with
    /// nothing visible yet the failure is an error the caller may retry.
    async fn try_once(
        &self,
        req: &Request,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> std::result::Result<Completion, retry::AttemptError> {
        let response = self.send_once(req, cancel).await?;
        let limits = rate_limits_from_headers(response.headers());
        let mut parser = SseParser::default();
        let mut body = response.bytes_stream();
        let mut accumulator = OpenAiAccumulator::default();
        let mut last_progress = tokio::time::Instant::now();

        let failure = 'read: loop {
            let idle_deadline = last_progress + STREAM_IDLE_TIMEOUT;
            tokio::select! {
                biased;
                _ = wait_cancel(cancel) => return Err((HarnessError::Cancelled, None)),
                chunk = body.next() => match chunk {
                    Some(Ok(bytes)) => {
                        for payload in parser.feed(&bytes) {
                            if payload == "[DONE]" {
                                accumulator.done = true;
                                break;
                            }
                            let pushed = serde_json::from_str::<Value>(&payload)
                                .map_err(HarnessError::from)
                                .and_then(|event| accumulator.push(&event, on_event));
                            match pushed {
                                Ok(true) => last_progress = tokio::time::Instant::now(),
                                Ok(false) => {}
                                Err(error) => break 'read Some(error),
                            }
                        }
                        if accumulator.done { break None; }
                    }
                    Some(Err(error)) => break Some(error.into()),
                    None => break None,
                },
                _ = tokio::time::sleep_until(idle_deadline) => {
                    break Some(HarnessError::StreamIdleTimeout);
                }
            }
        };

        let failure = failure.or_else(|| (!accumulator.done).then_some(HarnessError::PrematureEof));
        let Some(error) = failure else {
            return accumulator.finish(limits).map_err(|error| (error, None));
        };
        if error.is_retryable_stream_failure() {
            if let Some(partial) = accumulator.salvage(limits) {
                return Ok(partial);
            }
        }
        Err((error, None))
    }

    async fn send_once(
        &self,
        req: &Request,
        cancel: Option<&CancelToken>,
    ) -> std::result::Result<reqwest::Response, (HarnessError, Option<Duration>)> {
        let response = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => return Err((HarnessError::Cancelled, None)),
            response = wait_for_response_headers(
                self.http.post(self.endpoint())
                    .header("authorization", format!("Bearer {}", self.api_key))
                    .header("content-type", "application/json")
                    .json(req)
                    .send(),
                self.headers_timeout,
            ) => match response {
                    Ok(response) => response,
                    Err(error) => return Err((error, None)),
                },
        };
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let retry_after = retry::retry_after_from_headers(response.headers());
        let body = tokio::time::timeout(STREAM_IDLE_TIMEOUT, response.text())
            .await
            .ok()
            .and_then(|body| body.ok())
            .unwrap_or_default();
        Err((HarnessError::Api { status, body }, retry_after))
    }
}

struct OpenAiAttempt<'c> {
    client: &'c OpenAiCompatibleClient,
    req: &'c Request,
    cancel: Option<&'c CancelToken>,
}

#[async_trait]
impl retry::Attempt for OpenAiAttempt<'_> {
    async fn run(
        &mut self,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> std::result::Result<Completion, retry::AttemptError> {
        self.client.try_once(self.req, on_event, self.cancel).await
    }

    /// A local server that has not answered is usually still loading the
    /// model; a second request only queues behind the first.
    fn may_retry(&self, error: &HarnessError) -> bool {
        !(self.client.local_server && matches!(error, HarnessError::ResponseTimeout { .. }))
    }
}

async fn wait_for_response_headers<F>(request: F, timeout: Duration) -> Result<reqwest::Response>
where
    F: std::future::Future<Output = std::result::Result<reqwest::Response, reqwest::Error>>,
{
    tokio::time::timeout(timeout, request)
        .await
        .map_err(|_| HarnessError::ResponseTimeout {
            seconds: timeout.as_secs(),
        })?
        .map_err(HarnessError::Http)
}

#[derive(Default)]
struct OpenAiAccumulator {
    text: String,
    reasoning: String,
    saw_reasoning_content: bool,
    tools: BTreeMap<usize, ToolAccum>,
    stop_reason: Option<String>,
    usage: Usage,
    usage_available: bool,
    /// The `model` every chunk carries — what actually served the request.
    served_model: Option<String>,
    done: bool,
}

#[derive(Default)]
struct ToolAccum {
    id: String,
    name: String,
    arguments: String,
    saw_arguments: bool,
    emitted: bool,
}

impl OpenAiAccumulator {
    fn push(
        &mut self,
        event: &Value,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<bool> {
        if let Some(error) = event.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if message.is_empty() {
                return Err(HarnessError::Stream {
                    kind: "openai_stream".into(),
                    message: "OpenAI-compatible stream failed".into(),
                });
            }
            let kind = error
                .get("type")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("error");
            return Err(HarnessError::from_provider_stream(kind, message));
        }
        // Every chunk repeats it; the first one that carries it is enough.
        if self.served_model.is_none() {
            self.served_model = event
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.trim().is_empty())
                .map(str::to_string);
        }
        if let Some(usage) = event.get("usage") {
            if !usage.is_null() {
                let prompt = usage
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // These endpoints cache the prompt prefix on their own and
                // report the hit here — but as a *subset* of `prompt_tokens`,
                // where the ledger (following Anthropic) keeps the two apart.
                // DeepSeek uses its own top-level `prompt_cache_hit_tokens`
                // field; the nested OpenAI field remains the fallback for
                // other compatible endpoints.
                //
                // Left unsplit, every cached token is filed as fresh input and
                // the measured hit rate for this provider is a flat zero no
                // matter how well its cache is working.
                let cached = usage
                    .get("prompt_cache_hit_tokens")
                    .or_else(|| {
                        usage
                            .get("prompt_tokens_details")
                            .and_then(|details| details.get("cached_tokens"))
                    })
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(prompt);
                self.usage.input_tokens = bounded_u32(prompt - cached);
                self.usage.cache_read_input_tokens = bounded_u32(cached);
                self.usage.output_tokens = bounded_u32(
                    usage
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                self.usage_available = true;
            }
        }
        let Some(choice) = event
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(false);
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.stop_reason = Some(
                match reason {
                    "tool_calls" | "function_call" => "tool_use",
                    "stop" => "end_turn",
                    "length" => "max_tokens",
                    "content_filter" => "refusal",
                    other => other,
                }
                .into(),
            );
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(false);
        };
        let mut progressed = false;
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            self.text.push_str(text);
            if !text.is_empty() {
                progressed = true;
                on_event(StreamEvent::Text(text));
            }
        }
        for field in ["reasoning_content", "reasoning", "analysis"] {
            if let Some(piece) = delta.get(field).and_then(Value::as_str) {
                if !piece.is_empty() {
                    progressed = true;
                    if field == "reasoning_content" {
                        self.saw_reasoning_content = true;
                    }
                    self.reasoning.push_str(piece);
                    on_event(StreamEvent::Thinking(piece));
                }
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let tool = self.tools.entry(index).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    tool.id.push_str(id);
                    progressed |= !id.is_empty();
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        tool.name.push_str(name);
                        progressed |= !name.is_empty();
                    }
                    if let Some(raw_arguments) = function.get("arguments") {
                        let Some(arguments) = raw_arguments.as_str() else {
                            return Err(HarnessError::Stream {
                                kind: "malformed_tool_input".into(),
                                message:
                                    "OpenAI-compatible tool arguments must arrive as JSON text"
                                        .into(),
                            });
                        };
                        tool.saw_arguments = true;
                        tool.arguments.push_str(arguments);
                        progressed |= !arguments.is_empty();
                    }
                }
                if !tool.emitted && !tool.id.is_empty() && !tool.name.is_empty() {
                    on_event(StreamEvent::ToolCallStart {
                        name: &tool.name,
                        id: &tool.id,
                    });
                    tool.emitted = true;
                }
            }
        }
        Ok(progressed)
    }

    /// The visible text of a stream that broke off, which the user has
    /// already read. Unfinished tool calls are dropped; the model is asked to
    /// continue. `None` when there is no text to keep.
    fn salvage(self, limits: Option<RateLimitSnapshot>) -> Option<Completion> {
        (!self.text.trim().is_empty()).then(|| Completion {
            content: vec![json!({"type":"text", "text": self.text})],
            stop_reason: Some(super::STREAM_INTERRUPTED.into()),
            usage: self.usage,
            usage_available: self.usage_available,
            limits,
            served_model: self.served_model,
            provider_session: None,
        })
    }

    fn finish(self, limits: Option<RateLimitSnapshot>) -> Result<Completion> {
        let mut content = Vec::new();
        if !self.reasoning.is_empty() {
            let mut block = json!({"type":"thinking", "thinking": self.reasoning});
            if self.saw_reasoning_content {
                block["reasoning_content"] = json!(true);
            }
            content.push(block);
        }
        if !self.text.is_empty() {
            content.push(json!({"type":"text", "text": self.text}));
        }
        for tool in self.tools.into_values() {
            if tool.id.trim().is_empty() || tool.name.trim().is_empty() {
                return Err(HarnessError::Stream {
                    kind: "incomplete_tool_call".into(),
                    message: "OpenAI-compatible stream ended with an incomplete tool call".into(),
                });
            }
            // Arguments that are missing or not a JSON object stay as they
            // came. The agent repairs them or answers the call with an error
            // (`tool_input_repair`); they never reach a tool as `{}`.
            let input = serde_json::from_str::<Value>(&tool.arguments)
                .unwrap_or_else(|_| Value::String(tool.arguments.clone()));
            content.push(json!({"type":"tool_use", "id":tool.id, "name":tool.name, "input":input}));
        }
        Ok(Completion {
            content,
            stop_reason: self.stop_reason,
            usage: self.usage,
            usage_available: self.usage_available,
            limits,
            served_model: self.served_model,
            provider_session: None,
        })
    }
}

/// Read the standard OpenAI-compatible short-window headers when an endpoint
/// sends them. These are real server values, not a projection of Zest's local
/// token ledger. Header names are kept vendor-neutral because gateways often
/// forward the same contract.
fn rate_limits_from_headers(headers: &reqwest::header::HeaderMap) -> Option<RateLimitSnapshot> {
    let text = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            headers
                .get(*key)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        })
    };
    let number = |keys: &[&str]| text(keys).and_then(|value| value.parse::<u64>().ok());

    let snapshot = RateLimitSnapshot {
        requests_limit: number(&["x-ratelimit-limit-requests"]),
        requests_remaining: number(&["x-ratelimit-remaining-requests"]),
        requests_reset: text(&["x-ratelimit-reset-requests"]),
        tokens_limit: number(&["x-ratelimit-limit-tokens"]),
        tokens_remaining: number(&["x-ratelimit-remaining-tokens"]),
        input_tokens_remaining: None,
        output_tokens_remaining: None,
        tokens_reset: text(&["x-ratelimit-reset-tokens"]),
        retry_after_secs: number(&["retry-after"]),
        ..Default::default()
    };

    (!snapshot.is_empty()).then_some(snapshot)
}

fn convert_tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.input_schema,
        }
    })
}

fn convert_messages(system: Option<&str>, messages: &[Message]) -> Result<Vec<Value>> {
    let mut output = Vec::new();
    let mut result_batch = Vec::new();
    let mut screenshots = Vec::new();
    if let Some(system) = system.filter(|text| !text.is_empty()) {
        output.push(json!({"role": "system", "content": system}));
    }
    for message in messages {
        let mut text = String::new();
        let mut reasoning_content = String::new();
        let mut user_images = Vec::new();
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        for block in &message.content {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("image") if message.role == "user" => {
                    user_images.push(convert_user_image(block)?);
                }
                Some("tool_use") => tool_calls.push(json!({
                    "id": block.get("id").and_then(Value::as_str).unwrap_or(""),
                    "type": "function",
                    "function": {
                        "name": block.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": serde_json::to_string(block.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".to_string()),
                    }
                })),
                Some("tool_result") => {
                    let result = super::rig_convert::tool_result(block).map_err(|error| {
                        HarnessError::Other(format!("OpenAI-compatible history: {error}"))
                    })?;
                    let id = result.call.wire().into_owned();
                    let mut body = String::new();
                    for content in result.content {
                        match content {
                            ToolResultContent::Text(text) => body.push_str(&text.text),
                            ToolResultContent::Image(image) => {
                                let DocumentSourceKind::Base64(data) = image.data else {
                                    return Err(HarnessError::Other(
                                        "unsupported OpenAI-compatible tool-result image source".into(),
                                    ));
                                };
                                let mime = match image.media_type {
                                    Some(rig_core::completion::message::ImageMediaType::JPEG) => "image/jpeg",
                                    Some(rig_core::completion::message::ImageMediaType::WEBP) => "image/webp",
                                    Some(rig_core::completion::message::ImageMediaType::GIF) => "image/gif",
                                    _ => "image/png",
                                };
                                screenshots.push(json!({
                                    "type":"text", "text":format!("Screenshot from tool call {id}:")
                                }));
                                screenshots.push(json!({
                                    "type":"image_url",
                                    "image_url":{"url":format!("data:{mime};base64,{data}")}
                                }));
                            }
                            ToolResultContent::Json { .. } => {
                                return Err(HarnessError::Other(
                                    "unsupported OpenAI-compatible structured tool result".into(),
                                ));
                            }
                        }
                    }
                    tool_results.push(json!({
                        "role":"tool", "tool_call_id":id, "content":body
                    }));
                }
                Some("thinking") => {
                    if block.get("reasoning_content").and_then(Value::as_bool) == Some(true) {
                        reasoning_content
                            .push_str(block.get("thinking").and_then(Value::as_str).unwrap_or(""));
                    }
                }
                // `fallback` marks where Anthropic's refusal fallback took
                // over; it carries no content another provider could use.
                Some("redacted_thinking" | "reasoning_encrypted" | "fallback") => {}
                other => {
                    return Err(HarnessError::Other(format!(
                        "unsupported OpenAI-compatible content block `{}`",
                        other.unwrap_or("")
                    )));
                }
            }
        }
        if !tool_results.is_empty() {
            if message.role != "user" || !tool_calls.is_empty() {
                return Err(HarnessError::Other(
                    "OpenAI-compatible tool results must be in a user turn without tool calls"
                        .into(),
                ));
            }
            if !text.is_empty() || !user_images.is_empty() {
                if user_images.is_empty() {
                    result_batch.push(json!({"role":"user", "content":text}));
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type":"text", "text":text}));
                    }
                    parts.extend(user_images);
                    result_batch.push(json!({"role":"user", "content":parts}));
                }
            }
            result_batch.extend(tool_results);
            continue;
        }
        append_tool_results(&mut output, &mut result_batch, &mut screenshots);
        let content_value = if !user_images.is_empty() {
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(json!({"type":"text", "text":text}));
            }
            parts.extend(user_images);
            Value::Array(parts)
        } else if text.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        };
        let mut message_json = json!({"role": message.role, "content": content_value});
        if !tool_calls.is_empty() {
            if message.role == "assistant" && !reasoning_content.is_empty() {
                message_json["reasoning_content"] = Value::String(reasoning_content);
            }
            message_json["tool_calls"] = Value::Array(tool_calls);
        }
        output.push(message_json);
    }
    append_tool_results(&mut output, &mut result_batch, &mut screenshots);
    Ok(output)
}

fn convert_user_image(block: &Value) -> Result<Value> {
    let source = block
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            HarnessError::Other("OpenAI-compatible user image source must be an object".into())
        })?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return Err(HarnessError::Other(
            "OpenAI-compatible user image source must be base64".into(),
        ));
    }
    let media_type = match source.get("media_type").and_then(Value::as_str) {
        Some(mt @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")) => mt,
        Some("image/jpg") => "image/jpeg",
        _ => {
            return Err(HarnessError::Other(
                "OpenAI-compatible user image media_type must be png, jpeg, gif, or webp".into(),
            ))
        }
    };
    let data = source
        .get("data")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HarnessError::Other("OpenAI-compatible user image data must be non-empty".into())
        })?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| {
            HarnessError::Other("OpenAI-compatible user image data is invalid base64".into())
        })?;
    Ok(json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{media_type};base64,{data}") }
    }))
}

fn append_tool_results(
    output: &mut Vec<Value>,
    batch: &mut Vec<Value>,
    screenshots: &mut Vec<Value>,
) {
    if screenshots.is_empty() {
        output.append(batch);
        return;
    }
    // Chat Completions tool messages carry text. Every parallel call must be
    // answered before a user message can supply their labeled screenshots.
    let mut content = Vec::new();
    for message in batch.drain(..) {
        if message["role"] == "tool" {
            output.push(message);
        } else {
            content.push(json!({"type":"text", "text":message["content"]}));
        }
    }
    content.append(screenshots);
    output.push(json!({"role":"user", "content":content}));
}

/// Saturate rather than wrap. A provider that reports a nonsense token count
/// should show as an implausibly large one, not as a small one.
fn bounded_u32(value: u64) -> u32 {
    value.min(u64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZpVYAAAAASUVORK5CYII=";

    fn screenshot() -> Value {
        json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":PNG}})
    }

    #[tokio::test]
    async fn request_waiting_for_response_headers_has_a_deadline() {
        let request =
            std::future::pending::<std::result::Result<reqwest::Response, reqwest::Error>>();
        let error = wait_for_response_headers(request, Duration::from_millis(1))
            .await
            .unwrap_err();

        assert!(matches!(error, HarnessError::ResponseTimeout { .. }));
        assert!(
            error.is_transient(),
            "nothing streamed yet, so a retry is safe"
        );
    }

    #[test]
    fn local_servers_get_a_longer_header_deadline() {
        let timeout = |url: &str| {
            OpenAiCompatibleClient::new("k".into(), url)
                .unwrap()
                .headers_timeout
        };
        for local in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:1234/v1",
            "http://192.168.1.20:8080/v1",
            "http://[::1]:8080/v1",
            "http://gpu-box.local/v1",
            "http://100.101.102.103:11434/v1",
            "http://host.docker.internal:11434/v1",
            "http://[::ffff:127.0.0.1]:8080/v1",
        ] {
            assert_eq!(timeout(local), LOCAL_RESPONSE_HEADERS_TIMEOUT, "{local}");
        }
        assert_eq!(
            timeout("https://openrouter.ai/api/v1"),
            RESPONSE_HEADERS_TIMEOUT
        );
    }

    #[test]
    fn a_broken_stream_keeps_only_its_visible_text() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};
        accumulator
            .push(
                &json!({ "choices": [{ "delta": {
                    "content": "Half an answer",
                    "tool_calls": [{ "index": 0, "id": "call-1",
                        "function": { "name": "read", "arguments": "{\"pa" } }]
                } }] }),
                &mut sink,
            )
            .unwrap();
        let partial = accumulator.salvage(None).unwrap();
        assert_eq!(
            partial.stop_reason.as_deref(),
            Some(super::super::STREAM_INTERRUPTED)
        );
        assert_eq!(
            partial.content,
            [json!({"type":"text","text":"Half an answer"})]
        );

        let mut nothing_visible = OpenAiAccumulator::default();
        nothing_visible
            .push(
                &json!({ "choices": [{ "delta": { "reasoning": "thinking" } }] }),
                &mut sink,
            )
            .unwrap();
        assert!(nothing_visible.salvage(None).is_none());
    }

    fn usage_of(usage: Value) -> Usage {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};
        accumulator
            .push(&json!({ "usage": usage, "choices": [] }), &mut sink)
            .unwrap();
        assert!(accumulator.usage_available);
        accumulator.usage
    }

    #[test]
    fn cached_prompt_tokens_are_split_out_of_the_prompt_total() {
        // `cached_tokens` is a subset of `prompt_tokens` on the wire; counting
        // it in both columns would double the prompt and report a zero hit
        // rate on a provider whose cache is working perfectly well.
        let usage = usage_of(json!({
            "prompt_tokens": 10_000,
            "completion_tokens": 250,
            "prompt_tokens_details": { "cached_tokens": 8_000 },
        }));
        assert_eq!(usage.input_tokens, 2_000);
        assert_eq!(usage.cache_read_input_tokens, 8_000);
        assert_eq!(usage.output_tokens, 250);
    }

    #[test]
    fn deepseek_cache_hit_tokens_are_split_out_of_the_prompt_total() {
        // DeepSeek reports cache usage as top-level fields rather than the
        // nested `prompt_tokens_details.cached_tokens` shape used by OpenAI.
        let usage = usage_of(json!({
            "prompt_tokens": 10_000,
            "prompt_cache_hit_tokens": 8_000,
            "prompt_cache_miss_tokens": 2_000,
            "completion_tokens": 250,
        }));
        assert_eq!(usage.input_tokens, 2_000);
        assert_eq!(usage.cache_read_input_tokens, 8_000);
        assert_eq!(usage.output_tokens, 250);
    }

    #[test]
    fn an_endpoint_that_reports_no_cache_detail_is_all_fresh_input() {
        let usage = usage_of(json!({ "prompt_tokens": 900, "completion_tokens": 10 }));
        assert_eq!(usage.input_tokens, 900);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }

    /// More cached than prompt is not physical, but it must not underflow into
    /// four billion fresh input tokens either.
    #[test]
    fn an_impossible_cached_figure_is_clamped_to_the_prompt() {
        let usage = usage_of(json!({
            "prompt_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 900 },
        }));
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.cache_read_input_tokens, 100);
    }

    #[test]
    fn reads_standard_rate_limit_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-ratelimit-limit-requests",
            reqwest::header::HeaderValue::from_static("500"),
        );
        headers.insert(
            "x-ratelimit-remaining-requests",
            reqwest::header::HeaderValue::from_static("499"),
        );
        headers.insert(
            "x-ratelimit-limit-tokens",
            reqwest::header::HeaderValue::from_static("100000"),
        );
        headers.insert(
            "x-ratelimit-remaining-tokens",
            reqwest::header::HeaderValue::from_static("99000"),
        );

        let limits = rate_limits_from_headers(&headers).expect("limits");
        assert_eq!(limits.requests_limit, Some(500));
        assert_eq!(limits.requests_remaining, Some(499));
        assert_eq!(limits.tokens_limit, Some(100_000));
        assert_eq!(limits.tokens_remaining, Some(99_000));
    }

    #[test]
    fn converts_parallel_tools_and_results() {
        let messages = vec![
            Message::assistant(vec![
                json!({"type":"tool_use","id":"a","name":"read","input":{"path":"a"}}),
                json!({"type":"tool_use","id":"b","name":"read","input":{"path":"b"}}),
            ]),
            Message::user_blocks(vec![
                json!({"type":"tool_result","tool_use_id":"a","content":"A"}),
                json!({"type":"tool_result","tool_use_id":"b","content":"B"}),
            ]),
        ];
        let converted = convert_messages(Some("system"), &messages).unwrap();
        assert_eq!(converted[0]["role"], "system");
        assert_eq!(converted[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(converted[2]["role"], "tool");
        assert_eq!(converted[3]["tool_call_id"], "b");
    }

    /// A chat moved here after Anthropic's refusal fallback served a turn
    /// still converts: the marker block carries nothing and is dropped.
    #[test]
    fn a_fallback_marker_in_history_is_dropped_not_rejected() {
        let messages = vec![
            Message::user_text("hi"),
            Message::assistant(vec![
                json!({"type":"fallback","from":{"model":"claude-opus-5-5"},"to":{"model":"claude-opus-4-8"}}),
                json!({"type":"text","text":"hello"}),
            ]),
        ];
        let converted = convert_messages(None, &messages).unwrap();
        assert_eq!(converted[1]["role"], "assistant");
        assert_eq!(converted[1]["content"], "hello");
    }

    #[test]
    fn png_results_follow_all_parallel_tool_replies_including_split_turns() {
        for split in [false, true] {
            let results = vec![
                json!({"type":"text", "text":"review these"}),
                json!({"type":"tool_result", "tool_use_id":"a", "content":"A\n"}),
                json!({"type":"tool_result", "tool_use_id":"b", "content":[
                    {"type":"text", "text":"before\n"}, screenshot(), {"type":"text", "text":"after"}
                ]}),
                json!({"type":"tool_result", "tool_use_id":"c", "content":[screenshot()]}),
            ];
            let mut messages = vec![Message::assistant(vec![
                json!({"type":"text", "text":"previewing"}),
                json!({"type":"tool_use", "id":"a", "name":"read", "input":{}}),
                json!({"type":"tool_use", "id":"b", "name":"html_preview", "input":{}}),
                json!({"type":"tool_use", "id":"c", "name":"html_preview", "input":{}}),
            ])];
            if split {
                messages.push(Message::user_blocks(results[..3].to_vec()));
                messages.push(Message::user_blocks(results[3..].to_vec()));
            } else {
                messages.push(Message::user_blocks(results));
            }
            messages.push(Message::assistant(vec![
                json!({"type":"text", "text":"reviewed"}),
            ]));

            let wire = convert_messages(None, &messages).unwrap();
            assert_eq!(wire.len(), 6, "split={split}");
            assert_eq!(wire[0]["tool_calls"].as_array().unwrap().len(), 3);
            assert_eq!(
                &wire[1..4],
                &[
                    json!({"role":"tool", "tool_call_id":"a", "content":"A\n"}),
                    json!({"role":"tool", "tool_call_id":"b", "content":"before\nafter"}),
                    json!({"role":"tool", "tool_call_id":"c", "content":""}),
                ]
            );
            assert_eq!(
                wire[4],
                json!({"role":"user", "content":[
                    {"type":"text", "text":"review these"},
                    {"type":"text", "text":"Screenshot from tool call b:"},
                    {"type":"image_url", "image_url":{"url":format!("data:image/png;base64,{PNG}")}},
                    {"type":"text", "text":"Screenshot from tool call c:"},
                    {"type":"image_url", "image_url":{"url":format!("data:image/png;base64,{PNG}")}}
                ]})
            );
            assert_eq!(wire[5], json!({"role":"assistant", "content":"reviewed"}));
        }
    }

    #[test]
    fn text_only_history_keeps_its_exact_chat_completions_wire_shape() {
        let messages = vec![
            Message::user_blocks(vec![json!({"type":"text", "text":"hello\n"})]),
            Message::assistant(vec![
                json!({"type":"thinking", "thinking":"private", "signature":"sig"}),
                json!({"type":"text", "text":"reading"}),
                json!({"type":"tool_use", "id":"a", "name":"read", "input":{"path":"a"}}),
                json!({"type":"tool_use", "id":"b", "name":"read", "input":{"path":"b"}}),
            ]),
            Message::user_blocks(vec![
                json!({"type":"text", "text":"context"}),
                json!({"type":"tool_result", "tool_use_id":"a", "content":"{\"ok\":true}\n"}),
            ]),
            Message::user_blocks(vec![
                json!({"type":"tool_result", "tool_use_id":"b", "content":""}),
            ]),
            Message::assistant(vec![json!({"type":"text", "text":"done"})]),
        ];
        let expected = json!([
            {"role":"system", "content":"system"},
            {"role":"user", "content":"hello\n"},
            {"role":"assistant", "content":"reading", "tool_calls":[
                {"id":"a", "type":"function", "function":{"name":"read", "arguments":"{\"path\":\"a\"}"}},
                {"id":"b", "type":"function", "function":{"name":"read", "arguments":"{\"path\":\"b\"}"}}
            ]},
            {"role":"user", "content":"context"},
            {"role":"tool", "tool_call_id":"a", "content":"{\"ok\":true}\n"},
            {"role":"tool", "tool_call_id":"b", "content":""},
            {"role":"assistant", "content":"done"}
        ]);
        let wire = convert_messages(Some("system"), &messages).unwrap();
        assert_eq!(
            serde_json::to_vec(&wire).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }

    #[test]
    fn nested_text_tool_results_concatenate_without_stringifying_the_array() {
        let messages = vec![Message::user_blocks(vec![json!({
            "type":"tool_result", "tool_use_id":"a", "content":[
                {"type":"text", "text":"first\n"}, {"type":"text", "text":""}, {"type":"text", "text":"last"}
            ]
        })])];
        assert_eq!(
            convert_messages(None, &messages).unwrap(),
            vec![json!({"role":"tool", "tool_call_id":"a", "content":"first\nlast"})]
        );
    }

    #[test]
    fn unsupported_or_malformed_screenshots_fail_before_a_request() {
        for block in [
            json!({"type":"tool_result", "tool_use_id":"", "content":[screenshot()]}),
            json!({"type":"tool_result", "tool_use_id":"a", "content":[{"type":"document"}]}),
            json!({"type":"tool_result", "tool_use_id":"a", "content":[{"type":"text", "text":42}]}),
            json!({"type":"tool_result", "tool_use_id":"a", "content":[{"type":"image", "source":{"type":"url"}}]}),
            json!({"type":"tool_result", "tool_use_id":"a", "content":[{"type":"image", "source":{"type":"base64", "media_type":"image/jpeg", "data":PNG}}]}),
            json!({"type":"tool_result", "tool_use_id":"a", "content":[{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"invalid"}}]}),
            json!({"type":"document"}),
        ] {
            let error = convert_messages(None, &[Message::user_blocks(vec![block])]).unwrap_err();
            assert!(matches!(error, HarnessError::Other(_)));
            assert!(error.to_string().contains("OpenAI-compatible"), "{error}");
        }
    }

    #[test]
    fn user_image_attachments_and_reasoning_content_round_trip_on_wire() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut thinking_chunks = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::Thinking(chunk) = event {
                thinking_chunks.push(chunk.to_string());
            }
        };
        accumulator
            .push(
                &json!({"choices":[{"delta":{"reasoning_content":"step 1; "}}]}),
                &mut sink,
            )
            .unwrap();
        accumulator
            .push(
                &json!({"choices":[{"delta":{"reasoning_content":"step 2","tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]},"finish_reason":"tool_calls"}]}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(thinking_chunks, vec!["step 1; ", "step 2"]);
        let completion = accumulator.finish(None).unwrap();

        let messages = vec![
            Message::user_blocks(vec![
                json!({"type":"text", "text":"check image"}),
                screenshot(),
            ]),
            Message::assistant(completion.content),
        ];
        let wire = convert_messages(None, &messages).unwrap();
        assert_eq!(
            wire[0],
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "check image"},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
                ]
            })
        );
        assert_eq!(wire[1]["reasoning_content"], "step 1; step 2");
        assert_eq!(wire[1]["tool_calls"][0]["id"], "c1");

        assert!(prefers_completion_cap_field("o3-mini"));
        assert!(prefers_completion_cap_field("openai/gpt-5.6-sol"));
        assert!(!prefers_completion_cap_field("deepseek-reasoner"));
    }

    #[test]
    fn accumulates_tool_call_fragments_and_usage() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut events = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ToolCallStart { name, .. } = event {
                events.push(name.to_string());
            }
        };
        accumulator.push(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_","function":{"name":"read","arguments":"{\"path\":\""}}]}}]}), &mut sink).unwrap();
        accumulator.push(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"README.md\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}), &mut sink).unwrap();
        let completion = accumulator.finish(None).unwrap();
        assert_eq!(events, vec!["read"]);
        assert_eq!(completion.stop_reason.as_deref(), Some("tool_use"));
        assert!(completion.usage_available);
        assert_eq!(completion.content[0]["input"]["path"], "README.md");
    }

    /// The endpoint's own statement of which model ran.
    ///
    /// Zest used to drop this, so it could only ever report the model it had
    /// *asked* for — which is not evidence. Asking the model itself is worse:
    /// it guesses.
    #[test]
    fn records_the_model_the_endpoint_says_it_used() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};
        accumulator
            .push(
                &json!({"model":"deepseek-v4-flash","choices":[{"delta":{"content":"hi"}}]}),
                &mut sink,
            )
            .unwrap();
        // Later chunks repeat it; the first answer stands.
        accumulator
            .push(
                &json!({"model":"deepseek-v4-flash","choices":[{"delta":{},"finish_reason":"stop"}]}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(
            accumulator.finish(None).unwrap().served_model.as_deref(),
            Some("deepseek-v4-flash")
        );
    }

    #[test]
    fn a_silent_endpoint_reports_nothing_rather_than_agreement() {
        // No `model` field must not be read as "served what you asked for".
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};
        accumulator
            .push(&json!({"choices":[{"delta":{"content":"hi"}}]}), &mut sink)
            .unwrap();
        assert_eq!(accumulator.finish(None).unwrap().served_model, None);

        // An empty string is silence too, not a model named "".
        let mut blank = OpenAiAccumulator::default();
        blank
            .push(&json!({"model":"  ","choices":[{"delta":{}}]}), &mut sink)
            .unwrap();
        assert_eq!(blank.finish(None).unwrap().served_model, None);
    }

    #[test]
    fn malformed_tool_arguments_stay_text_instead_of_becoming_an_empty_object() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};
        accumulator
            .push(
                &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{"}}]}}]}),
                &mut sink,
            )
            .unwrap();

        let completion = accumulator.finish(None).unwrap();
        assert_eq!(completion.content[0]["input"], json!("{"));
    }

    #[test]
    fn null_tool_arguments_are_rejected() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};

        let result = accumulator.push(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":null}}]}}]}),
            &mut sink,
        );

        assert!(matches!(
            result,
            Err(HarnessError::Stream { kind, .. }) if kind == "malformed_tool_input"
        ));
    }

    #[test]
    fn keepalive_events_do_not_count_as_stream_progress() {
        let mut accumulator = OpenAiAccumulator::default();
        let mut sink = |_: StreamEvent<'_>| {};

        assert!(!accumulator
            .push(&json!({"choices": []}), &mut sink)
            .unwrap());
        assert!(!accumulator
            .push(&json!({"choices": [{"delta": {"content": ""}}]}), &mut sink)
            .unwrap());
        assert!(accumulator
            .push(
                &json!({"choices": [{"delta": {"content": "hello"}}]}),
                &mut sink
            )
            .unwrap());
    }

    #[test]
    fn empty_or_missing_tool_arguments_stay_empty_text() {
        for arguments in [None, Some("")] {
            let mut accumulator = OpenAiAccumulator::default();
            let mut sink = |_: StreamEvent<'_>| {};
            let mut function = serde_json::Map::new();
            function.insert("name".into(), json!("read_file"));
            if let Some(arguments) = arguments {
                function.insert("arguments".into(), json!(arguments));
            }
            accumulator
                .push(
                    &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":function}]}}]}),
                    &mut sink,
                )
                .unwrap();

            let completion = accumulator.finish(None).unwrap();
            assert_eq!(completion.content[0]["input"], json!(""));
        }
    }
}
