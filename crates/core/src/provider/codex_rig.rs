//! The ChatGPT Codex turn, served through Rig.
//!
//! This adapter uses `rig_core::providers::chatgpt`. The registered ChatGPT
//! provider uses [`super::codex_oauth`] to retain Responses item IDs and
//! encrypted reasoning across tool rounds.
//!
//! # Zest keeps the credentials
//!
//! Rig can run the whole OAuth device flow, persist tokens to a file of its
//! own, and read the token, account id, base URL, instructions and caller
//! identity from `CHATGPT_*` environment variables. Zest uses none of that: the
//! session lives in the OS credential manager and
//! [`crate::codex_oauth::refresh_and_store`] owns the refresh. Rig is handed an
//! already-valid access token and account id through
//! [`OpenAIConfig::with_key`], which reads no environment variable, and the
//! environment readers (`from_env`) are never called. One credential store, one
//! refresh path, and no second copy of a bearer token on disk.
//!
//! # The model id is Zest's, not Rig's
//!
//! Rig exposes model constants (`gpt-5.3-codex` and friends) that lag Zest's
//! catalogue. `responses` takes any string, so
//! [`crate::provider::CODEX_KNOWN_MODELS`] stays the source of truth and the id
//! is passed straight through. Adopting Rig's constants would silently narrow
//! the picker to a stale list.
//!
//! # Zest's own transport
//!
//! Rig sends through any [`HttpClientExt`]. Zest hands it [`ZestHttp`], a plain
//! reqwest client from this crate's own dependency, instead of enabling Rig's
//! `reqwest` feature: no second HTTP stack and no process-wide client of Rig's,
//! and a transport failure stays the owned `reqwest::Error` that retry
//! classifies.

use futures_util::{StreamExt, TryStreamExt};
use rig_core::completion::{AssistantContent, CompletionRequest, Message as RigMessage};
use rig_core::http_client::{
    self, Bytes, HttpClientExt, LazyBody, MultipartForm, Request, Response, StreamingResponse,
};
use rig_core::providers::chatgpt;
use rig_core::providers::openai::{OpenAI, OpenAIConfig};
use rig_core::streaming::{Item, StreamEvent as RigEvent};
use rig_core::wasm_compat::WasmCompatSend;
use rig_core::ProviderError;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::rig_convert::{from_rig_content, to_rig_history, to_rig_tools};
use super::{Completion, StreamEvent, TurnRequest, STREAM_INTERRUPTED};
use crate::anthropic::types::Usage;
use crate::cancel::wait_cancel;
use crate::codex_oauth::CodexOAuthSession;
use crate::error::{HarnessError, Result};
use crate::retry::{self, AttemptError, RetryPolicy};

const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Run one turn and stream it back as Zest events.
///
/// `session` must already be refreshed; this function does not renew it. The
/// caller holds the credential store and is the only place that should write
/// to it.
pub async fn stream_turn(
    session: &CodexOAuthSession,
    req: &TurnRequest,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Result<Completion> {
    let mut attempt = CodexAttempt { session, req };
    retry::run_with_retry(
        &RetryPolicy::default(),
        &mut attempt,
        on_event,
        req.cancel.as_ref(),
    )
    .await
}

struct CodexAttempt<'c> {
    session: &'c CodexOAuthSession,
    req: &'c TurnRequest,
}

#[async_trait::async_trait]
impl retry::Attempt for CodexAttempt<'_> {
    async fn run(
        &mut self,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> std::result::Result<Completion, AttemptError> {
        try_once(self.session, self.req, on_event).await
    }
}

/// One request and its stream. Fails with nothing streamed, or returns the
/// text that streamed before a retryable failure.
async fn try_once(
    session: &CodexOAuthSession,
    req: &TurnRequest,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> std::result::Result<Completion, AttemptError> {
    let mut streamed_text = String::new();
    let result = {
        let mut tracking = |event: StreamEvent<'_>| {
            if let StreamEvent::Text(text) = &event {
                streamed_text.push_str(text);
            }
            on_event(event);
        };
        let client = chatgpt_client(session, ZestHttp(reqwest::Client::new()));
        stream_once(&client, req, &mut tracking).await
    };
    match result {
        Ok(completion) => Ok(completion),
        Err((error, retry_after)) => {
            if error.is_retryable_stream_failure() && !streamed_text.trim().is_empty() {
                return Ok(Completion {
                    content: vec![json!({ "type": "text", "text": streamed_text })],
                    stop_reason: Some(STREAM_INTERRUPTED.into()),
                    usage: Usage::default(),
                    usage_available: false,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                });
            }
            Err((error, retry_after))
        }
    }
}

/// The ChatGPT client for `session`, sending through `http`.
///
/// Every credential and identity field is set here from Zest's own values;
/// nothing is read from the environment.
fn chatgpt_client(session: &CodexOAuthSession, http: impl HttpClientExt + 'static) -> OpenAI {
    let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, session.access_token.clone())
        .with_account_id(session.account_id.clone());
    if let Some(identity) = config.identity.as_mut() {
        identity.originator = crate::codex_oauth::ORIGINATOR.to_owned();
    }
    config.connect(http)
}

/// Rig's error as Zest's, keeping what retry needs: the HTTP status, the
/// server's `retry-after`, and whether the request reached a server at all.
fn from_rig_error(error: ProviderError) -> AttemptError {
    match error {
        ProviderError::ProviderResponse(resp)
        | ProviderError::InvalidAuthentication(resp)
        | ProviderError::CacheExpired { response: resp, .. } => {
            let retry_after = resp
                .headers
                .as_ref()
                .and_then(retry::retry_after_from_headers);
            let status = resp
                .status
                .map(|status| status.as_u16())
                .or_else(|| json_error_status(&resp.body))
                .unwrap_or(400);
            (
                HarnessError::Api {
                    status,
                    body: resp.body,
                },
                retry_after,
            )
        }
        // The stream is dropped before its error is mapped, so this error is
        // normally the only owner and the `reqwest::Error` inside comes out
        // whole. A shared one can only be described.
        ProviderError::Http(error) => match Arc::try_unwrap(error) {
            Ok(error) => from_http_error(error),
            Err(shared) => (
                HarnessError::Other(format!("ChatGPT stream: {shared}")),
                None,
            ),
        },
        // The reply ended before the provider's terminal event.
        ProviderError::Truncated => (HarnessError::PrematureEof, None),
        ProviderError::Stalled(_) => (HarnessError::StreamIdleTimeout, None),
        other => (
            HarnessError::Other(format!("ChatGPT stream: {other}")),
            None,
        ),
    }
}

fn from_http_error(error: http_client::Error) -> AttemptError {
    use rig_core::http_client::Error as HttpError;
    match error {
        HttpError::InvalidStatusCodeWithDetails {
            status,
            body,
            headers,
        } => (
            HarnessError::Api {
                status: status.as_u16(),
                body,
            },
            retry::retry_after_from_headers(&headers),
        ),
        HttpError::StreamEnded => (HarnessError::PrematureEof, None),
        HttpError::Instance(inner) => match inner.downcast::<reqwest::Error>() {
            Ok(error) => (HarnessError::Http(*error), None),
            Err(inner) => (
                HarnessError::Other(format!("ChatGPT stream: {inner}")),
                None,
            ),
        },
        other => (
            HarnessError::Other(format!("ChatGPT stream: {other}")),
            None,
        ),
    }
}

fn json_error_status(body: &str) -> Option<u16> {
    let value: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let status = value.get("status").and_then(serde_json::Value::as_u64)?;
    u16::try_from(status).ok()
}

/// The Rig request for `req`.
///
/// Reasoning is left out of the history. Rig 0.42 dropped Zest's reasoning
/// from the Responses input (it carries no item id), and Rig 0.46 would send it
/// as assistant text instead, so removing it here keeps the request the same.
fn build_request(req: &TurnRequest) -> Result<CompletionRequest> {
    let (preamble, history) = to_rig_history(req.system.as_ref(), &req.messages)
        .map_err(|error| HarnessError::Other(error.to_string()))?;
    let mut history = without_reasoning(history);
    let prompt = history
        .pop()
        .ok_or_else(|| HarnessError::Other("ChatGPT request has no messages".into()))?;

    let mut request = CompletionRequest::new(prompt)
        .messages(history)
        .max_tokens(u64::from(req.max_tokens));
    if let Some(preamble) = preamble {
        request = request.preamble(preamble);
    }
    // A turn that may not call tools sends no tool list. Unlike Anthropic there
    // is no prompt-prefix cache to keep aligned here, so shipping schemas the
    // model is forbidden to use would be pure cost.
    if req.allow_tool_use {
        let tools =
            to_rig_tools(&req.tools).map_err(|error| HarnessError::Other(error.to_string()))?;
        request = request.tools(tools);
    }
    // `reasoning.effort` alone. Rig's typed `reasoning` option would also add
    // a summary setting the request never asked for.
    if let Some(effort) = req.effort.as_ref().filter(|effort| !effort.is_empty()) {
        request = request.additional_params(json!({ "reasoning": { "effort": effort } }));
    }
    Ok(request)
}

fn without_reasoning(history: Vec<RigMessage>) -> Vec<RigMessage> {
    history
        .into_iter()
        .filter_map(|message| match message {
            RigMessage::Assistant(mut turn) => {
                turn.content
                    .retain(|block| !matches!(block, AssistantContent::Reasoning(_)));
                (!turn.content.is_empty()).then_some(RigMessage::Assistant(turn))
            }
            other => Some(other),
        })
        .collect()
}

async fn stream_once(
    client: &OpenAI,
    req: &TurnRequest,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> std::result::Result<Completion, AttemptError> {
    let request = build_request(req).map_err(|error| (error, None))?;
    // Nothing is sent until the stream is first polled, so the idle timer
    // below covers opening the connection as well.
    let mut stream = client
        .responses(req.model.clone())
        .stream(request)
        .map_err(from_rig_error)?;

    let mut last_progress = tokio::time::Instant::now();
    loop {
        let idle_remaining = STREAM_IDLE_TIMEOUT.saturating_sub(last_progress.elapsed());
        if idle_remaining.is_zero() {
            return Err((HarnessError::StreamIdleTimeout, None));
        }
        let next = tokio::select! {
            biased;
            _ = wait_cancel(req.cancel.as_ref()) => return Err((HarnessError::Cancelled, None)),
            next = stream.next() => next,
            _ = tokio::time::sleep(idle_remaining) => {
                return Err((HarnessError::StreamIdleTimeout, None));
            }
        };
        let Some(item) = next else { break };
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                drop(stream);
                return Err(from_rig_error(error));
            }
        };

        match item {
            Item::Event(RigEvent::Text { text, .. }) => {
                if !text.is_empty() {
                    last_progress = tokio::time::Instant::now();
                    on_event(StreamEvent::Text(&text));
                }
            }
            Item::Event(RigEvent::Reasoning { text, .. }) => {
                if !text.is_empty() {
                    last_progress = tokio::time::Instant::now();
                    on_event(StreamEvent::Thinking(&text));
                }
            }
            // The completed call is where the provider-issued id lands, and the
            // UI row has to carry that id: `agent.rs` matches the tool result
            // against it and so does the next request.
            Item::Event(RigEvent::End {
                content: AssistantContent::ToolCall(call),
                ..
            }) => {
                last_progress = tokio::time::Instant::now();
                let id = call.id.wire();
                on_event(StreamEvent::ToolCallStart {
                    name: call.function.name.as_str(),
                    id: &id,
                });
            }
            // A finished text or reasoning part restates what its deltas
            // already streamed, and the aggregated response applies it.
            // Emitting here would duplicate that text. Opening a part and
            // partial tool arguments have nothing to show yet: the UI row
            // opens on the completed call.
            Item::Event(
                RigEvent::End { .. } | RigEvent::Start { .. } | RigEvent::Arguments { .. },
            ) => {
                last_progress = tokio::time::Instant::now();
            }
            // A provider-native item Rig does not model. It is deliberately not
            // added to the accumulated turn, so there is nothing to persist.
            Item::Unknown(_) => {}
        }
    }

    // The provider's terminal record is what ends the reply. Without it Rig
    // reports the reply truncated rather than inventing a finished turn.
    let finished = stream.finish().await;
    ensure_final_record(!matches!(finished, Err(ProviderError::Truncated)))
        .map_err(|error| (error, None))?;
    let response = finished.map_err(from_rig_error)?;

    let content = from_rig_content(&response.choice);
    if content.is_empty() {
        return Err((
            HarnessError::Other("ChatGPT stream returned no assistant content".into()),
            None,
        ));
    }

    // `agent.rs` drives its loop off this: `tool_use` means run the tools and
    // come back, anything else ends the turn. A provider that reported no
    // finish reason but did ask for a tool must still say so.
    let stop_reason = match response.finish_reason().as_ref().map(stop_reason_of) {
        Some(reason) => Some(reason),
        None if content
            .iter()
            .any(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("tool_use")) =>
        {
            Some("tool_use".to_string())
        }
        None => Some("end_turn".to_string()),
    };

    Ok(Completion {
        content,
        stop_reason,
        usage: map_usage(&response.usage),
        usage_available: true,
        limits: None,
        served_model: response.model().map(str::to_owned),
        provider_session: None,
    })
}

fn ensure_final_record(saw_final: bool) -> Result<()> {
    if saw_final {
        Ok(())
    } else {
        Err(HarnessError::PrematureEof)
    }
}

/// Rig's finish reason as the `stop_reason` string `agent.rs` matches on.
fn stop_reason_of(reason: &rig_core::completion::FinishReason) -> String {
    use rig_core::completion::FinishReason;
    match reason {
        FinishReason::ToolCalls => "tool_use".to_string(),
        FinishReason::Length => "max_tokens".to_string(),
        FinishReason::ContentFilter => "refusal".to_string(),
        // `Stop` and anything Rig adds later both mean "the turn is over", which
        // is what `end_turn` tells the agent loop.
        _ => "end_turn".to_string(),
    }
}

/// Rig's usage as Zest's.
///
/// The Responses backend reports a cached-token count inside its input total,
/// the same convention the hand-rolled client normalized. Zest's
/// [`Usage::prompt_tokens`] sums the columns, so the cached share is subtracted
/// out of `input_tokens` rather than counted twice. A counter the provider did
/// not report counts as zero.
fn map_usage(usage: &rig_core::completion::Usage) -> Usage {
    let count = |tokens: Option<u64>| u32::try_from(tokens.unwrap_or(0)).unwrap_or(u32::MAX);
    let cached = count(usage.cached_input_tokens);
    let input = count(usage.input_tokens);
    Usage {
        input_tokens: input.saturating_sub(cached),
        output_tokens: count(usage.output_tokens),
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cached,
    }
}

/// Rig's HTTP transport, over a reqwest client of Zest's.
///
/// It sends what Rig built and hands back what the server answered. Rig itself
/// turns a non-success status into an error that keeps the status, body and
/// headers. A transport failure is wrapped whole, so [`from_rig_error`] can
/// recover the `reqwest::Error`.
#[derive(Clone)]
struct ZestHttp(reqwest::Client);

fn to_reqwest<T: Into<Bytes>>(request: Request<T>) -> reqwest::Result<reqwest::Request> {
    reqwest::Request::try_from(request.map(Into::<Bytes>::into))
}

/// `body` under the status, version and headers of `response`.
fn with_head<B>(response: &reqwest::Response, body: B) -> Response<B> {
    let mut out = Response::new(body);
    *out.status_mut() = response.status();
    *out.version_mut() = response.version();
    *out.headers_mut() = response.headers().clone();
    out
}

impl HttpClientExt for ZestHttp {
    fn send<T, U>(
        &self,
        req: Request<T>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        T: Into<Bytes>,
        T: WasmCompatSend,
        U: From<Bytes>,
        U: WasmCompatSend + 'static,
    {
        let client = self.0.clone();
        let request = to_reqwest(req);
        async move {
            let response = client
                .execute(request.map_err(http_client::Error::instance)?)
                .await
                .map_err(http_client::Error::instance)?;
            let head = with_head(&response, ());
            let body: LazyBody<U> = Box::pin(async move {
                response
                    .bytes()
                    .await
                    .map(U::from)
                    .map_err(http_client::Error::instance)
            });
            Ok(head.map(|()| body))
        }
    }

    fn send_multipart<U>(
        &self,
        _req: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        U: From<Bytes>,
        U: WasmCompatSend + 'static,
    {
        // Nothing Zest sends through Rig is multipart.
        std::future::ready(Err(http_client::Error::instance(std::io::Error::other(
            "Zest's Rig transport sends no multipart requests",
        ))))
    }

    fn send_streaming<T>(
        &self,
        req: Request<T>,
    ) -> impl Future<Output = http_client::Result<StreamingResponse>> + WasmCompatSend
    where
        T: Into<Bytes> + WasmCompatSend,
    {
        let client = self.0.clone();
        let request = to_reqwest(req);
        async move {
            let response = client
                .execute(request.map_err(http_client::Error::instance)?)
                .await
                .map_err(http_client::Error::instance)?;
            let head = with_head(&response, ());
            let body: http_client::BoxedStream = Box::pin(
                response
                    .bytes_stream()
                    .map_err(http_client::Error::instance),
            );
            Ok(head.map(|()| body))
        }
    }
}

/// A transport double for tests: it records each request and answers with a
/// canned event stream, so nothing reaches the network.
#[cfg(test)]
pub(super) mod capture {
    use super::*;
    use std::sync::Mutex;

    /// One request as Rig sent it.
    #[derive(Clone, Debug)]
    pub(in crate::provider) struct Sent {
        pub uri: String,
        pub headers: reqwest::header::HeaderMap,
        pub body: serde_json::Value,
    }

    #[derive(Clone, Default)]
    pub(in crate::provider) struct Capture {
        sent: Arc<Mutex<Vec<Sent>>>,
        reply: Arc<Vec<u8>>,
        rejection: Option<(reqwest::StatusCode, reqwest::header::HeaderMap)>,
    }

    impl Capture {
        /// A transport that answers every request with `events`, each one
        /// SSE `data:` frame.
        pub(in crate::provider) fn replying(events: &[serde_json::Value]) -> Self {
            let mut reply = Vec::new();
            for event in events {
                reply.extend_from_slice(format!("data: {event}\n\n").as_bytes());
            }
            Self {
                sent: Arc::default(),
                reply: Arc::new(reply),
                rejection: None,
            }
        }

        /// A transport whose server answers every request with `status`,
        /// `headers` and `body`.
        pub(in crate::provider) fn rejecting(
            status: reqwest::StatusCode,
            headers: reqwest::header::HeaderMap,
            body: &str,
        ) -> Self {
            Self {
                sent: Arc::default(),
                reply: Arc::new(body.as_bytes().to_vec()),
                rejection: Some((status, headers)),
            }
        }

        pub(in crate::provider) fn sent(&self) -> Vec<Sent> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl HttpClientExt for Capture {
        fn send<T, U>(
            &self,
            _req: Request<T>,
        ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
        where
            T: Into<Bytes>,
            T: WasmCompatSend,
            U: From<Bytes>,
            U: WasmCompatSend + 'static,
        {
            std::future::ready(Err(http_client::Error::StreamEnded))
        }

        fn send_multipart<U>(
            &self,
            _req: Request<MultipartForm>,
        ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
        where
            U: From<Bytes>,
            U: WasmCompatSend + 'static,
        {
            std::future::ready(Err(http_client::Error::StreamEnded))
        }

        fn send_streaming<T>(
            &self,
            req: Request<T>,
        ) -> impl Future<Output = http_client::Result<StreamingResponse>> + WasmCompatSend
        where
            T: Into<Bytes> + WasmCompatSend,
        {
            let (parts, body) = req.into_parts();
            let body: Bytes = body.into();
            self.sent.lock().unwrap().push(Sent {
                uri: parts.uri.to_string(),
                headers: parts.headers,
                body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
            });
            let reply = Bytes::from(self.reply.as_ref().clone());
            let stream: http_client::BoxedStream =
                Box::pin(futures_util::stream::iter([Ok(reply)]));
            let mut response = Response::new(stream);
            match &self.rejection {
                Some((status, headers)) => {
                    *response.status_mut() = *status;
                    *response.headers_mut() = headers.clone();
                }
                None => {
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        reqwest::header::HeaderValue::from_static("text/event-stream"),
                    );
                }
            }
            std::future::ready(Ok(response))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::capture::Capture;
    use super::*;
    use crate::anthropic::types::{Message, ToolDef};
    use crate::provider::SystemPrompt;

    fn session() -> CodexOAuthSession {
        CodexOAuthSession {
            access_token: "zest-access-token".into(),
            refresh_token: "zest-refresh-token".into(),
            id_token: None,
            account_id: "zest-account".into(),
            expires_at: i64::MAX,
        }
    }

    fn turn(messages: Vec<Message>) -> TurnRequest {
        TurnRequest {
            model: "gpt-zest-test".into(),
            system: Some(SystemPrompt::new("Be brief.")),
            messages,
            tools: vec![ToolDef {
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
                cache_control: None,
            }],
            allow_tool_use: true,
            max_tokens: 4096,
            effort: Some("high".into()),
            thinking: true,
            provider_session: None,
            interaction: None,
            cancel: None,
        }
    }

    fn hello() -> Vec<Message> {
        vec![Message::user_blocks(vec![
            json!({"type":"text","text":"hola"}),
        ])]
    }

    /// A finished Responses stream: one reasoning item, one message, usage.
    fn completed_reply() -> Vec<serde_json::Value> {
        vec![
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"pensando"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"pensando"}],"encrypted_content":"cifrado"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"content_index":0,"delta":"hola "}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"content_index":0,"delta":"mundo"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hola mundo","annotations":[]}]}}),
            json!({"type":"response.completed","response":{
                "id":"resp_1","status":"completed","model":"gpt-zest-served",
                "output":[
                    {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"pensando"}],"encrypted_content":"cifrado"},
                    {"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hola mundo","annotations":[]}]}
                ],
                "usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":7,"total_tokens":107}
            }}),
        ]
    }

    #[derive(Debug, PartialEq)]
    enum Seen {
        Text(String),
        Thinking(String),
        Tool(String, String),
    }

    async fn run(
        capture: &Capture,
        req: &TurnRequest,
    ) -> (std::result::Result<Completion, AttemptError>, Vec<Seen>) {
        let client = chatgpt_client(&session(), capture.clone());
        let mut seen = Vec::new();
        let result = stream_once(&client, req, &mut |event: StreamEvent<'_>| match event {
            StreamEvent::Text(text) => seen.push(Seen::Text(text.to_string())),
            StreamEvent::Thinking(text) => seen.push(Seen::Thinking(text.to_string())),
            StreamEvent::ToolCallStart { name, id } => {
                seen.push(Seen::Tool(name.to_string(), id.to_string()));
            }
            _ => {}
        })
        .await;
        (result, seen)
    }

    #[tokio::test]
    async fn a_rate_limit_status_from_rig_keeps_its_retry_after() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        let (error, retry_after) = from_rig_error(ProviderError::from_transport_error(
            rig_core::http_client::Error::InvalidStatusCodeWithDetails {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                body: "slow down".into(),
                headers,
            },
        ));
        assert!(matches!(error, HarnessError::Api { status: 429, .. }));
        assert_eq!(retry_after, Some(Duration::from_secs(7)));
    }

    #[test]
    fn a_stream_without_a_final_record_is_not_a_completed_turn() {
        assert!(matches!(
            ensure_final_record(false),
            Err(HarnessError::PrematureEof)
        ));
        assert!(ensure_final_record(true).is_ok());
    }

    #[test]
    fn a_provider_response_json_envelope_from_rig_surfaces_clean_message() {
        let body = r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The 'gpt-6-luna' model is not supported when using Codex with a ChatGPT account.","code":"model_not_found","subreason":"model_not_in_accessible_catalog"}}"#;
        let (error, retry_after) = from_rig_error(ProviderError::ProviderResponse(
            rig_core::ProviderResponseError::without_status(body),
        ));
        assert_eq!(retry_after, None);
        assert!(matches!(error, HarnessError::Api { status: 400, .. }));
        assert_eq!(
            error.turn_message(),
            "The 'gpt-6-luna' model is not supported when using Codex with a ChatGPT account."
        );
    }

    /// Zest's token, account id and originator are the ones on the wire, even
    /// with Rig's `CHATGPT_*` variables set to something else: the client is
    /// built from explicit values and never reads the environment.
    #[tokio::test]
    async fn the_request_carries_zests_credentials_not_the_environment() {
        let overrides = [
            ("CHATGPT_ACCESS_TOKEN", "env-token"),
            ("CHATGPT_ACCOUNT_ID", "env-account"),
            ("CHATGPT_API_BASE", "http://127.0.0.1:9/env"),
            ("OPENAI_CHATGPT_API_BASE", "http://127.0.0.1:9/env"),
            ("CHATGPT_DEFAULT_INSTRUCTIONS", "env instructions"),
            ("CHATGPT_ORIGINATOR", "env-originator"),
            ("CHATGPT_USER_AGENT", "env-agent"),
        ];
        for (name, value) in overrides {
            std::env::set_var(name, value);
        }
        let capture = Capture::replying(&completed_reply());
        let (result, _) = run(&capture, &turn(hello())).await;
        for (name, _) in overrides {
            std::env::remove_var(name);
        }
        result.expect("the canned reply completes");

        let sent = capture.sent();
        assert_eq!(sent.len(), 1);
        let header = |name: &str| {
            sent[0]
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            header("authorization").as_deref(),
            Some("Bearer zest-access-token")
        );
        assert_eq!(
            header("chatgpt-account-id").as_deref(),
            Some("zest-account")
        );
        assert_eq!(
            header("originator").as_deref(),
            Some(crate::codex_oauth::ORIGINATOR)
        );
        let agent = header("user-agent").unwrap_or_default();
        assert!(!agent.contains("env-agent"), "{agent}");
        assert!(
            sent[0]
                .uri
                .starts_with("https://chatgpt.com/backend-api/codex/"),
            "{}",
            sent[0].uri
        );
        let instructions = sent[0].body["instructions"].as_str().unwrap_or_default();
        assert!(!instructions.contains("env instructions"), "{instructions}");
        // Zest's model id, verbatim.
        assert_eq!(sent[0].body["model"], "gpt-zest-test");
    }

    /// The system prompt goes in `instructions` after the backend's own, the
    /// effort as `reasoning.effort` only, and the tools only when the turn may
    /// call them.
    #[tokio::test]
    async fn the_request_body_keeps_instructions_effort_and_tool_gating() {
        let capture = Capture::replying(&completed_reply());
        let (result, _) = run(&capture, &turn(hello())).await;
        result.expect("the canned reply completes");
        let body = &capture.sent()[0].body;
        let gateway = OpenAIConfig::with_key(&chatgpt::DIALECT, "")
            .instructions
            .expect("the ChatGPT backend has default instructions");
        assert_eq!(body["instructions"], format!("{gateway}\n\nBe brief."));
        assert_eq!(body["reasoning"], json!({"effort":"high"}));
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        // The backend takes no output cap, and returns the reasoning payload.
        assert!(body.get("max_output_tokens").is_none(), "{body}");
        assert!(
            body["include"]
                .as_array()
                .is_some_and(|include| include.contains(&json!("reasoning.encrypted_content"))),
            "{body}"
        );
        let input = body["input"].as_array().expect("input items");
        assert!(
            input.iter().all(|item| item["role"] != "system"),
            "the system prompt is not an input message: {input:?}"
        );

        let mut quiet = turn(hello());
        quiet.allow_tool_use = false;
        quiet.effort = None;
        let capture = Capture::replying(&completed_reply());
        let (result, _) = run(&capture, &quiet).await;
        result.expect("the canned reply completes");
        let body = &capture.sent()[0].body;
        assert!(body.get("tools").is_none(), "{body}");
        assert!(body.get("reasoning").is_none(), "{body}");
    }

    /// Reasoning streams as thinking deltas once, text as text deltas once,
    /// and the finished turn maps usage with the cached share taken out of the
    /// input count.
    #[tokio::test]
    async fn a_streamed_turn_maps_deltas_usage_and_content_without_duplicates() {
        let capture = Capture::replying(&completed_reply());
        let (result, seen) = run(&capture, &turn(hello())).await;
        let completion = result.expect("the canned reply completes");
        assert_eq!(
            seen,
            vec![
                Seen::Thinking("pensando".into()),
                Seen::Text("hola ".into()),
                Seen::Text("mundo".into()),
            ]
        );
        assert_eq!(completion.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(completion.served_model.as_deref(), Some("gpt-zest-served"));
        assert!(completion.usage_available);
        assert_eq!(completion.usage.input_tokens, 60);
        assert_eq!(completion.usage.cache_read_input_tokens, 40);
        assert_eq!(completion.usage.output_tokens, 7);
        assert_eq!(
            completion.content,
            vec![
                json!({"type":"thinking","thinking":"pensando"}),
                json!({"type":"reasoning_encrypted","data":"cifrado"}),
                json!({"type":"text","text":"hola mundo"}),
            ]
        );
    }

    /// The tool row and the history block carry the provider's `call_id`, not
    /// the Responses item id, and the turn stops for the tool.
    #[tokio::test]
    async fn a_tool_call_carries_the_provider_call_id() {
        let call = json!({"type":"function_call","id":"fc_1","call_id":"call_abc","name":"read_file","arguments":"{\"path\":\"a.rs\"}","status":"completed"});
        let capture = Capture::replying(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"read_file","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"path\":\"a.rs\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
            json!({"type":"response.completed","response":{"id":"resp_2","status":"completed","output":[call],"usage":{"input_tokens":5,"output_tokens":3}}}),
        ]);
        let (result, seen) = run(&capture, &turn(hello())).await;
        let completion = result.expect("the canned reply completes");
        assert_eq!(
            seen,
            vec![Seen::Tool("read_file".into(), "call_abc".into())]
        );
        assert_eq!(completion.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(
            completion.content,
            vec![
                json!({"type":"tool_use","id":"call_abc","name":"read_file","input":{"path":"a.rs"}})
            ]
        );
    }

    /// A refused request keeps its status and the server's `retry-after`, which
    /// Rig now reads off the response rather than the old client.
    #[tokio::test]
    async fn a_rejected_request_keeps_its_status_and_retry_after() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        let capture = Capture::rejecting(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            headers,
            r#"{"error":{"message":"slow down"}}"#,
        );
        let (result, _) = run(&capture, &turn(hello())).await;
        let (error, retry_after) = result.expect_err("a 429 is not a turn");
        assert!(
            matches!(error, HarnessError::Api { status: 429, .. }),
            "{error:?}"
        );
        assert_eq!(retry_after, Some(Duration::from_secs(7)));

        let capture = Capture::rejecting(
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::header::HeaderMap::new(),
            r#"{"error":{"message":"expired"}}"#,
        );
        let (result, _) = run(&capture, &turn(hello())).await;
        let (error, _) = result.expect_err("a 401 is not a turn");
        assert!(
            matches!(error, HarnessError::Api { status: 401, .. }),
            "{error:?}"
        );
    }

    /// A reply that stops before `response.completed` is not a finished turn.
    #[tokio::test]
    async fn a_reply_without_its_terminal_event_is_a_premature_eof() {
        let capture = Capture::replying(&completed_reply()[..8]);
        let (result, _) = run(&capture, &turn(hello())).await;
        let (error, _) = result.expect_err("a cut reply must not complete");
        assert!(matches!(error, HarnessError::PrematureEof), "{error:?}");
    }

    /// Rig 0.42 sent none of Zest's reasoning back to the backend. Rig 0.46
    /// would send it as assistant text, so the request leaves it out; the call
    /// and its result still go, paired by the provider's call id.
    #[tokio::test]
    async fn history_reasoning_is_not_sent_back() {
        let messages = vec![
            Message::user_blocks(vec![json!({"type":"text","text":"lee a.rs"})]),
            Message::assistant(vec![
                json!({"type":"thinking","thinking":"secreto","signature":"sig"}),
                json!({"type":"reasoning_encrypted","data":"cifrado"}),
                json!({"type":"tool_use","id":"call_abc","name":"read_file","input":{"path":"a.rs"}}),
            ]),
            Message::user_blocks(vec![
                json!({"type":"tool_result","tool_use_id":"call_abc","content":"fn main() {}"}),
            ]),
        ];
        let capture = Capture::replying(&completed_reply());
        let (result, _) = run(&capture, &turn(messages)).await;
        result.expect("the canned reply completes");
        let body = capture.sent()[0].body.to_string();
        assert!(!body.contains("secreto"), "{body}");
        assert!(!body.contains("cifrado"), "{body}");
        assert!(!body.contains("\"type\":\"reasoning\""), "{body}");
        let input = &capture.sent()[0].body["input"];
        let kinds: Vec<_> = input
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(kinds, ["message", "function_call", "function_call_output"]);
        assert_eq!(input[1]["call_id"], "call_abc");
        assert_eq!(input[2]["call_id"], "call_abc");
    }

    /// A connection that never reaches a server keeps its `reqwest::Error`, so
    /// retry gives it the unreachable budget rather than treating it as an
    /// opaque failure.
    #[tokio::test]
    async fn a_connect_failure_stays_a_reqwest_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, "token")
            .with_base_url(format!("http://127.0.0.1:{port}"));
        config.account_id = Some("account".into());
        let client = config.connect(ZestHttp(reqwest::Client::new()));
        let result = stream_once(&client, &turn(hello()), &mut |_| {}).await;
        let (error, _) = result.expect_err("nothing listens there");
        match error {
            HarnessError::Http(error) => assert!(error.is_connect(), "{error}"),
            other => panic!("expected a reqwest error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cancelled_turn_stops_before_sending() {
        let token = crate::cancel::CancelToken::new();
        token.cancel();
        let mut req = turn(hello());
        req.cancel = Some(token);
        let capture = Capture::replying(&completed_reply());
        let (result, _) = run(&capture, &req).await;
        let (error, _) = result.expect_err("a cancelled turn does not complete");
        assert!(matches!(error, HarnessError::Cancelled), "{error:?}");
        assert!(capture.sent().is_empty());
    }
}
