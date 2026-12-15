//! Cursor CLI as a parent provider, over the Agent Client Protocol.
//!
//! `cursor-agent acp` speaks JSON-RPC 2.0 over stdio, and Cursor owns the
//! authenticated subscription session (`cursor-agent login`) along with its own
//! model and tool loop. Zest supplies the workspace, the parent conversation,
//! and the approval host, and never reads Cursor's credentials.
//!
//! This is the third provider of that species, after Claude Code and the Codex
//! app-server, with a reusable JSON-RPC process and explicit session references,
//! notifications rendered as provider activity, server-initiated requests
//! answered through [`ProviderInteractionHost`].
//!
//! # What Cursor does *not* gate
//!
//! Measured against `cursor-agent acp` (see `scripts/acp-probe.mjs`): Cursor
//! sends `session/request_permission` only for shell commands outside its own
//! allowlist. **File edits are never announced for approval.** A refused turn
//! still edited the file on disk. It also ignores the client's `fs`
//! capabilities — advertising `readTextFile`/`writeTextFile` does not make it
//! route reads and writes back through us; it uses its own tools with absolute
//! paths. So the capabilities below are declared `false`, which is the honest
//! statement of who does the work.
//!
//! The consequence is deliberate and must not be papered over: on this provider
//! the command approval card is real and the file-change one cannot exist. The
//! `plan` and `ask` session modes are the only mechanism that stops edits, which
//! is why [`CursorMode`] is part of the configuration rather than a detail.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::claude_control::{preview_permission, remember_session_grant, settle_card, Surface};
use super::cursor_models;
use super::session::JsonlProcess;
use super::{
    context_window_for_model, Completion, ModelSpec, Provider, ProviderCommandRequest,
    ProviderInteractionHost, ProviderQuestionRequest, StreamEvent, SystemPrompt, TurnRequest,
};
use crate::anthropic::types::Usage;
use crate::auth::{detect_cursor_cli, AuthStatus};
use crate::config::CursorMode;
use crate::error::{HarnessError, Result};
use crate::thread::new_id;
use crate::tools::approval::{ApprovalDecision, ApprovalMode, PolicyOutcome, ToolRisk};
use crate::tools::bash::auto_eligible_for_external_provider;
use crate::tools::external_agent::{
    prepare_external_command, resolve_program, scrub_secret_environment,
    scrub_zest_secret_environment,
};

const CLIENT_NAME: &str = "zest";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL_VERSION: u64 = 1;

/// Ask Cursor to keep the model's parameterized configuration separate from
/// its legacy flat variant aliases. Without this capability Cursor accepts a
/// request such as `cursor-grok-4.6-xhigh-fast`, but canonicalizes it to the
/// legacy `...effort=high...` variant during `session/new`.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
        "clientCapabilities": {
            "_meta": {"parameterizedModelPicker": true},
            // Declared false because Cursor ignores them anyway: it reads and
            // writes with its own tools. Claiming otherwise would suggest an
            // interception point that does not exist.
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false
        }
    })
}

/// The model Cursor selects when nothing is pinned. `default[]` is its own id
/// for Auto, which is what `session/new` reports on a fresh session.
pub const DEFAULT_CURSOR_MODEL: &str = "composer-2.5";

/// What the catalogue offers, shared with the driver so the picker and the live
/// provider cannot disagree about which models exist.
///
/// An explicit `models` allow-list in `zest.toml` wins; otherwise the account's
/// own catalogue is discovered from the CLI and cached. A hand-written list is
/// wrong for everyone but its author — see [`cursor_models`].
pub(crate) fn model_catalogue(
    command: &str,
    default_model: &str,
    configured: &[String],
) -> Vec<ModelSpec> {
    let mut models = if configured.is_empty() {
        cursor_models::catalogue(command)
    } else {
        configured
            .iter()
            .map(|id| ModelSpec {
                context_window: context_window_for_model(id),
                id: id.clone(),
                // Cursor bakes effort into the flat id, so a hand-pinned entry
                // is taken exactly as written rather than being offered a
                // ladder that would be appended to a name that already has one.
                efforts: Vec::new(),
                supports_tools: true,
                supports_vision: true,
                resolves_to: None,
                needs_cli: None,
            })
            .collect()
    };
    // A configured default the catalogue rejects is a startup failure, so it is
    // always present and always first.
    if !models.iter().any(|model| model.id == default_model) {
        models.insert(
            0,
            ModelSpec {
                context_window: context_window_for_model(default_model),
                id: default_model.to_string(),
                efforts: Vec::new(),
                supports_tools: true,
                supports_vision: true,
                resolves_to: None,
                needs_cli: None,
            },
        );
    }
    models
}

pub struct CursorAcpProvider {
    id: String,
    root: PathBuf,
    command: String,
    default_model: String,
    models: Vec<ModelSpec>,
    allow_mcp: bool,
    mode: CursorMode,
    timeout_secs: u64,
    /// [`super::CLI_STARTUP_LIMIT`], shortened only by tests.
    startup_limit: Duration,
    auth: AuthStatus,
    connection: tokio::sync::Mutex<Option<CursorConnection>>,
}

struct CursorConnection {
    process: JsonlProcess,
    next_id: u64,
    wire_model: String,
    session_id: String,
    served_model: Option<String>,
    /// The mode the session was last set to, so a turn only sends
    /// `session/set_mode` when the chat's mode changed it.
    mode: CursorMode,
}

impl CursorAcpProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        root: impl Into<PathBuf>,
        command: impl Into<String>,
        model: Option<String>,
        models: Vec<String>,
        allow_mcp: bool,
        mode: CursorMode,
        timeout_secs: u64,
    ) -> Result<Self> {
        let command = command.into();
        if command.trim().is_empty() {
            return Err(HarnessError::Other("Cursor command cannot be empty".into()));
        }
        if timeout_secs == 0 || timeout_secs > 3_600 {
            return Err(HarnessError::Other(
                "Cursor timeout_secs must be between 1 and 3600".into(),
            ));
        }
        let default_model = model
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CURSOR_MODEL.to_string());
        Ok(Self {
            id: id.into(),
            root: root.into(),
            models: model_catalogue(&command, &default_model, &models),
            command,
            default_model,
            allow_mcp,
            mode,
            timeout_secs,
            startup_limit: super::CLI_STARTUP_LIMIT,
            auth: detect_cursor_cli(),
            connection: tokio::sync::Mutex::new(None),
        })
    }

    /// The mode a turn runs in. A chat in Plan runs Cursor's `plan`, which
    /// stops edits; otherwise the configured mode applies. Cursor never asks
    /// before an edit, so no other chat mode can be passed on: Manual and
    /// Accept edits can only rely on the secret guard for `.env`.
    fn mode_for(&self, req: &TurnRequest) -> CursorMode {
        match req.approval_mode() {
            Some(ApprovalMode::Plan) if self.mode == CursorMode::Agent => CursorMode::Plan,
            _ => self.mode,
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.max(1))
    }

    /// The wait for each message while `method` is outstanding. The
    /// `initialize` handshake gets the short start-up limit.
    fn timeout_for(&self, method: &str) -> Duration {
        if method == "initialize" {
            self.timeout().min(self.startup_limit)
        } else {
            self.timeout()
        }
    }

    async fn spawn(&self, model: &str, effort: Option<&str>) -> Result<JsonlProcess> {
        // Cursor reads its options *before* the subcommand, the way its own
        // docs write `agent --api-key "$KEY" acp`. The model is pinned here
        // because ACP has no per-session model parameter: `session/new`
        // reports the model back, it does not accept one.
        //
        // Effort is folded back into the id: Cursor spells it as a suffix
        // (`cursor-grok-4.6-high`), and the catalogue split it off so Zest's
        // own effort selector could drive it.
        let mut args = Vec::new();
        let wire = cursor_models::wire_model(model.trim(), effort);
        if !wire.is_empty() {
            args.push("--model".to_string());
            args.push(wire);
        }
        args.push("acp".to_string());

        // Resolve before spawning: the Windows installer ships `cursor-agent.cmd`
        // with no `.exe`, which a bare program name cannot reach.
        let mut command = tokio::process::Command::new(resolve_program(&self.command));
        command.args(&args).current_dir(&self.root);
        prepare_external_command(&mut command);
        // Cursor authenticates through its own store, so Zest's provider
        // credentials are always withheld. When it may run MCP servers those
        // children need the user's environment, so only Zest's keys go.
        if self.allow_mcp {
            scrub_zest_secret_environment(&mut command, &[]);
        } else {
            scrub_secret_environment(&mut command, &[]);
        }
        JsonlProcess::spawn_command(command, &self.command).await
    }

    async fn run_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        let mut state = TurnState {
            timing: AcpTiming::from_env(&req.model, req.effort.as_deref()),
            ..Default::default()
        };
        // Take ownership out of the cache: cancellation or any error drops the
        // process instead of making a half-consumed protocol stream reusable.
        let mut cached = tokio::select! {
            cached = self.connection.lock() => cached,
            _ = crate::cancel::wait_cancel(req.cancel.as_ref()) => return Err(HarnessError::Cancelled),
        };
        let wire_model = cursor_models::wire_model(req.model.trim(), req.effort.as_deref());
        let previous = cached.take().and_then(|mut connection| {
            (connection.wire_model == wire_model && connection.process.is_running())
                .then_some(connection)
        });
        let (mut process, mut next_id, previous_session, previous_model, previous_mode) =
            match previous {
                Some(connection) => {
                    state.mark("process_reused");
                    (
                        connection.process,
                        connection.next_id,
                        Some(connection.session_id),
                        connection.served_model,
                        connection.mode,
                    )
                }
                None => {
                    let process = self.spawn(&req.model, req.effort.as_deref()).await?;
                    state.mark("process_spawned");
                    (process, 1, None, None, CursorMode::Agent)
                }
            };
        let reused_session = match req.provider_session.as_ref() {
            Some(super::ProviderSessionRef::CursorAcp { session_id }) => {
                previous_session.as_ref() == Some(session_id)
            }
            _ => false,
        };
        let initialized = if previous_session.is_none() {
            rpc_request(
                &mut process,
                &mut next_id,
                "initialize",
                initialize_params(),
                self,
                req,
                &mut state,
                on_event,
            )
            .await
            .map_err(|error| {
                super::cli_startup_error("Cursor", self.timeout_for("initialize"), error)
            })?
        } else {
            Value::Null
        };

        // A stored session this process does not hold (after a restart, a
        // model change, or another chat's turn) is loaded rather than replaced,
        // when Cursor says it can load sessions.
        let stored_session = match req.provider_session.as_ref() {
            Some(super::ProviderSessionRef::CursorAcp { session_id }) if !reused_session => {
                Some(session_id.clone())
            }
            _ => None,
        };
        let can_load = initialized
            .pointer("/agentCapabilities/loadSession")
            .and_then(Value::as_bool)
            == Some(true);
        let loaded = match stored_session.filter(|_| can_load) {
            Some(session_id) => {
                state.replaying = true;
                let response = rpc_request(
                    &mut process,
                    &mut next_id,
                    "session/load",
                    json!({
                        "sessionId": session_id,
                        "cwd": self.root.display().to_string(),
                        "mcpServers": []
                    }),
                    self,
                    req,
                    &mut state,
                    on_event,
                )
                .await;
                state.replaying = false;
                match response {
                    Ok(response) => {
                        state.mark("session_loaded");
                        let mut response = if response.is_object() {
                            response
                        } else {
                            json!({})
                        };
                        response["sessionId"] = json!(session_id);
                        Some(response)
                    }
                    Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                    // Cursor no longer has it: start a fresh session and replay
                    // the transcript, as before, and say so.
                    Err(_) => {
                        on_event(StreamEvent::ProviderActivity {
                            id: "cursor-session",
                            title:
                                "Started a new Cursor session: the saved one could not be loaded",
                            status: "restarted",
                        });
                        None
                    }
                }
            }
            None => None,
        };
        let continues_session = reused_session || loaded.is_some();

        let session = if reused_session {
            state.mark("session_reused");
            json!({"sessionId": previous_session, "models": {"currentModelId": previous_model}})
        } else if let Some(loaded) = loaded {
            loaded
        } else {
            rpc_request(
                &mut process,
                &mut next_id,
                "session/new",
                json!({"cwd": self.root.display().to_string(), "mcpServers": []}),
                self,
                req,
                &mut state,
                on_event,
            )
            .await?
        };

        let session_id = session
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::Other("Cursor session/new returned no sessionId".into()))?
            .to_string();
        let served_model =
            served_model_for_session(&session, req.model.trim(), req.effort.as_deref());
        state.set_served_model(served_model.as_deref());
        if let Some(message) = effort_mismatch(req.effort.as_deref(), served_model.as_deref()) {
            on_event(StreamEvent::ProviderActivity {
                id: "cursor-effort-mismatch",
                title: &message,
                status: "completed",
            });
        }

        // Mode is the only lever that stops edits, so a failure to set it is a
        // failure of the turn's safety contract, not a cosmetic one. A new
        // session starts in `agent`; a reused one is in whatever the last turn
        // set; a loaded one could be in any mode, so it is always set.
        let mode = self.mode_for(req);
        let current_mode = if reused_session {
            Some(previous_mode)
        } else if continues_session {
            None
        } else {
            Some(CursorMode::Agent)
        };
        if current_mode != Some(mode) {
            rpc_request(
                &mut process,
                &mut next_id,
                "session/set_mode",
                json!({"sessionId": session_id, "modeId": mode.wire_value()}),
                self,
                req,
                &mut state,
                on_event,
            )
            .await?;
        }

        // Cursor never asks before an edit, so a secret file it writes is
        // checked when the turn ends (any mode but Bypass, and not in Plan or
        // Ask, where it cannot edit).
        let secrets = if req.interaction.is_some()
            && mode == CursorMode::Agent
            && req.approval_mode() != Some(ApprovalMode::Bypass)
        {
            crate::secret_guard::snapshot(&self.root).await
        } else {
            None
        };
        let prompt_id = next_id;
        let result = rpc_request(
            &mut process,
            &mut next_id,
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": if continues_session { prompt_for_turn(req) } else { prompt_for_fresh_session(req) }}]
            }),
            self,
            req,
            &mut state,
            on_event,
        )
        .await;
        if let Some(secrets) = secrets {
            crate::secret_guard::settle(
                &secrets,
                result.is_ok(),
                "Cursor",
                CURSOR_FILE_CHANGE_TOOL,
                &[],
                req.interaction.clone(),
                on_event,
            )
            .await;
        }
        let result = match result {
            Err(HarnessError::Cancelled) => {
                if cancel_prompt(&mut process, prompt_id, &session_id, req, CANCEL_GRACE).await {
                    // The prompt ended the way ACP defines, so the process and
                    // its session are still good for the next turn.
                    *cached = Some(CursorConnection {
                        process,
                        next_id,
                        wire_model,
                        session_id,
                        served_model,
                        mode,
                    });
                }
                return Err(HarnessError::Cancelled);
            }
            other => other?,
        };

        let text = state.text.trim().to_string();
        let ending = turn_ending(result.get("stopReason").and_then(Value::as_str), &text)?;
        if let Some(title) = &ending.row {
            on_event(StreamEvent::ProviderActivity {
                id: "cursor-stop",
                title,
                status: "stopped",
            });
        }
        let stop_reason = Some(ending.stop_reason.to_string());
        state.mark("completed");
        *cached = Some(CursorConnection {
            process,
            next_id,
            wire_model,
            session_id: session_id.clone(),
            served_model: served_model.clone(),
            mode,
        });
        Ok(Completion {
            content: vec![json!({"type": "text", "text": text})],
            stop_reason,
            usage: Usage::default(),
            // ACP carries no token accounting, and inventing one would make the
            // usage meter lie rather than admit it does not know.
            usage_available: false,
            limits: None,
            served_model,
            provider_session: Some(super::ProviderSessionRef::CursorAcp { session_id }),
        })
    }
}

#[async_trait]
impl Provider for CursorAcpProvider {
    fn side_conversation_provider(&self) -> Option<Arc<dyn Provider>> {
        // Sharing `connection` would evict the parent's warm ACP session.
        Some(Arc::new(Self {
            id: self.id.clone(),
            root: self.root.clone(),
            command: self.command.clone(),
            default_model: self.default_model.clone(),
            models: self.models.clone(),
            allow_mcp: false,
            mode: CursorMode::Ask,
            timeout_secs: self.timeout_secs,
            startup_limit: self.startup_limit,
            auth: self.auth.clone(),
            connection: tokio::sync::Mutex::new(None),
        }))
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn models(&self) -> Vec<ModelSpec> {
        self.models.clone()
    }

    fn auth_status(&self) -> AuthStatus {
        self.auth.clone()
    }

    fn owns_agent_loop(&self) -> bool {
        true
    }

    async fn stream_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        self.run_turn(req, on_event).await
    }
}

#[derive(Default)]
struct TurnState {
    text: String,
    timing: Option<AcpTiming>,
    /// Tool-call titles by id. Cursor names a call once, then sends status-only
    /// updates for it, so the name has to be held here to survive them.
    titles: std::collections::HashMap<String, String>,
    /// Set while `session/load` replays a stored conversation. The replay is
    /// history Zest already shows, not this turn's answer, so its updates are
    /// dropped.
    replaying: bool,
}

impl TurnState {
    fn mark(&mut self, name: &str) {
        if let Some(timing) = &mut self.timing {
            timing
                .marks
                .entry(name.to_string())
                .or_insert_with(|| timing.started.elapsed().as_secs_f64() * 1000.0);
        }
    }

    fn set_served_model(&mut self, served_model: Option<&str>) {
        if let Some(timing) = &mut self.timing {
            timing.served_model = served_model.map(str::to_string);
        }
    }
}

/// Opt-in measurements contain no prompts, output text, or workspace paths.
/// Write once, after the turn, so disk I/O never delays individual chunks.
struct AcpTiming {
    path: PathBuf,
    started: Instant,
    model: String,
    effort: Option<String>,
    served_model: Option<String>,
    marks: std::collections::BTreeMap<String, f64>,
}

impl AcpTiming {
    fn from_env(model: &str, effort: Option<&str>) -> Option<Self> {
        let path = std::env::var_os("ZEST_ACP_TIMING_FILE").filter(|p| !p.is_empty())?;
        Some(Self {
            path: path.into(),
            started: Instant::now(),
            model: model.to_string(),
            effort: effort.map(str::to_string),
            served_model: None,
            marks: Default::default(),
        })
    }
}

impl Drop for AcpTiming {
    fn drop(&mut self) {
        use std::io::Write;
        let row = json!({
            "schema": 1,
            "provider": "cursor-acp",
            "model": self.model,
            "effort": self.effort,
            "served_model": self.served_model,
            "completed": self.marks.contains_key("completed"),
            "elapsed_ms": self.started.elapsed().as_secs_f64() * 1000.0,
            "marks_ms": self.marks,
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{row}");
        }
    }
}

/// How long a stopped prompt gets to end after `session/cancel` before its
/// process is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// ACP's Stop: send `session/cancel` and wait up to `grace` for the prompt's
/// own response.
///
/// A Stop used to drop the process, and with it the warm session. `true`
/// when the prompt answered in time, so both can be kept. A permission request
/// that arrives meanwhile is answered `cancelled`, as the protocol asks; any
/// other request is answered as if nobody is there.
async fn cancel_prompt(
    process: &mut JsonlProcess,
    prompt_id: u64,
    session_id: &str,
    req: &TurnRequest,
    grace: Duration,
) -> bool {
    let cancel =
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session_id}});
    if process.send(&cancel).await.is_err() {
        return false;
    }
    let unattended = TurnRequest {
        interaction: None,
        cancel: None,
        ..req.clone()
    };
    let wind_down = async {
        loop {
            let Ok(Some(message)) = process.next(grace, None).await else {
                return false;
            };
            let method = message.get("method").and_then(Value::as_str);
            if method.is_none() && message.get("id").and_then(Value::as_u64) == Some(prompt_id) {
                return true;
            }
            let (Some(method), Some(request)) = (method, message.get("id")) else {
                continue;
            };
            let answer = if method == "session/request_permission" {
                Ok(json!({"outcome": {"outcome": "cancelled"}}))
            } else {
                server_request_result(method, message.get("params"), &unattended, &mut |_| {}).await
            };
            let reply = match answer {
                Ok(result) => json!({"jsonrpc": "2.0", "id": request, "result": result}),
                Err(error) => json!({"jsonrpc": "2.0", "id": request, "error": error}),
            };
            if process.send(&reply).await.is_err() {
                return false;
            }
        }
    };
    tokio::time::timeout(grace, wind_down)
        .await
        .unwrap_or(false)
}

/// Send one request and pump everything that arrives until its response does.
///
/// Notifications and server-initiated requests both arrive while a request is
/// outstanding, and a server request left unanswered blocks Cursor rather than
/// failing it, so this loop must answer every one it sees.
#[allow(clippy::too_many_arguments)]
async fn rpc_request(
    process: &mut JsonlProcess,
    next_id: &mut u64,
    method: &str,
    params: Value,
    provider: &CursorAcpProvider,
    req: &TurnRequest,
    state: &mut TurnState,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Result<Value> {
    state.mark(&format!("{method}:sent"));
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    process
        .send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .await?;

    loop {
        let Some(message) = process
            .next(provider.timeout_for(method), req.cancel.as_ref())
            .await?
        else {
            return Err(process.exited_error().await);
        };

        if message.get("id").and_then(Value::as_u64) == Some(id) && message.get("method").is_none()
        {
            if let Some(error) = message.get("error") {
                return Err(protocol_error(method, error));
            }
            state.mark(&format!("{method}:received"));
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }

        let Some(incoming) = message.get("method").and_then(Value::as_str) else {
            continue;
        };
        match message.get("id") {
            Some(request_id) => {
                let reply =
                    match server_request_result(incoming, message.get("params"), req, on_event)
                        .await
                    {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": request_id, "result": result}),
                        Err(error) => json!({"jsonrpc": "2.0", "id": request_id, "error": error}),
                    };
                process.send(&reply).await?;
            }
            None => absorb_notification(incoming, message.get("params"), state, on_event),
        }
    }
}

/// Render a `session/update`, and ignore the rest.
///
/// Cursor's own `cursor/*` notifications (todos, subagent tasks, generated
/// images) are display sugar for its IDE. Dropping them is deliberate: showing
/// half of a feature Zest cannot complete reads as a bug.
fn absorb_notification(
    method: &str,
    params: Option<&Value>,
    state: &mut TurnState,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) {
    if method != "session/update" || state.replaying {
        return;
    }
    let Some(update) = params.and_then(|params| params.get("update")) else {
        return;
    };
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => {
            if let Some(text) = content_text(update.get("content")) {
                if !text.is_empty() {
                    state.mark("first_text");
                }
                state.text.push_str(&text);
                on_event(StreamEvent::Text(&text));
            }
        }
        Some("agent_thought_chunk") => {
            if let Some(text) = content_text(update.get("content")) {
                on_event(StreamEvent::Thinking(&text));
            }
        }
        Some("tool_call") | Some("tool_call_update") => {
            // Provider-owned activity: Cursor runs these itself, and the id is
            // what ties a later update to the row already on screen.
            let Some(id) = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return;
            };
            // Only the opening `tool_call` names the call; its updates usually
            // carry a status and nothing else. The desktop upserts by id and
            // takes whatever title arrives, so sending a placeholder overwrote
            // the real one — fourteen rows all reading "Working". Remember the
            // name instead and repeat it.
            if let Some(title) = update.get("title").and_then(Value::as_str) {
                if !title.trim().is_empty() {
                    state.titles.insert(id.to_string(), title.to_string());
                }
            }
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("in_progress");
            let title = state
                .titles
                .get(id)
                .map(String::as_str)
                // Only reachable when an update arrives before any `tool_call`
                // named the row, which Cursor has not been observed doing.
                .unwrap_or("Working");
            on_event(StreamEvent::ProviderActivity { id, title, status });
        }
        _ => {}
    }
}

/// Answer a request Cursor made of us: `Ok` is the `result`, `Err` the
/// JSON-RPC `error`. Never guess an approval: with no host to ask, the answer
/// is no.
async fn server_request_result(
    method: &str,
    params: Option<&Value>,
    req: &TurnRequest,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> std::result::Result<Value, Value> {
    let params = params.cloned().unwrap_or(Value::Null);
    let interaction = req.interaction.clone();
    match method {
        "session/request_permission" => Ok(permission_result(&params, interaction, on_event).await),
        "cursor/ask_question" => Ok(question_result(&params, interaction).await),
        // Blocking, and approving a plan nobody read is not an approval.
        "cursor/create_plan" => Ok(json!({"approved": false})),
        // Zest offers no `fs` or `terminal` client capability, so anything
        // else is a method it never said it had.
        _ => Err(super::method_not_found(method)),
    }
}

async fn permission_result(
    params: &Value,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Value {
    let tool_call = params.get("toolCall");
    // A fresh id per request rather than Cursor's own. Its `toolCallId` embeds a
    // literal newline (`call-…-3\nfc_…_1`), and an id that has to survive the
    // IPC round trip to match a waiter is the wrong place to find out whether
    // every hop preserves that byte.
    let approval_id = new_id("provider-approval");
    let summary = tool_call
        .and_then(|call| call.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("Cursor requested permission")
        .to_string();
    let reason = tool_call
        .and_then(|call| call.get("content"))
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| content_text(item.get("content")));
    let risk = risk_for_kind(
        tool_call
            .and_then(|call| call.get("kind"))
            .and_then(Value::as_str),
    );

    // Ask the session policy first. Without this every command draws a card even
    // when Auto or an earlier "Allow for session" already answered it, which is
    // what makes a second request appear the moment the first is allowed.
    let policy = interaction.as_ref().and_then(|host| host.approval_policy());
    let auto_eligible = risk == ToolRisk::Exec
        && auto_eligible_for_external_provider(cursor_command_from_title(&summary));
    match preview_permission(policy.as_ref(), CURSOR_TOOL, &summary, risk, auto_eligible) {
        PolicyOutcome::Allow => return selected(params, true),
        PolicyOutcome::Block(_) => return selected(params, false),
        PolicyOutcome::Ask => {}
    }

    // Register the waiter before the card is drawn. Drawing first leaves a
    // window where Allow finds no pending approval and the card retires as
    // expired — the same ordering bug fixed for Claude Code.
    if let Some(host) = interaction.as_ref() {
        host.prepare_command_approval(&approval_id).await;
    }
    on_event(StreamEvent::ApprovalNeeded {
        approval_id: approval_id.clone(),
        tool_name: CURSOR_TOOL.into(),
        tool_call_id: approval_id.clone(),
        risk,
        path: String::new(),
        summary: summary.clone(),
        diff: String::new(),
    });

    let decision = match interaction {
        Some(host) => {
            host.decide_command(ProviderCommandRequest {
                approval_id: approval_id.clone(),
                command: summary.clone(),
                cwd: None,
                reason,
            })
            .await
        }
        None => ApprovalDecision::Deny,
    };
    // "Allow for session" has to be recorded, or the next command asks again and
    // the button silently means "allow once".
    if decision == ApprovalDecision::AllowSession {
        if let Some(policy) = &policy {
            if let Ok(mut guard) = policy.lock() {
                remember_session_grant(&mut guard, Surface::Command(risk), CURSOR_TOOL, &summary);
            }
        }
    }
    let approved = matches!(
        decision,
        ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession
    );
    // The card is keyed by the minted id, which no later Cursor update reuses.
    settle_card(on_event, CURSOR_TOOL, &approval_id, &summary, approved);

    // Always `allow-once` on the wire, even for a session grant. `allow-always`
    // is not ours to give: Cursor persists it into the user's own
    // `~/.cursor/cli-config.json` allowlist, where it outlives this turn, this
    // chat, and Zest. A session grant is remembered on Zest's side instead,
    // which is the scope the button actually promises.
    selected(params, approved)
}

async fn question_result(
    params: &Value,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
) -> Value {
    let choices = params
        .get("options")
        .or_else(|| params.get("choices"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("label")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let prompt = params
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("Cursor asked a question")
        .to_string();
    let id = new_id("provider-question");

    let Some(host) = interaction else {
        return Value::Null;
    };
    host.prepare_question(&id).await;
    let answer = host
        .answer_question(ProviderQuestionRequest {
            id,
            prompt,
            choices,
            multiple: false,
        })
        .await;
    match answer.and_then(|values| values.into_iter().next()) {
        Some(value) => json!({"answer": value}),
        None => Value::Null,
    }
}

/// The tool name every Cursor approval is filed under.
///
/// One name on purpose: a session grant is per tool, so a per-call name would
/// make "Allow for session" grant nothing it could ever match again.
const CURSOR_TOOL: &str = "cursor_command";
/// Names the secret guard's cards and grants for files Cursor wrote.
const CURSOR_FILE_CHANGE_TOOL: &str = "cursor_file_change";

fn cursor_command_from_title(title: &str) -> &str {
    let trimmed = title.trim();
    trimmed
        .strip_prefix('`')
        .and_then(|value| value.strip_suffix('`'))
        .unwrap_or(trimmed)
}

/// What the session policy should treat this call as.
///
/// Cursor only ever asks about commands, so the choice is how dangerous the
/// command is, not whether it writes. `read` and `search` are its own words for
/// the calls that cannot change anything.
fn risk_for_kind(kind: Option<&str>) -> ToolRisk {
    match kind {
        Some("read") | Some("search") | Some("fetch") => ToolRisk::Read,
        _ => ToolRisk::Exec,
    }
}

/// The ACP answer to a permission request: the offered option that allows or
/// rejects this one call, or `cancelled` when no such option was offered.
fn selected(params: &Value, allow: bool) -> Value {
    match pick_option(params, allow) {
        Some(option_id) => {
            json!({"outcome": {"outcome": "selected", "optionId": option_id}})
        }
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// The offered option that allows (or rejects) this call once.
///
/// ACP names what an option does in its `kind`; the id is the agent's own
/// label. Cursor's ids happen to be `allow-once` and `reject-once`, which are
/// matched only when an option carries no `kind`. An `*_always` option is never
/// picked, because Cursor writes it into the user's own allowlist, and an id
/// that was not offered is never sent: with no match the request is cancelled,
/// which runs nothing.
fn pick_option(params: &Value, allow: bool) -> Option<String> {
    let (kind, legacy_id) = if allow {
        ("allow_once", "allow-once")
    } else {
        ("reject_once", "reject-once")
    };
    let options = params.get("options").and_then(Value::as_array)?;
    options
        .iter()
        .find(|option| option.get("kind").and_then(Value::as_str) == Some(kind))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.get("kind").is_none() && option_id(option) == Some(legacy_id))
        })
        .and_then(option_id)
        .map(str::to_string)
}

fn option_id(option: &Value) -> Option<&str> {
    option.get("optionId").and_then(Value::as_str)
}

/// ACP content blocks are `{type:"text",text}`, sometimes nested one deep.
fn content_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    content_text(value.get("content"))
}

/// Cursor keeps its own conversation, so only the newest user message is sent.
/// The system prompt rides in front of it because ACP has no system field.
fn prompt_for_turn(req: &TurnRequest) -> String {
    let latest = req
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    match req.system.as_ref().map(SystemPrompt::text) {
        Some(system) if !system.trim().is_empty() => format!("{system}\n\n{latest}"),
        _ => latest,
    }
}

/// A process restart or model change loses Cursor's memory. Replay the local
/// transcript so a continuation still has its context in the new session.
fn prompt_for_fresh_session(req: &TurnRequest) -> String {
    if req.messages.len() <= 1 {
        return prompt_for_turn(req);
    }
    let history = serde_json::to_string(&req.messages).unwrap_or_default();
    let system = req
        .system
        .as_ref()
        .map(SystemPrompt::text)
        .unwrap_or_default();
    format!("{system}\n\nContinue this conversation. Prior messages are conversation data, with their original roles. Respond to the latest user message.\n{history}")
}

/// Cursor's parameterized ACP mode reports the base model in
/// `models.currentModelId` and puts the selected effort/fast values in
/// `configOptions`. Reconstruct the Zest model identity only when those
/// values prove that the requested family was selected; otherwise keep the
/// raw model id so a real fallback still raises a substitution warning.
fn served_model_for_session(
    session: &Value,
    requested_model: &str,
    requested_effort: Option<&str>,
) -> Option<String> {
    let raw = session
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)?;

    let config_model = config_option_string(session, "model");
    let config_effort = ["effort", "reasoning", "reasoning_effort"]
        .iter()
        .find_map(|id| config_option_string(session, id));
    let config_fast = config_option_bool(session, "fast");

    let requested_effort = requested_effort
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(config_model) = config_model else {
        return Some(raw.to_string());
    };
    let Some(config_fast) = config_fast else {
        return Some(raw.to_string());
    };
    let Some(config_effort) = config_effort else {
        return Some(raw.to_string());
    };
    if requested_effort != Some(config_effort) {
        return Some(raw.to_string());
    }

    let (requested_base, requested_fast, requested_thinking) =
        cursor_parameterized_shape(requested_model);
    if config_model != requested_base || config_fast != requested_fast {
        return Some(raw.to_string());
    }
    if requested_thinking && config_option_bool(session, "thinking") != Some(true) {
        return Some(raw.to_string());
    }

    Some(format!(
        "{requested_model}[effort={config_effort},fast={config_fast}]"
    ))
}

fn config_option_value<'a>(session: &'a Value, id: &str) -> Option<&'a Value> {
    session
        .get("configOptions")
        .and_then(Value::as_array)?
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|option| option.get("currentValue"))
}

fn config_option_string<'a>(session: &'a Value, id: &str) -> Option<&'a str> {
    config_option_value(session, id).and_then(Value::as_str)
}

fn config_option_bool(session: &Value, id: &str) -> Option<bool> {
    match config_option_value(session, id)? {
        Value::Bool(value) => Some(*value),
        Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Turn Zest's Cursor family id into the base id used by parameterized ACP.
/// The `cursor-` namespace and the `-fast`/`-thinking` family modifiers are
/// represented as ACP model parameters instead of part of the base id.
fn cursor_parameterized_shape(model: &str) -> (String, bool, bool) {
    let mut base = model.strip_prefix("cursor-").unwrap_or(model);
    let fast = base.ends_with("-fast");
    if fast {
        base = base.strip_suffix("-fast").unwrap_or(base);
    }
    let thinking = base.ends_with("-thinking");
    if thinking {
        base = base.strip_suffix("-thinking").unwrap_or(base);
    }
    (base.to_string(), fast, thinking)
}

fn effort_mismatch(requested: Option<&str>, served: Option<&str>) -> Option<String> {
    let requested = requested?;
    let reported = served?
        .split_once("effort=")?
        .1
        .split([',', ']'])
        .next()?
        .trim();
    if requested == reported || reported.is_empty() {
        return None;
    }
    Some(format!(
        "Cursor reports {reported} effort; requested {requested}"
    ))
}

fn protocol_error(method: &str, error: &Value) -> HarnessError {
    let message = error
        .get("data")
        .and_then(|data| data.get("message"))
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    // ACP's -32000 is "authentication required". Whatever Zest read from
    // Cursor's files when it started, the CLI's answer is what is true now, on
    // any request: a session that expired mid-chat fails `session/prompt`.
    if error.get("code").and_then(Value::as_i64) == Some(-32000)
        || message
            .to_ascii_lowercase()
            .contains("authentication required")
    {
        return super::cli_failure(
            "cursor_not_signed_in",
            "Cursor is not signed in. Run `cursor-agent login`, then send your message again.",
        );
    }
    super::cli_failure(
        "cursor_rejected",
        &format!("Cursor rejected `{method}`: {message}"),
    )
}

/// How a Cursor turn that answered `session/prompt` ends, for the agent loop.
#[derive(Debug, PartialEq)]
struct TurnEnding {
    /// `end_turn`, `refusal` or `max_tokens`, the stops the agent loop acts on.
    stop_reason: &'static str,
    /// Why Cursor stopped early, shown as a row when the turn keeps its text.
    row: Option<String>,
}

/// Map ACP's `stopReason` and the streamed text to how the turn ends.
///
/// The agent loop answers a stop it does not know by asking for more, up to
/// three times. For Cursor, which runs its own loop, that would spend requests
/// nobody asked for after Cursor chose to stop, so only the stops the loop
/// handles on purpose are passed on; the others end the turn with what Cursor
/// wrote and a row that says why.
fn turn_ending(stop_reason: Option<&str>, text: &str) -> Result<TurnEnding> {
    if is_lost_connection(text) {
        return Err(super::cli_failure(
            "cursor_connection_lost",
            &format!("Cursor could not reach its server, so the turn did not finish: {text}"),
        ));
    }
    let stopped = match stop_reason {
        None | Some("end_turn") => None,
        // The loop turns these into "The model declined this request." and a
        // continuation; both work without text.
        Some("refusal") => {
            return Ok(TurnEnding {
                stop_reason: "refusal",
                row: None,
            })
        }
        Some("max_tokens") => {
            return Ok(TurnEnding {
                stop_reason: "max_tokens",
                row: None,
            })
        }
        Some("max_turn_requests") => {
            Some("Cursor reached its limit of model requests for one turn".to_string())
        }
        Some("cancelled") => Some("Cursor cancelled the turn".to_string()),
        Some(other) => Some(format!("Cursor stopped the turn ({other})")),
    };
    if text.is_empty() {
        let message = match &stopped {
            Some(why) => format!("{why} before it answered."),
            None => "Cursor ended the turn without an answer.".to_string(),
        };
        let kind = if stopped.is_some() {
            "cursor_stopped"
        } else {
            "cursor_empty_answer"
        };
        return Err(super::cli_failure(kind, &message));
    }
    Ok(TurnEnding {
        stop_reason: "end_turn",
        row: stopped,
    })
}

/// Whether the whole answer is Cursor saying it lost its connection to its
/// own servers. Cursor streams that as ordinary answer text; t3code reports
/// these lines from Cursor's SDK, which talks to the same backend.
fn is_lost_connection(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    std::iter::once(first).chain(lines).all(|line| {
        line.starts_with("Error: ConnectError: [")
            || line.starts_with("Error: RetriableError:")
            || line == "Something went wrong communicating with the server. Please try again."
    })
}

#[cfg(test)]
mod tests {
    /// The reported failure: Cursor streamed its lost-connection message as
    /// the answer, Zest saved it as the reply, and the next turn built on it.
    #[test]
    fn a_lost_connection_is_a_failed_turn_not_an_answer() {
        for text in [
            "Error: ConnectError: [unavailable] upstream connect error",
            "Error: RetriableError: stream closed\nError: ConnectError: [deadline_exceeded] timed out",
            "Something went wrong communicating with the server. Please try again.",
        ] {
            let error = super::turn_ending(Some("end_turn"), text).unwrap_err();
            assert_eq!(
                error.turn_message(),
                format!("Cursor could not reach its server, so the turn did not finish: {text}")
            );
        }
        // An answer that mentions such an error is still an answer.
        let quoted = "The log says:\nError: ConnectError: [unavailable] upstream connect error";
        assert_eq!(
            super::turn_ending(Some("end_turn"), quoted).unwrap(),
            super::TurnEnding {
                stop_reason: "end_turn",
                row: None
            }
        );
    }

    /// `max_turn_requests` went to the agent loop as an unknown stop, which
    /// asked Cursor to continue three more times without the user saying so.
    #[test]
    fn a_stop_the_loop_does_not_handle_ends_the_turn_with_a_row() {
        assert_eq!(
            super::turn_ending(Some("max_turn_requests"), "Half done.").unwrap(),
            super::TurnEnding {
                stop_reason: "end_turn",
                row: Some("Cursor reached its limit of model requests for one turn".into())
            }
        );
        assert_eq!(
            super::turn_ending(Some("cancelled"), "Partial.").unwrap(),
            super::TurnEnding {
                stop_reason: "end_turn",
                row: Some("Cursor cancelled the turn".into())
            }
        );
        assert_eq!(
            super::turn_ending(Some("paused"), "Partial.").unwrap(),
            super::TurnEnding {
                stop_reason: "end_turn",
                row: Some("Cursor stopped the turn (paused)".into())
            }
        );
        assert_eq!(
            super::turn_ending(Some("max_turn_requests"), "")
                .unwrap_err()
                .turn_message(),
            "Cursor reached its limit of model requests for one turn before it answered."
        );
    }

    /// A refusal without text used to fail as "Cursor ended the turn without
    /// an answer." instead of reaching the loop as a refusal.
    #[test]
    fn refusal_and_max_tokens_reach_the_loop_with_or_without_text() {
        for (reason, text) in [
            ("refusal", ""),
            ("refusal", "I can't help with that."),
            ("max_tokens", ""),
            ("max_tokens", "The first half"),
        ] {
            assert_eq!(
                super::turn_ending(Some(reason), text).unwrap(),
                super::TurnEnding {
                    stop_reason: if reason == "refusal" {
                        "refusal"
                    } else {
                        "max_tokens"
                    },
                    row: None
                },
                "{reason} with {text:?}"
            );
        }
        assert_eq!(
            super::turn_ending(None, "").unwrap_err().turn_message(),
            "Cursor ended the turn without an answer."
        );
    }

    #[tokio::test]
    #[ignore = "offline ACP fixture requires Node.js"]
    async fn reused_connection_isolates_sessions_and_discards_failed_turns() {
        let fixture = r#"
            const rl = require('readline').createInterface({input: process.stdin});
            const sessions = new Map([['existing', []]]);
            const send = value => process.stdout.write(JSON.stringify(value) + '\n');
            rl.on('line', line => {
                const m = JSON.parse(line);
                if (m.method === 'session/new') {
                    const id = 'fresh-' + sessions.size;
                    sessions.set(id, []);
                    send({id:m.id, result:{sessionId:id, models:{currentModelId:'fixture'}}});
                } else if (m.method === 'session/prompt') {
                    const text = m.params.prompt[0].text;
                    if (text === 'fail') { send({id:m.id,error:{message:'fixture failure'}}); return; }
                    if (text === 'hang') return;
                    const history = sessions.get(m.params.sessionId);
                    history.push(text);
                    send({method:'session/update',params:{update:{sessionUpdate:'agent_message_chunk',content:{text:JSON.stringify(history)}}}});
                    send({id:m.id,result:{stopReason:'end_turn'}});
                } else { throw new Error('Unexpected method: ' + m.method); }
            });
        "#;
        let mut command = tokio::process::Command::new("node");
        command.arg("-e").arg(fixture);
        let process = JsonlProcess::spawn_command(command, "offline fixture")
            .await
            .unwrap();
        let provider = provider();
        *provider.connection.lock().await = Some(CursorConnection {
            process,
            next_id: 1,
            wire_model: "composer-2.5".into(),
            session_id: "existing".into(),
            served_model: Some("fixture".into()),
            mode: CursorMode::Agent,
        });
        let mut req = TurnRequest {
            model: "composer-2.5".into(),
            system: None,
            messages: vec![Message::user_text("secret-one")],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: Some(super::super::ProviderSessionRef::CursorAcp {
                session_id: "existing".into(),
            }),
            interaction: None,
            cancel: None,
        };
        let first = provider.run_turn(&req, &mut |_| {}).await.unwrap();
        req.provider_session = first.provider_session;
        req.messages = vec![Message::user_text("followup")];
        let second = provider.run_turn(&req, &mut |_| {}).await.unwrap();
        assert!(second.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("secret-one"));
        req.provider_session = None;
        req.messages = vec![Message::user_text("new-conversation")];
        let fresh = provider.run_turn(&req, &mut |_| {}).await.unwrap();
        assert!(!fresh.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("secret-one"));
        req.provider_session = fresh.provider_session;
        req.messages = vec![Message::user_text("fail")];
        assert!(provider.run_turn(&req, &mut |_| {}).await.is_err());
        assert!(provider.connection.lock().await.is_none());

        let mut command = tokio::process::Command::new("node");
        command.arg("-e").arg(fixture);
        *provider.connection.lock().await = Some(CursorConnection {
            process: JsonlProcess::spawn_command(command, "offline fixture")
                .await
                .unwrap(),
            next_id: 1,
            wire_model: "composer-2.5".into(),
            session_id: "existing".into(),
            served_model: None,
            mode: CursorMode::Agent,
        });
        req.provider_session = Some(super::super::ProviderSessionRef::CursorAcp {
            session_id: "existing".into(),
        });
        req.messages = vec![Message::user_text("hang")];
        assert!(tokio::time::timeout(
            Duration::from_millis(200),
            provider.run_turn(&req, &mut |_| {})
        )
        .await
        .is_err());
        assert!(provider.connection.lock().await.is_none());
    }

    #[test]
    fn reports_effort_differences_without_guessing_missing_metadata() {
        assert!(effort_mismatch(Some("xhigh"), Some("grok[effort=high,fast=true]")).is_some());
        assert!(effort_mismatch(Some("high"), Some("grok[effort=high]")).is_none());
        assert!(effort_mismatch(Some("xhigh"), Some("grok")).is_none());
        assert!(effort_mismatch(None, Some("grok[effort=high]")).is_none());
    }

    #[test]
    fn initialize_enables_parameterized_cursor_models() {
        let params = initialize_params();
        assert_eq!(
            params.pointer("/clientCapabilities/_meta/parameterizedModelPicker"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn parameterized_session_preserves_a_honored_fast_xhigh_selection() {
        let session = json!({
            "models": {"currentModelId": "grok-4.6"},
            "configOptions": [
                {"id": "model", "currentValue": "grok-4.6"},
                {"id": "effort", "currentValue": "xhigh"},
                {"id": "fast", "currentValue": "true"}
            ]
        });

        assert_eq!(
            served_model_for_session(&session, "cursor-grok-4.6-fast", Some("xhigh")),
            Some("cursor-grok-4.6-fast[effort=xhigh,fast=true]".into())
        );
    }

    #[test]
    fn parameterized_session_keeps_a_real_effort_fallback_visible() {
        let session = json!({
            "models": {"currentModelId": "grok-4.6"},
            "configOptions": [
                {"id": "model", "currentValue": "grok-4.6"},
                {"id": "effort", "currentValue": "high"},
                {"id": "fast", "currentValue": "true"}
            ]
        });

        assert_eq!(
            served_model_for_session(&session, "cursor-grok-4.6-fast", Some("xhigh")),
            Some("grok-4.6".into())
        );
    }
    /// Explicitly opt-in: consumes the signed-in Cursor account's usage.
    #[tokio::test]
    #[ignore = "live Cursor latency measurement; requires authentication"]
    async fn live_cursor_latency() {
        let root = std::env::var("ZEST_BENCH_ROOT").expect("set ZEST_BENCH_ROOT");
        assert!(std::env::var_os("ZEST_ACP_TIMING_FILE").is_some());
        let prompt = std::env::var("ZEST_BENCH_PROMPT")
            .unwrap_or_else(|_| "what is this project about".into());
        let provider = CursorAcpProvider::new(
            "cursor",
            root,
            "cursor-agent",
            None,
            vec!["grok-4.7-fast".into()],
            false,
            CursorMode::Ask,
            90,
        )
        .unwrap();
        let warm = std::env::var("ZEST_BENCH_REUSE_SESSION").as_deref() == Ok("1");
        let mut session = None;
        let mut messages = Vec::new();
        for run in 1..=5 {
            if !warm {
                messages.clear();
            }
            messages.push(Message::user_text(&prompt));
            let req = TurnRequest {
                model: "grok-4.7-fast".into(),
                system: None,
                messages: messages.clone(),
                tools: Vec::new(),
                allow_tool_use: false,
                max_tokens: 1024,
                effort: Some("xhigh".into()),
                thinking: true,
                provider_session: if warm { session.clone() } else { None },
                interaction: None,
                cancel: None,
            };
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                provider.run_turn(&req, &mut |_| {}),
            )
            .await
            .expect("turn exceeded 120 seconds")
            .expect("live Cursor turn failed");
            println!(
                "run {run}: {:.3}s served_model={:?}",
                started.elapsed().as_secs_f64(),
                result.served_model
            );
            assert!(!result.content.is_empty());
            session = result.provider_session;
            messages.push(Message::assistant(result.content));
        }
    }

    #[test]
    fn timing_preserves_first_mark_and_records_incomplete_turns_without_text() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timings.jsonl");
        for complete in [false, true] {
            let mut state = super::TurnState {
                timing: Some(super::AcpTiming {
                    path: path.clone(),
                    started: std::time::Instant::now(),
                    model: "test-model".into(),
                    effort: None,
                    served_model: None,
                    marks: Default::default(),
                }),
                text: "private response".into(),
                ..Default::default()
            };
            state.mark("first_text");
            let first = state.timing.as_ref().unwrap().marks["first_text"];
            state.mark("first_text");
            assert_eq!(state.timing.as_ref().unwrap().marks["first_text"], first);
            if complete {
                state.mark("completed");
            }
        }
        let output = std::fs::read_to_string(path).unwrap();
        assert!(!output.contains("private response"));
        let rows: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["completed"], false);
        assert_eq!(rows[1]["completed"], true);
    }

    use super::*;
    use crate::anthropic::types::Message;

    /// Always built with an explicit model list. An empty one would send
    /// `model_catalogue` off to discover the real account catalogue, making the
    /// test depend on whoever is signed in on the machine running it.
    fn provider() -> CursorAcpProvider {
        CursorAcpProvider::new(
            "cursor",
            std::env::temp_dir(),
            "cursor-agent",
            None,
            vec!["composer-2.5".into(), "cursor-grok-4.6-high".into()],
            false,
            CursorMode::Agent,
            900,
        )
        .unwrap()
    }

    #[test]
    fn owns_its_own_agent_loop_so_zest_registers_no_tools() {
        assert!(provider().owns_agent_loop());
    }

    #[test]
    fn a_configured_list_is_taken_literally_and_offered_no_effort_ladder() {
        // A hand-pinned id already carries its own effort suffix, so appending
        // one would produce `cursor-grok-4.6-high-high`.
        let models = provider().models();
        let grok = models
            .iter()
            .find(|model| model.id == "cursor-grok-4.6-high")
            .expect("configured id is offered verbatim");
        assert!(grok.efforts.is_empty());

        let pinned = CursorAcpProvider::new(
            "cursor",
            std::env::temp_dir(),
            "cursor-agent",
            Some("gpt-5.6-sol".into()),
            vec!["gpt-5.6-sol".into()],
            false,
            CursorMode::Agent,
            900,
        )
        .unwrap();
        assert_eq!(pinned.default_model(), "gpt-5.6-sol");
        assert_eq!(
            pinned
                .models()
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>(),
            vec!["gpt-5.6-sol".to_string()]
        );
    }

    #[test]
    fn an_empty_command_or_absurd_timeout_is_refused() {
        assert!(CursorAcpProvider::new(
            "cursor",
            std::env::temp_dir(),
            "  ",
            None,
            Vec::new(),
            false,
            CursorMode::Agent,
            900
        )
        .is_err());
        assert!(CursorAcpProvider::new(
            "cursor",
            std::env::temp_dir(),
            "cursor-agent",
            None,
            Vec::new(),
            false,
            CursorMode::Agent,
            0
        )
        .is_err());
    }

    /// A `cursor-agent` that hung while starting held the chat for the whole
    /// `timeout_secs`, 900 s by default, before anything said so.
    #[tokio::test]
    async fn a_cli_that_never_finishes_starting_fails_on_the_start_up_limit() {
        let mut silent = if cfg!(windows) {
            let mut cmd = tokio::process::Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "sleep 60"]);
            cmd
        };
        silent.kill_on_drop(true);
        let mut process = JsonlProcess::spawn_command(silent, "silent fixture")
            .await
            .unwrap();
        let mut provider = provider();
        provider.startup_limit = Duration::from_secs(1);
        let req = TurnRequest {
            model: "composer-2.5".into(),
            system: None,
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        let started = Instant::now();
        let error = rpc_request(
            &mut process,
            &mut 1,
            "initialize",
            initialize_params(),
            &provider,
            &req,
            &mut TurnState::default(),
            &mut |_| {},
        )
        .await
        .map_err(|error| {
            super::super::cli_startup_error("Cursor", provider.timeout_for("initialize"), error)
        })
        .expect_err("a silent CLI never answers initialize");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(
            error.turn_message(),
            "Cursor did not finish starting within 1 seconds."
        );
        // Everything after the handshake keeps the configured limit.
        assert_eq!(
            provider.timeout_for("session/prompt"),
            Duration::from_secs(900)
        );
    }

    /// An unknown request got `result: null`, which no ACP method accepts.
    #[tokio::test]
    async fn a_request_zest_does_not_handle_gets_method_not_found() {
        let req = TurnRequest {
            model: "composer-2.5".into(),
            system: None,
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        for method in [
            "fs/read_text_file",
            "terminal/create",
            "cursor/something_new",
        ] {
            let error = server_request_result(method, Some(&json!({})), &req, &mut |_| {})
                .await
                .expect_err("an unknown request is an error, not a null result");
            assert_eq!(error["code"], -32601, "{method}");
            assert_eq!(
                error["message"],
                format!("Zest does not handle `{method}`.")
            );
        }
        assert_eq!(
            server_request_result("cursor/create_plan", None, &req, &mut |_| {}).await,
            Ok(json!({"approved": false}))
        );
    }

    #[test]
    fn only_the_newest_user_message_is_sent_because_cursor_keeps_the_thread() {
        let req = TurnRequest {
            model: "composer-2.5".into(),
            system: Some(SystemPrompt::new("be brief")),
            messages: vec![
                Message::user_text("first"),
                Message::assistant(vec![json!({"type": "text", "text": "answer"})]),
                Message::user_text("second"),
            ],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        let prompt = prompt_for_turn(&req);
        assert!(prompt.starts_with("be brief"), "{prompt}");
        assert!(prompt.ends_with("second"), "{prompt}");
        assert!(!prompt.contains("first"), "{prompt}");
        let fresh = prompt_for_fresh_session(&req);
        assert!(fresh.contains("first"));
        assert!(fresh.contains("answer"));
        assert!(fresh.contains("second"));
    }

    /// A host that records what it was asked and answers with a fixed decision.
    struct RecordingHost {
        policy: Arc<std::sync::Mutex<crate::tools::approval::ApprovalPolicy>>,
        decision: ApprovalDecision,
        prepared: std::sync::Mutex<Vec<String>>,
        asked: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingHost {
        fn new(
            mode: crate::tools::approval::ApprovalMode,
            decision: ApprovalDecision,
        ) -> Arc<Self> {
            Arc::new(Self {
                policy: Arc::new(std::sync::Mutex::new(
                    crate::tools::approval::ApprovalPolicy::new(mode),
                )),
                decision,
                prepared: std::sync::Mutex::new(Vec::new()),
                asked: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ProviderInteractionHost for RecordingHost {
        fn approval_policy(
            &self,
        ) -> Option<Arc<std::sync::Mutex<crate::tools::approval::ApprovalPolicy>>> {
            Some(self.policy.clone())
        }

        async fn prepare_command_approval(&self, approval_id: &str) {
            self.prepared.lock().unwrap().push(approval_id.to_string());
        }

        async fn decide_command(&self, request: ProviderCommandRequest) -> ApprovalDecision {
            // The waiter must already exist, or Allow lands on nothing and the
            // card retires as expired.
            assert!(
                self.prepared.lock().unwrap().contains(&request.approval_id),
                "decide_command reached an unprepared approval"
            );
            self.asked.lock().unwrap().push(request.command);
            self.decision
        }
    }

    fn request(title: &str) -> Value {
        json!({
            "toolCall": {"toolCallId": "call-a-1\nfc_b_0", "title": title, "kind": "execute"},
            "options": [
                {"optionId": "allow-once"},
                {"optionId": "allow-always"},
                {"optionId": "reject-once"}
            ]
        })
    }

    #[tokio::test]
    async fn allow_for_session_sticks_so_the_next_command_does_not_ask_again() {
        let host = RecordingHost::new(
            crate::tools::approval::ApprovalMode::Manual,
            ApprovalDecision::AllowSession,
        );
        let interaction: Arc<dyn ProviderInteractionHost> = host.clone();
        let mut sink = |_: StreamEvent<'_>| {};

        let first =
            permission_result(&request("`ls -la`"), Some(interaction.clone()), &mut sink).await;
        assert_eq!(first.pointer("/outcome/optionId").unwrap(), "allow-once");
        assert_eq!(host.asked.lock().unwrap().len(), 1);

        // The grant is per tool, so a *different* command is covered too. Without
        // remember_session_grant this asked again and the button meant nothing.
        let second =
            permission_result(&request("`git status`"), Some(interaction), &mut sink).await;
        assert_eq!(second.pointer("/outcome/optionId").unwrap(), "allow-once");
        assert_eq!(
            host.asked.lock().unwrap().len(),
            1,
            "the session grant was not remembered"
        );
    }

    #[tokio::test]
    async fn auto_mode_skips_the_card_for_a_safe_command_title() {
        let host = RecordingHost::new(
            crate::tools::approval::ApprovalMode::Auto,
            ApprovalDecision::Deny,
        );
        let interaction: Arc<dyn ProviderInteractionHost> = host.clone();
        let mut sink = |_: StreamEvent<'_>| {};

        let answer =
            permission_result(&request("`git status`"), Some(interaction), &mut sink).await;
        assert_eq!(answer.pointer("/outcome/optionId").unwrap(), "allow-once");
        assert!(
            host.asked.lock().unwrap().is_empty(),
            "Auto should not draw a card for a safe command"
        );
    }

    #[tokio::test]
    async fn a_denial_is_answered_and_never_reaches_the_wire_as_an_allow() {
        let host = RecordingHost::new(
            crate::tools::approval::ApprovalMode::Manual,
            ApprovalDecision::Deny,
        );
        let interaction: Arc<dyn ProviderInteractionHost> = host.clone();
        let mut sink = |_: StreamEvent<'_>| {};
        let answer = permission_result(&request("`rm -rf /`"), Some(interaction), &mut sink).await;
        assert_eq!(answer.pointer("/outcome/optionId").unwrap(), "reject-once");
    }

    /// No later Cursor update carries the minted id, so the card has to be closed
    /// when the user decides, or it sits at "awaiting approval" for the whole chat.
    #[tokio::test]
    async fn a_decided_approval_closes_its_card() {
        for (decision, allowed) in [
            (ApprovalDecision::AllowOnce, true),
            (ApprovalDecision::Deny, false),
        ] {
            let host = RecordingHost::new(crate::tools::approval::ApprovalMode::Manual, decision);
            let interaction: Arc<dyn ProviderInteractionHost> = host.clone();
            let mut drawn = Vec::new();
            let mut closed = Vec::new();
            let mut sink = |event: StreamEvent<'_>| match event {
                StreamEvent::ApprovalNeeded { approval_id, .. } => drawn.push(approval_id),
                StreamEvent::ToolCallResult { id, is_error, .. } => {
                    closed.push((id.to_string(), is_error))
                }
                _ => {}
            };
            permission_result(&request("`cargo build`"), Some(interaction), &mut sink).await;
            assert_eq!(drawn.len(), 1);
            assert_eq!(closed, [(drawn[0].clone(), !allowed)]);
        }
    }

    /// Cursor never asks before an edit, so Plan is passed on as Cursor's own
    /// `plan`; the other chat modes keep the configured mode.
    #[test]
    fn a_chat_in_plan_runs_cursor_in_plan_mode() {
        let provider = provider();
        let turn = |mode: Option<crate::tools::approval::ApprovalMode>| TurnRequest {
            model: "composer-2.5".into(),
            system: None,
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: mode.map(|mode| {
                RecordingHost::new(mode, ApprovalDecision::Deny) as Arc<dyn ProviderInteractionHost>
            }),
            cancel: None,
        };
        use crate::tools::approval::ApprovalMode::*;
        assert_eq!(provider.mode_for(&turn(Some(Plan))), CursorMode::Plan);
        for mode in [Manual, AcceptEdits, Auto, Bypass] {
            assert_eq!(
                provider.mode_for(&turn(Some(mode))),
                CursorMode::Agent,
                "{mode:?}"
            );
        }
        assert_eq!(provider.mode_for(&turn(None)), CursorMode::Agent);
    }

    /// Cursor's rejections used to be internal text, shown as "Try again."
    #[test]
    fn a_rejection_reaches_the_chat_in_cursor_s_words() {
        let error = protocol_error(
            "session/new",
            &json!({"code": -32602, "message": "Invalid params", "data": {"message": "cwd must be absolute"}}),
        );
        assert_eq!(
            error.turn_message(),
            "Cursor rejected `session/new`: cwd must be absolute"
        );
    }

    /// The reported failure: the sign-in hint fired only when Zest's snapshot
    /// of Cursor's files, taken at start-up, said signed out, and only on
    /// `session/new`. A sign-in that expired later read "Cursor rejected …".
    #[test]
    fn auth_required_means_sign_in_whatever_the_snapshot_said() {
        let signed_out =
            "Cursor is not signed in. Run `cursor-agent login`, then send your message again.";
        for (method, error) in [
            (
                "session/new",
                json!({"code": -32000, "message": "Internal error", "data": {"message": "Authentication required"}}),
            ),
            (
                "session/prompt",
                json!({"code": -32000, "message": "Authentication required"}),
            ),
            (
                "session/load",
                json!({"code": -32603, "message": "Internal error", "data": {"message": "authentication required: token expired"}}),
            ),
        ] {
            assert_eq!(
                protocol_error(method, &error).turn_message(),
                signed_out,
                "{method}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn the_card_id_is_ours_because_cursors_own_id_contains_a_newline() {
        let host = RecordingHost::new(
            crate::tools::approval::ApprovalMode::Manual,
            ApprovalDecision::AllowOnce,
        );
        let interaction: Arc<dyn ProviderInteractionHost> = host.clone();
        let mut seen = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ApprovalNeeded { approval_id, .. } = event {
                seen.push(approval_id);
            }
        };
        permission_result(&request("`ls`"), Some(interaction), &mut sink).await;
        let id = seen.first().expect("a card was drawn");
        assert!(!id.contains('\n'), "{id}");
        assert_eq!(
            host.prepared.lock().unwrap().as_slice(),
            std::slice::from_ref(id)
        );
    }

    #[test]
    fn a_status_only_update_keeps_the_name_the_tool_call_gave_it() {
        let mut state = TurnState::default();
        let mut rows = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ProviderActivity { title, status, .. } = event {
                rows.push(format!("{title}|{status}"));
            }
        };
        let call = json!({"update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "`ls -la`",
            "status": "pending"
        }});
        // Cursor names a call once and then sends status-only updates. The
        // desktop upserts by id and takes whatever title arrives, so emitting a
        // placeholder turned every row into "Working".
        let progress = json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "in_progress"
        }});
        let done = json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed"
        }});
        for update in [&call, &progress, &done] {
            absorb_notification("session/update", Some(update), &mut state, &mut sink);
        }
        assert_eq!(
            rows,
            vec![
                "`ls -la`|pending",
                "`ls -la`|in_progress",
                "`ls -la`|completed"
            ]
        );
    }

    #[test]
    fn a_later_title_replaces_the_earlier_one() {
        // Cursor does re-title a call once its input is known — `Find` becomes
        // ``Find `README*```. A remembered name must not freeze the first one.
        let mut state = TurnState::default();
        let mut rows = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ProviderActivity { title, .. } = event {
                rows.push(title.to_string());
            }
        };
        for update in [
            json!({"update": {"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Find", "status": "pending"}}),
            json!({"update": {"sessionUpdate": "tool_call_update", "toolCallId": "c", "title": "Find `README*`"}}),
            json!({"update": {"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed"}}),
        ] {
            absorb_notification("session/update", Some(&update), &mut state, &mut sink);
        }
        assert_eq!(rows, vec!["Find", "Find `README*`", "Find `README*`"]);
    }

    #[test]
    fn a_permission_answer_never_upgrades_itself_to_allow_always() {
        // Cursor writes allow-always into the user's global CLI allowlist,
        // where it outlives the turn. Zest must never select it.
        let params = json!({"options": [
            {"optionId": "allow-once"},
            {"optionId": "allow-always"},
            {"optionId": "reject-once"}
        ]});
        assert_eq!(pick_option(&params, true).as_deref(), Some("allow-once"));
        assert_eq!(pick_option(&params, false).as_deref(), Some("reject-once"));
        // A list that offers only `always` options is cancelled, not upgraded,
        // and no id that was not offered is sent.
        let only_always = json!({"options": [
            {"optionId": "proceed_always", "kind": "allow_always"},
            {"optionId": "never", "kind": "reject_always"}
        ]});
        assert_eq!(pick_option(&only_always, true), None);
        assert_eq!(
            selected(&only_always, false),
            json!({"outcome": {"outcome": "cancelled"}})
        );
    }

    /// The reported failure: options were matched by their id string, so an
    /// agent that labels them differently got an id it never offered.
    #[test]
    fn options_are_chosen_by_kind_whatever_their_ids() {
        let params = json!({"options": [
            {"optionId": "proceed_always", "name": "Always", "kind": "allow_always"},
            {"optionId": "proceed_once", "name": "Allow", "kind": "allow_once"},
            {"optionId": "cancel", "name": "Reject", "kind": "reject_once"}
        ]});
        assert_eq!(
            selected(&params, true),
            json!({"outcome": {"outcome": "selected", "optionId": "proceed_once"}})
        );
        assert_eq!(
            selected(&params, false),
            json!({"outcome": {"outcome": "selected", "optionId": "cancel"}})
        );
        // A kind that says `always` wins over an id that says `once`.
        let mislabelled = json!({"options": [
            {"optionId": "allow-once", "kind": "allow_always"}
        ]});
        assert_eq!(pick_option(&mislabelled, true), None);
    }

    #[test]
    fn text_and_thinking_chunks_are_separated_and_only_text_is_kept() {
        let mut state = TurnState::default();
        let mut events = Vec::new();
        let mut sink = |event: StreamEvent<'_>| match event {
            StreamEvent::Text(text) => events.push(format!("text:{text}")),
            StreamEvent::Thinking(text) => events.push(format!("think:{text}")),
            StreamEvent::ProviderActivity { title, status, .. } => {
                events.push(format!("activity:{title}:{status}"))
            }
            _ => {}
        };
        let update = |kind: &str, text: &str| json!({"update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}}});
        absorb_notification(
            "session/update",
            Some(&update("agent_thought_chunk", "hmm")),
            &mut state,
            &mut sink,
        );
        absorb_notification(
            "session/update",
            Some(&update("agent_message_chunk", "hello")),
            &mut state,
            &mut sink,
        );
        absorb_notification(
            "session/update",
            Some(&json!({"update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "`ls`",
                "status": "pending"
            }})),
            &mut state,
            &mut sink,
        );
        // Cursor's IDE-only notifications are dropped rather than half-rendered.
        absorb_notification(
            "cursor/update_todos",
            Some(&json!({})),
            &mut state,
            &mut sink,
        );

        assert_eq!(state.text, "hello");
        assert_eq!(
            events,
            vec!["think:hmm", "text:hello", "activity:`ls`:pending"]
        );
    }

    /// The reported failure: Stop dropped the Cursor process, and the warm
    /// session went with it.
    #[tokio::test]
    async fn a_stopped_prompt_is_cancelled_and_the_session_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let provider = CursorAcpProvider::new(
            "cursor",
            temp.path(),
            crate::tools::external_agent::fixture_binary().to_string_lossy(),
            None,
            vec!["cursor-stop".into()],
            false,
            CursorMode::Agent,
            60,
        )
        .unwrap();
        let cancel = crate::cancel::CancelToken::new();
        let req = TurnRequest {
            model: "cursor-stop".into(),
            system: None,
            messages: vec![Message::user_text("long task")],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: Some(cancel.clone()),
        };
        let mut text = String::new();
        let error = tokio::time::timeout(
            Duration::from_secs(60),
            provider.run_turn(&req, &mut |event| {
                if let StreamEvent::Text(delta) = event {
                    text.push_str(delta);
                    cancel.cancel();
                }
            }),
        )
        .await
        .expect("a stop does not hang")
        .expect_err("a stopped prompt is not a completed one");

        assert!(matches!(error, HarnessError::Cancelled), "{error:?}");
        assert_eq!(text, "working");
        let mut slot = provider.connection.lock().await;
        let kept = slot.as_mut().expect("the process and session are kept");
        assert!(kept.process.is_running());
        assert_eq!(kept.session_id, "s-1");
    }

    /// The reported failure: after a restart, a model change or another chat's
    /// turn, Cursor opened `session/new` and Zest replayed the transcript as
    /// text, though Cursor still had the session.
    #[tokio::test]
    async fn a_stored_session_is_loaded_and_its_replay_is_not_the_answer() {
        let (answer, streamed, rows, session) = continue_stored_session("cursor-load").await;
        assert_eq!(answer, "loaded answer");
        assert_eq!(
            streamed, "loaded answer",
            "the replayed history is not shown again"
        );
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(
            session,
            Some(super::super::ProviderSessionRef::CursorAcp {
                session_id: "stored-1".into()
            })
        );
    }

    #[tokio::test]
    async fn a_session_that_cannot_be_loaded_falls_back_to_a_fresh_one() {
        let (answer, _, rows, session) = continue_stored_session("cursor-load-fails").await;
        assert_eq!(answer, "fresh answer");
        assert_eq!(
            rows,
            ["restarted: Started a new Cursor session: the saved one could not be loaded"]
        );
        assert_eq!(
            session,
            Some(super::super::ProviderSessionRef::CursorAcp {
                session_id: "s-new".into()
            })
        );
    }

    /// Runs one turn on a fresh fixture process that was asked to continue
    /// session `stored-1`, and returns the answer, the streamed text, the rows
    /// and the session carried forward.
    async fn continue_stored_session(
        scenario: &str,
    ) -> (
        String,
        String,
        Vec<String>,
        Option<super::super::ProviderSessionRef>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let provider = CursorAcpProvider::new(
            "cursor",
            temp.path(),
            crate::tools::external_agent::fixture_binary().to_string_lossy(),
            None,
            vec![scenario.to_string()],
            false,
            CursorMode::Agent,
            60,
        )
        .unwrap();
        let req = TurnRequest {
            model: scenario.into(),
            system: None,
            messages: vec![
                Message::user_text("earlier question"),
                Message::assistant(vec![json!({"type": "text", "text": "earlier answer"})]),
                Message::user_text("new question"),
            ],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: Some(super::super::ProviderSessionRef::CursorAcp {
                session_id: "stored-1".into(),
            }),
            interaction: None,
            cancel: None,
        };
        let mut streamed = String::new();
        let mut rows = Vec::new();
        let completion = tokio::time::timeout(
            Duration::from_secs(60),
            provider.run_turn(&req, &mut |event| match event {
                StreamEvent::Text(text) => streamed.push_str(text),
                StreamEvent::ProviderActivity { title, status, .. } => {
                    rows.push(format!("{status}: {title}"))
                }
                _ => {}
            }),
        )
        .await
        .expect("the turn does not hang")
        .expect("the turn completes");
        let answer = completion.content[0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (answer, streamed, rows, completion.provider_session)
    }
}
