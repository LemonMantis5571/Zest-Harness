//! Native Codex app-server provider.
//!
//! Codex owns its authenticated account and its coding loop. Zest supplies the
//! workspace, parent instructions, approvals, and a durable thread reference;
//! it never reads or forwards Codex credentials.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::claude_control::{preview_permission, remember_session_grant, settle_card, Surface};
use super::session::{is_process_exit, JsonlProcess};
use super::{
    catalogue, Completion, EffortPolicy, ModelSpec, Provider, ProviderCommandRequest,
    ProviderFileChangeRequest, ProviderInteractionHost, ProviderQuestionRequest,
    ProviderSessionRef, StreamEvent, SystemPrompt, TurnRequest, CODEX_KNOWN_MODELS,
};
use crate::anthropic::types::Usage;
use crate::auth::{detect_codex_cli, AuthStatus};
use crate::config::DEFAULT_CODEX_MODEL;
use crate::error::{HarnessError, Result, PROVIDER_MESSAGE_PREFIX};
use crate::thread::new_id;
use crate::tools::approval::{
    ApprovalDecision, ApprovalMode, ApprovalPolicy, PolicyOutcome, ToolRisk,
};
use crate::tools::bash::auto_eligible_for_external_provider;
use crate::tools::external_agent::{
    prepare_external_command, resolve_program, scrub_secret_environment,
    scrub_zest_secret_environment,
};
use crate::tools::sensitive::write_risk;

/// How every Codex app-server is started, for turns and model discovery alike.
///
/// stdio is the default transport, so no `--listen` flag: one that a build
/// did not know would stop every turn while model discovery, started without
/// it, still worked.
pub(super) const APP_SERVER_ARGS: &[&str] = &["app-server"];
/// How long a stopped turn gets to end after `turn/interrupt` before its
/// process is killed.
const INTERRUPT_GRACE: Duration = Duration::from_secs(10);
/// `thread/start.sandbox` is the CLI kebab-case enum.
const THREAD_SANDBOX_WRITE: &str = "workspace-write";
const THREAD_SANDBOX_READ_ONLY: &str = "read-only";
/// `turn/start.sandboxPolicy.type` is the app-server camelCase enum.
const TURN_SANDBOX_WRITE: &str = "workspaceWrite";
const TURN_SANDBOX_READ_ONLY: &str = "readOnly";
const CLIENT_NAME: &str = "zest";
const CLIENT_TITLE: &str = "Zest";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Tool names the session policy files Codex approvals under. Stable strings,
/// because a session grant is keyed on them: a per-call name would make "Allow
/// for session" grant something nothing can ever match again.
const COMMAND_TOOL: &str = "codex_command";
const FILE_CHANGE_TOOL: &str = "codex_file_change";

fn allowed(decision: ApprovalDecision) -> bool {
    matches!(
        decision,
        ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession
    )
}

/// Record "Allow for session" so the next call does not ask again.
///
/// Without this the button was indistinguishable from Allow once, which is the
/// bug `2ebb00a` fixed for Claude Code and this provider never picked up.
fn remember(
    policy: &Option<Arc<std::sync::Mutex<ApprovalPolicy>>>,
    decision: ApprovalDecision,
    surface: Surface,
    tool_name: &str,
    target: &str,
) {
    if decision != ApprovalDecision::AllowSession {
        return;
    }
    if let Some(policy) = policy {
        if let Ok(mut guard) = policy.lock() {
            remember_session_grant(&mut guard, surface, tool_name, target);
        }
    }
}

/// How Zest launches a Codex turn, by the chat's approval mode.
///
/// Auto and Accept edits get Codex's own Auto (`on-request` + `workspace-write`):
/// in-workspace edits and commands run without asking, anything that needs more
/// asks. Running them read-only instead made every edit, build and test ask, so
/// Auto behaved like Ask. Under a write sandbox Zest no longer sees a write
/// before it lands, so secret files are guarded after the fact (`guards_secrets`,
/// [`crate::secret_guard`]) — the `.env` that safety-fence once leaked still asks.
/// Ask and Plan stay read-only so every write asks or is refused.
struct CodexLaunchPolicy {
    approval_policy: &'static str,
    thread_sandbox: &'static str,
    turn_sandbox: &'static str,
}

impl CodexLaunchPolicy {
    /// Whether secret files have to be checked when the turn ends: Codex may write
    /// without asking, and the user has not chosen Bypass.
    fn guards_secrets(&self, mode: Option<ApprovalMode>) -> bool {
        self.thread_sandbox == THREAD_SANDBOX_WRITE && mode != Some(ApprovalMode::Bypass)
    }
}

fn launch_policy(
    has_host: bool,
    allow_tool_use: bool,
    mode: Option<ApprovalMode>,
) -> CodexLaunchPolicy {
    let write = |approval_policy| CodexLaunchPolicy {
        approval_policy,
        thread_sandbox: THREAD_SANDBOX_WRITE,
        turn_sandbox: TURN_SANDBOX_WRITE,
    };
    if has_host && allow_tool_use {
        match mode {
            Some(ApprovalMode::Bypass) => write("never"),
            Some(ApprovalMode::Auto | ApprovalMode::AcceptEdits) => write("on-request"),
            _ => CodexLaunchPolicy {
                approval_policy: "on-request",
                thread_sandbox: THREAD_SANDBOX_READ_ONLY,
                turn_sandbox: TURN_SANDBOX_READ_ONLY,
            },
        }
    } else if has_host {
        CodexLaunchPolicy {
            approval_policy: "on-request",
            thread_sandbox: THREAD_SANDBOX_READ_ONLY,
            turn_sandbox: TURN_SANDBOX_READ_ONLY,
        }
    } else if !allow_tool_use {
        // Provider-owned maintenance/side turns have no interaction host. They
        // must still be unable to mutate the workspace, even when the provider
        // owns its own agent loop and does not consult Zest's tool gate.
        CodexLaunchPolicy {
            approval_policy: "never",
            thread_sandbox: THREAD_SANDBOX_READ_ONLY,
            turn_sandbox: TURN_SANDBOX_READ_ONLY,
        }
    } else {
        CodexLaunchPolicy {
            approval_policy: "never",
            thread_sandbox: THREAD_SANDBOX_WRITE,
            turn_sandbox: TURN_SANDBOX_WRITE,
        }
    }
}

fn is_dead_connection_error(err: &HarnessError) -> bool {
    match err {
        HarnessError::PrematureEof => true,
        HarnessError::Other(msg) => msg.starts_with("provider stdin "),
        other => is_process_exit(other),
    }
}

struct CodexConnection {
    process: JsonlProcess,
    request_id: u64,
    /// The version `initialize` reported, for the turns that reuse it.
    cli_version: Option<String>,
    /// The threads this process has open, each with the `thread/start` settings it was opened
    /// with. The next turn on one goes straight to `turn/start`: `thread/resume` on an open
    /// thread makes Codex begin a new model session, which answers about 1.5 s later.
    open_threads: HashMap<String, Value>,
    /// A thread a warm-up opened for a new chat's first message, with its `thread/start`
    /// settings. Opening a thread takes about 2 s, and its first turn answers about 1.5 s
    /// sooner when it was opened a moment before. Codex keeps no record of a thread that
    /// never had a turn, so one left unused leaves nothing behind.
    spare_thread: Option<(String, Value)>,
}

/// Codex no longer has the thread open, as `turn/start` reports it.
fn is_thread_not_found(error: &HarnessError) -> bool {
    error.to_string().contains("thread not found")
}

/// Shared catalogue builder for both [`super::driver`] and [`CodexAppServerProvider`],
/// keeping the picker and live runtime identical.
pub(crate) fn model_catalogue(
    command: &str,
    configured_model: &str,
    configured_models: &[String],
    configured_efforts: &[String],
) -> (String, Vec<ModelSpec>, BTreeMap<String, String>) {
    let requested = {
        let trimmed = configured_model.trim();
        if trimmed.is_empty() {
            DEFAULT_CODEX_MODEL.to_string()
        } else {
            trimmed.to_string()
        }
    };
    if !configured_models.is_empty() {
        let specs = catalogue(
            &requested,
            configured_models,
            CODEX_KNOWN_MODELS,
            EffortPolicy::Standard(configured_efforts),
        );
        return (requested, specs, BTreeMap::new());
    }

    let discovered = super::codex_models::catalogue(command);
    let effective_default = if requested == DEFAULT_CODEX_MODEL
        && !discovered.models.iter().any(|model| model.id == requested)
    {
        discovered
            .default_model
            .clone()
            .unwrap_or_else(|| requested.clone())
    } else {
        requested
    };

    let mut models = discovered.models;
    if !configured_efforts.is_empty() {
        for spec in &mut models {
            spec.efforts = configured_efforts.to_vec();
        }
    }
    if !models.iter().any(|model| model.id == effective_default) {
        let fallback_efforts = if configured_efforts.is_empty() {
            super::default_efforts_for_model(&effective_default)
        } else {
            configured_efforts.to_vec()
        };
        models.insert(
            0,
            ModelSpec {
                context_window: super::context_window_for_model(&effective_default),
                supports_vision: super::model_supports_vision(&effective_default),
                id: effective_default.clone(),
                efforts: fallback_efforts,
                supports_tools: true,
                resolves_to: None,
                needs_cli: None,
            },
        );
    }
    (effective_default, models, discovered.upgrades)
}

pub struct CodexAppServerProvider {
    id: String,
    root: PathBuf,
    command: String,
    default_model: String,
    models: Arc<RwLock<Vec<ModelSpec>>>,
    upgrades: Arc<RwLock<BTreeMap<String, String>>>,
    configured_models: Vec<String>,
    /// Per-provider effort allow-list. Empty means the standard set.
    configured_efforts: Vec<String>,
    allow_mcp: bool,
    timeout_secs: u64,
    /// [`super::CLI_STARTUP_LIMIT`], shortened only by tests.
    startup_limit: Duration,
    auth: AuthStatus,
    connection: tokio::sync::Mutex<Option<CodexConnection>>,
    /// Turns running now. A turn takes the warm process out of `connection` and puts it back
    /// when it ends, so a warm-up meanwhile must not start a second process.
    turns_running: AtomicUsize,
}

/// Counts a running turn in [`CodexAppServerProvider::turns_running`] until dropped.
struct TurnRunning<'a>(&'a AtomicUsize);

impl<'a> TurnRunning<'a> {
    fn start(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for TurnRunning<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl CodexAppServerProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        root: impl Into<PathBuf>,
        command: impl Into<String>,
        model: impl Into<String>,
        models: Vec<String>,
        efforts: Vec<String>,
        allow_mcp: bool,
        timeout_secs: u64,
    ) -> Result<Self> {
        let command = command.into();
        if command.trim().is_empty() {
            return Err(HarnessError::Other(
                "Codex CLI command cannot be empty".into(),
            ));
        }
        if timeout_secs == 0 || timeout_secs > 3_600 {
            return Err(HarnessError::Other(
                "Codex CLI timeout_secs must be between 1 and 3600".into(),
            ));
        }
        let id = id.into();
        let raw_model = model.into();
        let (default_model, catalogue, upgrades) =
            model_catalogue(&command, &raw_model, &models, &efforts);
        Ok(Self {
            id,
            root: root.into(),
            command,
            default_model,
            models: Arc::new(RwLock::new(catalogue)),
            upgrades: Arc::new(RwLock::new(upgrades)),
            configured_models: models,
            configured_efforts: efforts,
            allow_mcp,
            timeout_secs,
            startup_limit: super::CLI_STARTUP_LIMIT,
            auth: detect_codex_cli(),
            connection: tokio::sync::Mutex::new(None),
            turns_running: AtomicUsize::new(0),
        })
    }

    pub fn allow_mcp(&self) -> bool {
        self.allow_mcp
    }

    /// Ask a short-lived app-server for its model catalogue. Only a successful
    /// response is cached; a failed discovery leaves configured/built-in models
    /// intact.
    pub async fn discover_models(&self) -> Result<Vec<ModelSpec>> {
        let mut process = self.spawn().await?;
        let mut request_id = 1_u64;
        let mut state = StreamState::default();
        self.initialize(
            &mut process,
            &mut request_id,
            None,
            None,
            &mut state,
            &mut |_event| {},
        )
        .await?;
        let response = rpc_request(
            &mut process,
            &mut request_id,
            "model/list",
            json!({"includeHidden": false}),
            self.timeout(),
            None,
            None,
            &mut state,
            &mut |_event| {},
        )
        .await?;
        let discovered = super::codex_models::parse_model_list(&response);
        let models = parse_models(&response, &self.default_model);
        if models.is_empty() {
            return Err(HarnessError::Other(
                "Codex model/list returned no usable models".into(),
            ));
        }
        super::codex_models::save_cache(&self.command, &discovered);
        if let Ok(mut cached) = self.models.write() {
            *cached = models.clone();
        }
        if let Ok(mut upgrades) = self.upgrades.write() {
            *upgrades = discovered.upgrades;
        }
        let _ = process.kill().await;
        Ok(models)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.max(1))
    }

    /// The limit on the `initialize` handshake: short, unless the configured
    /// limit is shorter still.
    fn startup_timeout(&self) -> Duration {
        self.timeout().min(self.startup_limit)
    }

    /// The `initialize` / `initialized` handshake, under the start-up limit.
    async fn initialize(
        &self,
        process: &mut JsonlProcess,
        request_id: &mut u64,
        cancel: Option<&crate::cancel::CancelToken>,
        interaction: Option<Arc<dyn ProviderInteractionHost>>,
        state: &mut StreamState,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<()> {
        let initialized = rpc_request(
            process,
            request_id,
            "initialize",
            json!({
                "clientInfo": {"name": CLIENT_NAME, "title": CLIENT_TITLE, "version": CLIENT_VERSION},
                "capabilities": {"experimentalApi": false}
            }),
            self.startup_timeout(),
            cancel,
            interaction,
            state,
            on_event,
        )
        .await
        .map_err(|error| super::cli_startup_error("Codex", self.startup_timeout(), error))?;
        state.cli_version = cli_version(&initialized);
        process.send(&json!({"method":"initialized"})).await
    }

    async fn spawn(&self) -> Result<JsonlProcess> {
        let args = APP_SERVER_ARGS
            .iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>();
        // Resolve before spawning: on Windows the Codex CLI is an npm `.cmd`
        // shim with no `.exe`, which a bare program name cannot reach.
        let mut command = tokio::process::Command::new(resolve_program(&self.command));
        command.args(&args).current_dir(&self.root);
        // Resolve the CLI against the user's current PATH, the same way the
        // Settings availability check does. Without this a desktop process
        // that predates the Codex install reports the CLI as available and
        // then fails to launch it.
        prepare_external_command(&mut command);
        // Codex authenticates through its own CLI-managed store, so Zest's
        // provider credentials are always withheld. When Codex is allowed to
        // run MCP servers those children need the user's own environment, so
        // only Zest's own keys are removed in that case.
        if self.allow_mcp {
            scrub_zest_secret_environment(&mut command, &[]);
        } else {
            scrub_secret_environment(&mut command, &[]);
        }
        JsonlProcess::spawn_command(command, &self.command).await
    }

    async fn spawn_initialized(
        &self,
        req: &TurnRequest,
        state: &mut StreamState,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<(JsonlProcess, u64)> {
        self.spawn_ready(
            req.cancel.as_ref(),
            req.interaction.clone(),
            state,
            on_event,
        )
        .await
    }

    /// Starts the app-server, runs the handshake and checks the sign-in: everything a turn
    /// needs before `thread/start`.
    async fn spawn_ready(
        &self,
        cancel: Option<&crate::cancel::CancelToken>,
        interaction: Option<Arc<dyn ProviderInteractionHost>>,
        state: &mut StreamState,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<(JsonlProcess, u64)> {
        let mut process = self.spawn().await?;
        let mut request_id = 1_u64;
        self.initialize(
            &mut process,
            &mut request_id,
            cancel,
            interaction.clone(),
            state,
            on_event,
        )
        .await?;
        // Zest's own guess comes from files on disk, once. Codex knows whether
        // it can make a request, so ask it before the turn starts, rather than
        // let the model call fail at the far end. An older Codex without
        // `account/read` goes on as before.
        let account = rpc_request(
            &mut process,
            &mut request_id,
            "account/read",
            json!({}),
            self.startup_timeout(),
            cancel,
            interaction,
            state,
            on_event,
        )
        .await;
        match account {
            Ok(account) if is_signed_out(&account) => {
                let _ = process.kill().await;
                return Err(super::cli_failure(
                    "codex_not_signed_in",
                    "Codex is not signed in. Run `codex login`, then send your message again.",
                ));
            }
            Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
            _ => {}
        }
        Ok((process, request_id))
    }

    /// The `thread/start` settings a turn for `req` opens its thread with.
    fn thread_params(&self, req: &TurnRequest) -> Value {
        let policy = launch_policy(
            req.interaction.is_some(),
            req.allow_tool_use,
            req.approval_mode(),
        );
        thread_start_params(
            &self.root,
            &req.model,
            policy.approval_policy,
            policy.thread_sandbox,
            req.system.as_ref(),
            self.allow_mcp && req.allow_tool_use,
            !req.allow_tool_use,
        )
    }

    async fn run_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        let _running = TurnRunning::start(&self.turns_running);
        let mut state = StreamState::default();
        let warm = {
            let mut guard = tokio::select! {
                guard = self.connection.lock() => guard,
                _ = crate::cancel::wait_cancel(req.cancel.as_ref()) => return Err(HarnessError::Cancelled),
            };
            guard
                .take()
                .and_then(|mut conn| conn.process.is_running().then_some(conn))
        };
        let (mut process, mut request_id, mut reused_process, mut open_threads, mut spare_thread) =
            match warm {
                Some(conn) => {
                    state.cli_version = conn.cli_version;
                    (
                        conn.process,
                        conn.request_id,
                        true,
                        conn.open_threads,
                        conn.spare_thread,
                    )
                }
                None => {
                    let (process, request_id) =
                        self.spawn_initialized(req, &mut state, on_event).await?;
                    (process, request_id, false, HashMap::new(), None)
                }
            };

        let mode = req.approval_mode();
        let policy = launch_policy(req.interaction.is_some(), req.allow_tool_use, mode);
        let thread_params = self.thread_params(req);
        // Set when a new chat's first turn uses the thread a warm-up opened for it.
        let mut from_spare = false;
        let mut resumed = false;
        let mut resume_failed = false;
        // Set when the thread was still open on this process and its resume was skipped.
        let mut kept_open = false;
        let requested_thread = match req.provider_session.as_ref() {
            Some(ProviderSessionRef::CodexAppServer { thread_id })
                if open_threads.get(thread_id) == Some(&thread_params) =>
            {
                kept_open = true;
                resumed = true;
                thread_id.clone()
            }
            Some(ProviderSessionRef::CodexAppServer { thread_id })
            | Some(ProviderSessionRef::CodexAppServerFork { thread_id }) => {
                let forking = matches!(
                    req.provider_session,
                    Some(ProviderSessionRef::CodexAppServerFork { .. })
                );
                let method = if forking {
                    "thread/fork"
                } else {
                    "thread/resume"
                };
                let params = add_thread_id(thread_params.clone(), thread_id, forking);
                let mut response = rpc_request(
                    &mut process,
                    &mut request_id,
                    method,
                    params.clone(),
                    self.timeout(),
                    req.cancel.as_ref(),
                    req.interaction.clone(),
                    &mut state,
                    on_event,
                )
                .await;
                if reused_process && response.as_ref().is_err_and(is_dead_connection_error) {
                    let _ = process.kill().await;
                    let (fresh, fresh_id) =
                        self.spawn_initialized(req, &mut state, on_event).await?;
                    process = fresh;
                    request_id = fresh_id;
                    reused_process = false;
                    open_threads.clear();
                    spare_thread = None;
                    response = rpc_request(
                        &mut process,
                        &mut request_id,
                        method,
                        params,
                        self.timeout(),
                        req.cancel.as_ref(),
                        req.interaction.clone(),
                        &mut state,
                        on_event,
                    )
                    .await;
                }
                match response {
                    Ok(value) => match parse_thread_id(&value) {
                        Some(child_id) if !forking || child_id != *thread_id => {
                            resumed = true;
                            child_id
                        }
                        _ => {
                            resume_failed = true;
                            String::new()
                        }
                    },
                    Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                    Err(_) => {
                        // A provider-native cursor is an optimization. If the
                        // server cannot resume it, the transcript remains the
                        // authority and we start a clean thread below.
                        resume_failed = true;
                        String::new()
                    }
                }
            }
            None => match spare_thread.take() {
                Some((spare, params)) if params == thread_params => {
                    from_spare = true;
                    spare
                }
                other => {
                    spare_thread = other;
                    String::new()
                }
            },
            _ => String::new(),
        };
        let mut thread_id = if requested_thread.is_empty() {
            let mut response = rpc_request(
                &mut process,
                &mut request_id,
                "thread/start",
                thread_params.clone(),
                self.timeout(),
                req.cancel.as_ref(),
                req.interaction.clone(),
                &mut state,
                on_event,
            )
            .await;
            if reused_process && response.as_ref().is_err_and(is_dead_connection_error) {
                let _ = process.kill().await;
                let (fresh, fresh_id) = self.spawn_initialized(req, &mut state, on_event).await?;
                process = fresh;
                request_id = fresh_id;
                open_threads.clear();
                spare_thread = None;
                response = rpc_request(
                    &mut process,
                    &mut request_id,
                    "thread/start",
                    thread_params.clone(),
                    self.timeout(),
                    req.cancel.as_ref(),
                    req.interaction.clone(),
                    &mut state,
                    on_event,
                )
                .await;
            }
            let response = response?;
            parse_thread_id(&response).ok_or_else(|| HarnessError::Stream {
                kind: "codex_protocol".into(),
                message: "thread/start returned no thread id".into(),
            })?
        } else {
            requested_thread
        };
        state.scope.thread_id = Some(thread_id.clone());
        open_threads.insert(thread_id.clone(), thread_params.clone());

        if resume_failed {
            on_event(StreamEvent::ProviderActivity {
                id: "codex-session",
                title: "Restored from saved conversation",
                status: "restarted",
            });
        }
        let prompt = prompt_for_turn(req, req.provider_session.is_none() || !resumed);
        let secrets = if policy.guards_secrets(mode) {
            crate::secret_guard::snapshot(&self.root).await
        } else {
            None
        };
        let mut turn_params = json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": prompt}],
            "model": &req.model,
            "effort": req.effort.as_deref().map(normalize_effort),
            "approvalPolicy": policy.approval_policy,
            "cwd": self.root.to_string_lossy(),
            "sandboxPolicy": turn_sandbox_policy(policy.turn_sandbox, &self.root),
        });
        let mut turn_response = rpc_request(
            &mut process,
            &mut request_id,
            "turn/start",
            turn_params.clone(),
            self.timeout(),
            req.cancel.as_ref(),
            req.interaction.clone(),
            &mut state,
            on_event,
        )
        .await;
        if kept_open && turn_response.as_ref().is_err_and(is_thread_not_found) {
            // Codex let go of the thread since the last turn: open it again and send once more.
            rpc_request(
                &mut process,
                &mut request_id,
                "thread/resume",
                add_thread_id(thread_params.clone(), &thread_id, false),
                self.timeout(),
                req.cancel.as_ref(),
                req.interaction.clone(),
                &mut state,
                on_event,
            )
            .await?;
            turn_response = rpc_request(
                &mut process,
                &mut request_id,
                "turn/start",
                turn_params,
                self.timeout(),
                req.cancel.as_ref(),
                req.interaction.clone(),
                &mut state,
                on_event,
            )
            .await;
        } else if from_spare && turn_response.as_ref().is_err_and(is_thread_not_found) {
            // Codex let go of the thread opened ahead of the turn: open a new one instead.
            open_threads.remove(&thread_id);
            let response = rpc_request(
                &mut process,
                &mut request_id,
                "thread/start",
                thread_params.clone(),
                self.timeout(),
                req.cancel.as_ref(),
                req.interaction.clone(),
                &mut state,
                on_event,
            )
            .await?;
            thread_id = parse_thread_id(&response).ok_or_else(|| HarnessError::Stream {
                kind: "codex_protocol".into(),
                message: "thread/start returned no thread id".into(),
            })?;
            state.scope.thread_id = Some(thread_id.clone());
            open_threads.insert(thread_id.clone(), thread_params.clone());
            turn_params["threadId"] = json!(thread_id);
            turn_response = rpc_request(
                &mut process,
                &mut request_id,
                "turn/start",
                turn_params,
                self.timeout(),
                req.cancel.as_ref(),
                req.interaction.clone(),
                &mut state,
                on_event,
            )
            .await;
        }
        let turn_response = turn_response?;
        let mut turn_id = parse_turn_id(&turn_response);
        state.scope.turn_id = turn_id.clone();
        // Set when a Stop ended the turn the way Codex expects, so the process
        // and its thread can be kept.
        let mut stopped_cleanly = false;

        let outcome: Result<()> = async {
            loop {
                let message = match process.next(self.timeout(), req.cancel.as_ref()).await {
                    Ok(Some(message)) => message,
                    Ok(None) => return Err(process.exited_error().await),
                    Err(HarnessError::Cancelled) => {
                        if let Some(turn_id) = turn_id.as_deref() {
                            stopped_cleanly = interrupt_turn(
                                &mut process,
                                &mut request_id,
                                &thread_id,
                                turn_id,
                                INTERRUPT_GRACE,
                            )
                            .await;
                        }
                        return Err(HarnessError::Cancelled);
                    }
                    Err(error) => return Err(error),
                };
                if is_response_for(&message, request_id.saturating_sub(1)) {
                    if let Some(value) = message.get("result") {
                        turn_id = parse_turn_id(value).or(turn_id);
                        state.scope.turn_id = turn_id.clone();
                    }
                    if message.get("error").is_some() {
                        return Err(protocol_error(
                            "turn/start",
                            &message,
                            state.cli_version.as_deref(),
                        ));
                    }
                    continue;
                }
                if message.get("method").is_some() {
                    let done = handle_message(
                        &mut process,
                        &message,
                        &mut state,
                        req.interaction.clone(),
                        on_event,
                    )
                    .await?;
                    if done {
                        break;
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Some(secrets) = secrets {
            crate::secret_guard::settle(
                &secrets,
                outcome.is_ok(),
                "Codex",
                FILE_CHANGE_TOOL,
                &[],
                req.interaction.clone(),
                on_event,
            )
            .await;
        }
        if let Err(error) = outcome {
            if stopped_cleanly {
                self.keep_warm(CodexConnection {
                    process,
                    request_id,
                    cli_version: state.cli_version.clone(),
                    open_threads,
                    spare_thread,
                })
                .await;
            }
            return Err(error);
        }

        if state.text.trim().is_empty() {
            return Err(super::cli_failure(
                "codex_empty_answer",
                "Codex finished the turn without an answer.",
            ));
        }
        let completion = Completion {
            content: vec![json!({"type":"text", "text": state.text})],
            stop_reason: Some("end_turn".into()),
            usage: state.usage,
            usage_available: state.usage_available,
            limits: None,
            served_model: state.served_model,
            provider_session: Some(ProviderSessionRef::CodexAppServer { thread_id }),
        };
        let _ = turn_id;
        self.keep_warm(CodexConnection {
            process,
            request_id,
            cli_version: state.cli_version.clone(),
            open_threads,
            spare_thread,
        })
        .await;
        Ok(completion)
    }

    /// Keep a live process for the next turn, unless another turn already
    /// left one.
    async fn keep_warm(&self, mut conn: CodexConnection) {
        if conn.process.is_running() {
            let mut slot = self.connection.lock().await;
            if slot.is_none() {
                *slot = Some(conn);
                return;
            }
        }
        let _ = conn.process.kill().await;
    }
}

#[async_trait]
impl Provider for CodexAppServerProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn models(&self) -> Vec<ModelSpec> {
        self.models
            .read()
            .map(|models| models.clone())
            .unwrap_or_else(|_| {
                catalogue(
                    &self.default_model,
                    &self.configured_models,
                    CODEX_KNOWN_MODELS,
                    EffortPolicy::Standard(&self.configured_efforts),
                )
            })
    }

    fn successor_model(&self, model: &str) -> Option<String> {
        let upgrades = self.upgrades.read().ok()?;
        let target = upgrades.get(model)?;
        self.models()
            .iter()
            .any(|spec| spec.id == *target)
            .then(|| target.clone())
    }

    fn auth_status(&self) -> AuthStatus {
        self.auth.clone()
    }

    fn owns_agent_loop(&self) -> bool {
        true
    }

    fn keeps_warm_process(&self) -> bool {
        true
    }

    async fn warm_up(&self, next: &TurnRequest) -> Result<()> {
        if self.turns_running.load(Ordering::SeqCst) > 0 {
            return Ok(());
        }
        // Held until the thread is open, so a turn sent meanwhile waits and then uses it.
        // Warm-ups wait their turn, as when chats are opened one after another; one that gets
        // the connection while a turn runs or waits for it gives way.
        let mut slot = self.connection.lock().await;
        if self.turns_running.load(Ordering::SeqCst) > 0 {
            return Ok(());
        }
        let mut state = StreamState::default();
        let mut conn = match slot
            .take()
            .and_then(|mut conn| conn.process.is_running().then_some(conn))
        {
            Some(conn) => conn,
            None => {
                let (process, request_id) = self
                    .spawn_ready(None, None, &mut state, &mut |_| {})
                    .await?;
                CodexConnection {
                    process,
                    request_id,
                    cli_version: state.cli_version.clone(),
                    open_threads: HashMap::new(),
                    spare_thread: None,
                }
            }
        };
        let params = self.thread_params(next);
        let open = match next.provider_session.as_ref() {
            None if conn.spare_thread.as_ref().map(|(_, seen)| seen) != Some(&params) => {
                Some(("thread/start", params.clone(), None))
            }
            Some(ProviderSessionRef::CodexAppServer { thread_id })
                if conn.open_threads.get(thread_id) != Some(&params) =>
            {
                let resume = add_thread_id(params.clone(), thread_id, false);
                Some(("thread/resume", resume, Some(thread_id.clone())))
            }
            _ => None,
        };
        if let Some((method, request, chat_thread)) = open {
            let opened = rpc_request(
                &mut conn.process,
                &mut conn.request_id,
                method,
                request,
                self.timeout(),
                None,
                None,
                &mut state,
                &mut |_| {},
            )
            .await
            .ok()
            .and_then(|response| parse_thread_id(&response));
            // Nothing opened leaves the turn to open its thread itself, as before.
            match (opened, chat_thread) {
                (Some(id), None) => conn.spare_thread = Some((id, params)),
                (Some(id), Some(chat_thread)) if id == chat_thread => {
                    conn.open_threads.insert(id, params);
                }
                _ => {}
            }
        }
        *slot = Some(conn);
        Ok(())
    }

    async fn stream_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        if req
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(HarnessError::Cancelled);
        }
        self.run_turn(req, on_event).await
    }
}

#[derive(Default)]
struct StreamState {
    text: String,
    usage: Usage,
    usage_available: bool,
    served_model: Option<String>,
    /// Paths/diffs from `item/started` fileChange items, keyed by item id.
    /// The later `requestApproval` often names only `itemId`.
    pending_file_changes: HashMap<String, (String, String)>,
    /// Human-readable titles for active Codex tool items, keyed by item id.
    activity_titles: HashMap<String, String>,
    /// The agent message the last text delta belonged to.
    text_item: Option<String>,
    /// Which thread and turn this stream answers.
    scope: TurnScope,
    /// The Codex version this process reported, to name in a rejection.
    cli_version: Option<String>,
}

/// The thread and turn a Codex stream answers, and the subagent threads Codex
/// started under it.
///
/// The app-server is one process for every chat on the provider, and Codex
/// subagents run as threads on the same connection. Without this, another
/// thread's `turn/completed` ended the turn early and its text was spliced
/// into the answer.
#[derive(Default)]
struct TurnScope {
    thread_id: Option<String>,
    turn_id: Option<String>,
    child_threads: HashSet<String>,
}

/// Where a notification belongs relative to the [`TurnScope`].
#[derive(Debug, PartialEq, Eq)]
enum Belongs {
    /// This turn, or a message that names no thread.
    Turn,
    /// A subagent thread under this turn's thread: activity only.
    Subagent,
    /// Another thread, or an earlier turn on this thread.
    Elsewhere,
}

impl TurnScope {
    fn belongs(&self, params: &Value) -> Belongs {
        let (Some(active), Some(thread)) = (
            self.thread_id.as_deref(),
            params.get("threadId").and_then(Value::as_str),
        ) else {
            return Belongs::Turn;
        };
        if thread == active {
            let turn = params
                .get("turnId")
                .or_else(|| params.get("turn").and_then(|turn| turn.get("id")))
                .and_then(Value::as_str);
            return match (self.turn_id.as_deref(), turn) {
                (Some(ours), Some(theirs)) if ours != theirs => Belongs::Elsewhere,
                _ => Belongs::Turn,
            };
        }
        if self.child_threads.contains(thread) {
            Belongs::Subagent
        } else {
            Belongs::Elsewhere
        }
    }

    /// Records a subagent thread from `thread/started` when its parent is this
    /// turn's thread or one of its subagents.
    fn note_thread_started(&mut self, params: &Value) {
        let Some(thread) = params.get("thread") else {
            return;
        };
        let Some(id) = thread.get("id").and_then(Value::as_str) else {
            return;
        };
        let parent = thread
            .get("parentThreadId")
            .and_then(Value::as_str)
            .or_else(|| {
                thread
                    .pointer("/source/subAgent/thread_spawn/parent_thread_id")
                    .and_then(Value::as_str)
            });
        let Some(parent) = parent else {
            return;
        };
        if self.thread_id.as_deref() == Some(parent) || self.child_threads.contains(parent) {
            self.child_threads.insert(id.to_string());
        }
    }
}

/// What a subagent thread may show in this turn: its activity rows, never its
/// words, usage or end.
fn subagent_may_show(method: &str) -> bool {
    matches!(
        method,
        "item/started"
            | "item/updated"
            | "item/completed"
            | "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
    )
}

/// Ask Codex to stop a turn and wait up to `grace` for it to end.
///
/// A Stop used to kill the app-server outright: the warm process went with
/// it, and Codex never recorded the turn as interrupted. `true` when this
/// turn's `turn/completed` arrived in time, so the process can be kept.
/// Requests that arrive meanwhile are answered as if nobody is there, which
/// declines every approval; the user has already said stop.
async fn interrupt_turn(
    process: &mut JsonlProcess,
    request_id: &mut u64,
    thread_id: &str,
    turn_id: &str,
    grace: Duration,
) -> bool {
    let id = *request_id;
    *request_id = (*request_id).saturating_add(1);
    let interrupt = json!({
        "id": id,
        "method": "turn/interrupt",
        "params": {"threadId": thread_id, "turnId": turn_id}
    });
    if process.send(&interrupt).await.is_err() {
        return false;
    }
    let wind_down = async {
        loop {
            let Ok(Some(message)) = process.next(grace, None).await else {
                return false;
            };
            if is_response_for(&message, id) {
                if message.get("error").is_some() {
                    return false;
                }
                continue;
            }
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                continue;
            };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if let Some(request) = message.get("id") {
                let result = server_request_result(
                    method,
                    Some(&params),
                    &mut StreamState::default(),
                    None,
                    &mut |_| {},
                )
                .await;
                if process
                    .send(&json!({"id": request, "result": result}))
                    .await
                    .is_err()
                {
                    return false;
                }
                continue;
            }
            let ended = method == "turn/completed"
                && params.get("threadId").and_then(Value::as_str) == Some(thread_id)
                && params.pointer("/turn/id").and_then(Value::as_str) == Some(turn_id);
            if ended {
                return true;
            }
        }
    };
    tokio::time::timeout(grace, wind_down)
        .await
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
async fn rpc_request(
    process: &mut JsonlProcess,
    next_id: &mut u64,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: Option<&crate::cancel::CancelToken>,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
    state: &mut StreamState,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Result<Value> {
    let id = *next_id;
    *next_id = (*next_id).saturating_add(1);
    process
        .send(&json!({"id":id,"method":method,"params":params}))
        .await?;
    loop {
        let Some(message) = process.next(timeout, cancel).await? else {
            return Err(process.exited_error().await);
        };
        if is_response_for(&message, id) {
            if message.get("error").is_some() {
                return Err(protocol_error(
                    method,
                    &message,
                    state.cli_version.as_deref(),
                ));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
        if message.get("method").is_some() {
            let _ = handle_message(process, &message, state, interaction.clone(), on_event).await?;
        }
    }
}

async fn handle_message(
    process: &mut JsonlProcess,
    message: &Value,
    state: &mut StreamState,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Result<bool> {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(id) = message.get("id") {
        let reply = match answer_server_request(
            method,
            message.get("params"),
            state,
            interaction,
            on_event,
        )
        .await
        {
            Ok(result) => json!({"id": id, "result": result}),
            Err(error) => json!({"id": id, "error": error}),
        };
        process.send(&reply).await?;
        return Ok(false);
    }

    let params = message.get("params").cloned().unwrap_or(Value::Null);
    if method == "thread/started" {
        state.scope.note_thread_started(&params);
    }
    match state.scope.belongs(&params) {
        Belongs::Turn => {}
        Belongs::Subagent if subagent_may_show(method) => {}
        Belongs::Subagent | Belongs::Elsewhere => return Ok(false),
    }
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = string_field(&params, &["delta", "text"]) {
                push_message_delta(state, string_field(&params, &["itemId"]), &delta, on_event);
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = string_field(&params, &["delta", "text"]) {
                on_event(StreamEvent::Thinking(&delta));
            }
        }
        "item/started" => {
            remember_file_change_item(state, &params);
            if let Some((id, title)) = describe_started_item(&params) {
                state.activity_titles.insert(id.clone(), title.clone());
                on_event(StreamEvent::ProviderActivity {
                    id: &id,
                    title: &title,
                    status: "running",
                });
            }
        }
        "item/updated" => {
            remember_file_change_item(state, &params);
        }
        "item/completed" => {
            remember_file_change_item(state, &params);
            if let Some((id, title, status)) = describe_completed_item(state, &params) {
                on_event(StreamEvent::ProviderActivity {
                    id: &id,
                    title: &title,
                    status,
                });
            }
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            let id = string_field(&params, &["itemId"]).unwrap_or_else(|| "codex".into());
            if !state.activity_titles.contains_key(&id) {
                let fallback = if method == "item/fileChange/outputDelta" {
                    "Applying file changes"
                } else {
                    "Running command"
                };
                state
                    .activity_titles
                    .insert(id.clone(), fallback.to_string());
                on_event(StreamEvent::ProviderActivity {
                    id: &id,
                    title: fallback,
                    status: "running",
                });
            }
        }
        "model/rerouted" => {
            let requested =
                string_field(&params, &["requestedModel", "requested"]).unwrap_or_default();
            if let Some(served) = string_field(&params, &["servedModel", "served"]) {
                state.served_model = Some(served.clone());
                if !requested.is_empty() && requested != served {
                    on_event(StreamEvent::ModelSubstituted { requested, served });
                }
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some((fresh, cached)) = split_token_usage(&params) {
                state.usage.input_tokens = fresh;
                state.usage.cache_read_input_tokens = cached;
                state.usage_available = true;
            }
            if let Some(output) = usage_number(&params, &["outputTokens", "output_tokens"]) {
                state.usage.output_tokens = bounded_u32(output);
                state.usage_available = true;
            }
        }
        "turn/completed" => {
            let status = string_field(&params, &["status"]).or_else(|| {
                params
                    .get("turn")
                    .and_then(|turn| string_field(turn, &["status"]))
            });
            if status.as_deref().is_some_and(|status| {
                matches!(status, "failed" | "error" | "interrupted" | "cancelled")
            }) {
                return Err(codex_failure(&params, "Codex turn failed"));
            }
            return Ok(true);
        }
        "error" => {
            // `willRetry` means the app-server is handling it and more events are
            // coming. Ending the turn here would abort one that recovers.
            if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                let detail = codex_error_message(&params)
                    .unwrap_or_else(|| "retrying after a provider error".into());
                on_event(StreamEvent::ProviderActivity {
                    id: "codex-retry",
                    title: &detail,
                    status: "running",
                });
                return Ok(false);
            }
            return Err(codex_failure(&params, "Codex app-server error"));
        }
        _ => {}
    }
    Ok(false)
}

/// The answer to a request Codex made of us: `Ok` is the `result`, `Err` the
/// JSON-RPC `error`. Every request gets one in the shape its method expects; a
/// request nobody answers holds the turn until the silence limit.
async fn answer_server_request(
    method: &str,
    params: Option<&Value>,
    state: &mut StreamState,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> std::result::Result<Value, Value> {
    match method {
        "item/commandExecution/requestApproval"
        | "item/fileChange/requestApproval"
        | "item/permissions/requestApproval"
        | "item/tool/requestUserInput" => {
            Ok(server_request_result(method, params, state, interaction, on_event).await)
        }
        // An MCP server asking the user to fill in a form or open a link. Zest
        // has no surface for either, so it is cancelled (nobody chose) and the
        // row says so.
        "mcpServer/elicitation/request" => {
            let server = params
                .and_then(|params| string_field(params, &["serverName"]))
                .unwrap_or_else(|| "An MCP server".into());
            let id = new_id("codex-elicitation");
            on_event(StreamEvent::ProviderActivity {
                id: &id,
                title: &format!("{server} asked for input Zest cannot show; cancelled"),
                status: "failed",
            });
            Ok(json!({"action": "cancel", "content": null, "_meta": null}))
        }
        // The pre-v2 approval requests. Zest starts v2 threads, which ask with
        // `item/*/requestApproval`; one of these is declined in its own
        // `ReviewDecision` shape rather than approved unseen.
        "execCommandApproval" | "applyPatchApproval" => Ok(json!({
            "decision": {"denied": {"rejection": "Zest could not show this approval request, so it was declined."}}
        })),
        // Zest registers no dynamic tools, so a call to one cannot be served.
        "item/tool/call" => Ok(json!({
            "contentItems": [{"type": "inputText", "text": "Zest has no tool by that name."}],
            "success": false
        })),
        _ => Err(super::method_not_found(method)),
    }
}

/// Answers the approval and question requests [`answer_server_request`] routes
/// here.
async fn server_request_result(
    method: &str,
    params: Option<&Value>,
    state: &mut StreamState,
    interaction: Option<Arc<dyn ProviderInteractionHost>>,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) -> Value {
    let params = params.cloned().unwrap_or(Value::Null);
    match method {
        "item/commandExecution/requestApproval" => {
            let approval_id = string_field(&params, &["approvalId", "id"])
                .unwrap_or_else(|| new_id("provider-approval"));
            let command = command_line(&params);
            let cwd = string_field(&params, &["cwd"]);
            // Ask the session policy before drawing anything. Codex is launched
            // with `approvalPolicy: "on-request"` whenever a host exists, so it
            // routes *everything* here — without this, Auto and an earlier
            // "Allow for session" both drew a card anyway.
            let policy = interaction.as_ref().and_then(|host| host.approval_policy());
            let auto_eligible = auto_eligible_for_external_provider(&command);
            match preview_permission(
                policy.as_ref(),
                COMMAND_TOOL,
                &command,
                ToolRisk::Exec,
                auto_eligible,
            ) {
                PolicyOutcome::Allow => return json!({"decision": "accept"}),
                PolicyOutcome::Block(_) => return json!({"decision": "decline"}),
                PolicyOutcome::Ask => {}
            }
            if let Some(host) = interaction.as_ref() {
                host.prepare_command_approval(&approval_id).await;
            }
            on_event(StreamEvent::ApprovalNeeded {
                approval_id: approval_id.clone(),
                tool_name: COMMAND_TOOL.into(),
                tool_call_id: approval_id.clone(),
                risk: ToolRisk::Exec,
                path: cwd.clone().unwrap_or_default(),
                summary: command.clone(),
                diff: String::new(),
            });
            let decision = if let Some(host) = interaction {
                host.decide_command(ProviderCommandRequest {
                    approval_id: approval_id.clone(),
                    command: command.clone(),
                    cwd,
                    reason: string_field(&params, &["reason"]),
                })
                .await
            } else {
                ApprovalDecision::Deny
            };
            settle_card(
                on_event,
                COMMAND_TOOL,
                &approval_id,
                &command,
                allowed(decision),
            );
            remember(
                &policy,
                decision,
                Surface::Command(ToolRisk::Exec),
                COMMAND_TOOL,
                &command,
            );
            json!({"decision": if allowed(decision) { "accept" } else { "decline" }})
        }
        "item/fileChange/requestApproval" => {
            let approval_id = string_field(&params, &["approvalId", "id"])
                .unwrap_or_else(|| new_id("provider-approval"));
            let item_id = string_field(&params, &["itemId"]);
            let stashed = item_id
                .as_ref()
                .and_then(|id| state.pending_file_changes.get(id).cloned());
            let path = file_change_path(&params)
                .or_else(|| stashed.as_ref().map(|(path, _)| path.clone()))
                .unwrap_or_default();
            let diff = file_change_diff(&params)
                .or_else(|| stashed.as_ref().map(|(_, diff)| diff.clone()))
                .unwrap_or_default();
            // `grantRoot` is a session-scoped write grant, not one file. Accepting
            // the project root lets later `.env` writes skip the host — the
            // safety-fence leak. Decline the grant when there is no specific file.
            if params.get("grantRoot").is_some() && path.is_empty() {
                return json!({"decision": "decline"});
            }
            // A file-change grant is per path, so the policy is asked about this
            // file rather than about writing in general — trusting `notes.txt`
            // must never be trusting `.env`.
            let policy = interaction.as_ref().and_then(|host| host.approval_policy());
            // A secret file asks every time, even in modes that auto-approve writes.
            let risk = write_risk(&path);
            match preview_permission(policy.as_ref(), FILE_CHANGE_TOOL, &path, risk, false) {
                PolicyOutcome::Allow => return json!({"decision": "accept"}),
                PolicyOutcome::Block(_) => return json!({"decision": "decline"}),
                PolicyOutcome::Ask => {}
            }
            if let Some(host) = interaction.as_ref() {
                host.prepare_file_change_approval(&approval_id).await;
            }
            on_event(StreamEvent::ApprovalNeeded {
                approval_id: approval_id.clone(),
                tool_name: FILE_CHANGE_TOOL.into(),
                tool_call_id: approval_id.clone(),
                risk,
                path: path.clone(),
                summary: "Codex requested a file change".into(),
                // Like the parent agent, keep a secret file's lines off the card.
                diff: if risk == ToolRisk::Sensitive {
                    String::new()
                } else {
                    diff.clone()
                },
            });
            let decision = if let Some(host) = interaction {
                host.decide_file_change(ProviderFileChangeRequest {
                    approval_id: approval_id.clone(),
                    path: (!path.is_empty()).then_some(path.clone()),
                    diff: (!diff.is_empty() && risk != ToolRisk::Sensitive).then_some(diff),
                    reason: string_field(&params, &["reason"]),
                })
                .await
            } else {
                ApprovalDecision::Deny
            };
            settle_card(
                on_event,
                FILE_CHANGE_TOOL,
                &approval_id,
                &path,
                allowed(decision),
            );
            if risk != ToolRisk::Sensitive {
                remember(
                    &policy,
                    decision,
                    Surface::FileChange,
                    FILE_CHANGE_TOOL,
                    &path,
                );
            }
            json!({"decision": if allowed(decision) { "accept" } else { "decline" }})
        }
        "item/permissions/requestApproval" => {
            // A workspace-root write grant would let later edits skip the
            // file-change card. Zest does not hand out that scope; each edit
            // has to come back as `item/fileChange/requestApproval`.
            json!({ "permissions": {} })
        }
        // These requests require a live UI and are deliberately denied when
        // the provider cannot express them through the shared host.
        // One request can hold several questions, and Codex reads the answer
        // to each by its id. They are asked one card at a time; a dismissed
        // card ends the round, and the questions after it go unanswered. A
        // question marked secret is never put on a card: the answer would sit
        // in the chat transcript.
        "item/tool/requestUserInput" => {
            let mut answer_map = serde_json::Map::new();
            if let Some(host) = interaction {
                for CodexQuestion {
                    request: question,
                    secret,
                } in parse_question_requests(&params)
                {
                    if secret {
                        let row = format!("codex-secret-{}", question.id);
                        on_event(StreamEvent::ProviderActivity {
                            id: &row,
                            title:
                                "Codex asked for a secret; Zest does not collect secrets in chat",
                            status: "failed",
                        });
                        continue;
                    }
                    let question_id = question.id.clone();
                    host.prepare_question(&question_id).await;
                    on_event(StreamEvent::QuestionNeeded {
                        question_id: question_id.clone(),
                        tool_call_id: question_id.clone(),
                        prompt: question.prompt.clone(),
                        choices: question.choices.clone(),
                        multiple: question.multiple,
                        placeholder: None,
                    });
                    let Some(answers) = host.answer_question(question).await else {
                        break;
                    };
                    answer_map.insert(question_id, json!({"answers": answers}));
                }
            }
            json!({"answers": answer_map})
        }
        // Not reached: `answer_server_request` routes only the methods above.
        _ => json!({"decision": "decline"}),
    }
}

/// Codex sends each agent message of a turn as its own item, with no separator:
/// "...for the write-up." then "Added ..." read "write-up.Added". A new message
/// after earlier text starts a new paragraph.
fn push_message_delta(
    state: &mut StreamState,
    item: Option<String>,
    delta: &str,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) {
    if item.is_some() && item != state.text_item {
        if !state.text.is_empty() && !state.text.ends_with("\n\n") {
            let gap = if state.text.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            state.text.push_str(gap);
            on_event(StreamEvent::Text(gap));
        }
        state.text_item = item;
    }
    state.text.push_str(delta);
    on_event(StreamEvent::Text(delta));
}

fn add_thread_id(mut params: Value, thread_id: &str, ephemeral: bool) -> Value {
    if let Some(object) = params.as_object_mut() {
        object.insert("threadId".into(), Value::String(thread_id.to_string()));
        if ephemeral {
            object.insert("ephemeral".into(), Value::Bool(true));
        }
    }
    params
}

fn thread_start_params(
    root: &std::path::Path,
    model: &str,
    approval_policy: &str,
    sandbox: &str,
    system: Option<&SystemPrompt>,
    allow_mcp: bool,
    ephemeral: bool,
) -> Value {
    let mut params = json!({
        "model": model,
        "cwd": root.to_string_lossy(),
        // `thread/start` uses the CLI-facing sandbox enum. The nested
        // `turn/start.sandboxPolicy.type` uses the app-server enum
        // (`workspaceWrite` / `readOnly`) and is intentionally different.
        "sandbox": sandbox,
        "approvalPolicy": approval_policy,
        // Use `developerInstructions` rather than `baseInstructions` so Codex
        // keeps its own cached native system prompt and server-side prompt cache.
        "developerInstructions": system.map(SystemPrompt::text),
        "config": if allow_mcp { json!({}) } else { json!({"mcp_servers": {}}) },
    });
    if ephemeral {
        params["ephemeral"] = Value::Bool(true);
    }
    params
}

fn turn_sandbox_policy(kind: &str, root: &std::path::Path) -> Value {
    if kind == TURN_SANDBOX_READ_ONLY {
        json!({ "type": TURN_SANDBOX_READ_ONLY, "networkAccess": false })
    } else {
        json!({
            "type": kind,
            "writableRoots": [root.to_string_lossy()],
            "networkAccess": false,
        })
    }
}

fn command_line(params: &Value) -> String {
    if let Some(command) = string_field(params, &["command"]) {
        return command;
    }
    let Some(items) = params.get("command").and_then(Value::as_array) else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str()
                .map(str::to_string)
                .or_else(|| string_field(item, &["value", "text", "command"]))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn remember_file_change_item(state: &mut StreamState, params: &Value) {
    let item = params.get("item").unwrap_or(params);
    let kind = string_field(item, &["type", "itemType"]).unwrap_or_default();
    let looks_like_file = kind.eq_ignore_ascii_case("filechange")
        || kind == "file_change"
        || item.get("changes").is_some();
    if !looks_like_file {
        return;
    }
    let Some(id) =
        string_field(item, &["id", "itemId"]).or_else(|| string_field(params, &["itemId", "id"]))
    else {
        return;
    };
    let path = file_change_path(item)
        .or_else(|| file_change_path(params))
        .unwrap_or_default();
    let diff = file_change_diff(item)
        .or_else(|| file_change_diff(params))
        .unwrap_or_default();
    if path.is_empty() && diff.is_empty() {
        return;
    }
    state.pending_file_changes.insert(id, (path, diff));
}

fn describe_started_item(params: &Value) -> Option<(String, String)> {
    let item = params.get("item").unwrap_or(params);
    let id = string_field(item, &["id", "itemId"])
        .or_else(|| string_field(params, &["itemId", "id"]))?;
    let kind = string_field(item, &["type", "itemType"]).unwrap_or_default();
    let title = if kind.eq_ignore_ascii_case("commandexecution") || kind == "command_execution" {
        // Unwrapped before the cut: Codex runs everything through
        // `"...\powershell.exe" -Command '...'`, which filled the whole title.
        let cmd = crate::tools::bash::display_command(&command_line(item));
        let first = cmd.lines().next().unwrap_or("").trim();
        if first.is_empty() {
            "Running command".to_string()
        } else {
            let summary: String = first.chars().take(92).collect();
            format!("$ {summary}")
        }
    } else if kind.eq_ignore_ascii_case("filechange")
        || kind == "file_change"
        || item.get("changes").is_some()
    {
        match file_change_path(item).or_else(|| file_change_path(params)) {
            Some(paths) => {
                let first = paths.lines().next().unwrap_or("").trim();
                if first.is_empty() {
                    "Editing files".to_string()
                } else {
                    format!("Editing {first}")
                }
            }
            None => "Editing files".to_string(),
        }
    } else if kind.eq_ignore_ascii_case("mcptoolcall") || kind == "mcp_tool_call" {
        match string_field(item, &["tool", "name"]) {
            Some(tool) => format!("MCP {tool}"),
            None => "Running MCP tool".to_string(),
        }
    } else if kind.eq_ignore_ascii_case("websearch") || kind == "web_search" {
        match string_field(item, &["query"]) {
            Some(query) => {
                let summary: String = query.chars().take(72).collect();
                format!("Searching web: {summary}")
            }
            None => "Searching web".to_string(),
        }
    } else {
        return None;
    };
    Some((id, title))
}

fn describe_completed_item(
    state: &StreamState,
    params: &Value,
) -> Option<(String, String, &'static str)> {
    let item = params.get("item").unwrap_or(params);
    let id = string_field(item, &["id", "itemId"])
        .or_else(|| string_field(params, &["itemId", "id"]))?;
    let title = state
        .activity_titles
        .get(&id)
        .cloned()
        .or_else(|| describe_started_item(params).map(|(_, t)| t))?;
    let item_status = string_field(item, &["status"]).unwrap_or_default();
    let exit_failed = item
        .get("exitCode")
        .or_else(|| item.get("exit_code"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0);
    let failed = matches!(
        item_status.as_str(),
        "failed" | "error" | "declined" | "rejected"
    ) || exit_failed;
    Some((id, title, if failed { "failed" } else { "done" }))
}

fn file_change_path(value: &Value) -> Option<String> {
    let paths = collect_change_paths(value);
    if paths.is_empty() {
        None
    } else {
        Some(paths.join("\n"))
    }
}

fn file_change_diff(value: &Value) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(diff) = string_field(value, &["diff", "patch"]) {
        parts.push(diff);
    }
    match value.get("changes") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(diff) = string_field(item, &["diff", "patch"]) {
                    parts.push(diff);
                }
            }
        }
        Some(Value::Object(map)) => {
            for item in map.values() {
                if let Some(diff) = string_field(item, &["diff", "patch"]) {
                    parts.push(diff);
                }
            }
        }
        _ => {}
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn collect_change_paths(value: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(path) = string_field(value, &["path", "filePath"]) {
        paths.push(path);
    }
    match value.get("changes") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(path) = string_field(item, &["path", "filePath", "file"]) {
                    paths.push(path);
                }
            }
        }
        Some(Value::Object(map)) => paths.extend(map.keys().cloned()),
        _ => {}
    }
    paths.sort();
    paths.dedup();
    paths
}

fn parse_thread_id(value: &Value) -> Option<String> {
    string_field(value, &["threadId", "id"]).or_else(|| {
        value
            .get("thread")
            .and_then(|thread| string_field(thread, &["id", "threadId"]))
    })
}

fn parse_turn_id(value: &Value) -> Option<String> {
    string_field(value, &["turnId", "id"]).or_else(|| {
        value
            .get("turn")
            .and_then(|turn| string_field(turn, &["id", "turnId"]))
    })
}

fn parse_models(value: &Value, default_model: &str) -> Vec<ModelSpec> {
    let mut models = super::codex_models::parse_model_list(value).models;
    if models.is_empty() {
        return models;
    }
    if !models.iter().any(|model| model.id == default_model) {
        models.insert(
            0,
            ModelSpec {
                id: default_model.to_string(),
                efforts: super::default_efforts_for_model(default_model),
                context_window: super::context_window_for_model(default_model),
                supports_tools: true,
                supports_vision: super::model_supports_vision(default_model),
                resolves_to: None,
                needs_cli: None,
            },
        );
    }
    models
}

fn prompt_for_turn(req: &TurnRequest, include_history: bool) -> String {
    let mut output = String::new();
    if include_history && req.messages.len() > 1 {
        output.push_str("Conversation context from Zest:\n\n");
        for message in &req.messages[..req.messages.len() - 1] {
            output.push_str(if message.role == "assistant" {
                "Assistant: "
            } else {
                "User: "
            });
            output.push_str(&message_text(&message.content));
            output.push_str("\n\n");
        }
    }
    if let Some(message) = req.messages.last() {
        output.push_str(&message_text(&message.content));
    }
    output
}

fn message_text(content: &[Value]) -> String {
    content
        .iter()
        .filter_map(render_message_block)
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_message_block(block: &Value) -> Option<String> {
    if let Some(text) = string_field(block, &["text"]) {
        return Some(text);
    }
    if let Some(text) = block.as_str() {
        return Some(text.to_string());
    }

    match block.get("type").and_then(Value::as_str) {
        Some("tool_use") => {
            let name = string_field(block, &["name"]).unwrap_or_else(|| "tool".into());
            let input = block
                .get("input")
                .map(compact_json)
                .unwrap_or_else(|| "{}".into());
            Some(format!("[Tool call: {name}]\nInput: {input}"))
        }
        Some("tool_result") => {
            let label = if block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                " (error)"
            } else {
                ""
            };
            let content = block
                .get("content")
                .map(render_nested_content)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "[empty]".into());
            Some(format!("[Tool result{label}]\n{content}"))
        }
        Some("thinking") => None,
        _ => block
            .get("content")
            .map(render_nested_content)
            .filter(|value| !value.is_empty()),
    }
}

fn render_nested_content(value: &Value) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(render_message_block)
            .collect::<Vec<_>>()
            .join("\n"),
        Value::String(text) => text.clone(),
        _ => compact_json(value),
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[unserializable]".into())
}

/// The failure Codex reported, as an error the front-ends can show verbatim.
///
/// Codex writes these for a person: `"You've hit your usage limit ... try again at
/// <date>"` names the cause *and* the fix. They are tagged
/// [`PROVIDER_MESSAGE_PREFIX`] so the desktop stops replacing them with a generic
/// sentence, and `codexErrorInfo` rides along in `kind` for the log.
fn codex_failure(params: &Value, fallback: &str) -> HarnessError {
    let message = codex_error_message(params).unwrap_or_else(|| fallback.to_string());
    let code = codex_error_object(params)
        .and_then(|error| string_field(error, &["codexErrorInfo", "code"]))
        .unwrap_or_else(|| "codex".to_string());
    HarnessError::Stream {
        kind: format!("{PROVIDER_MESSAGE_PREFIX}{code}"),
        message,
    }
}

/// Codex nests the human-readable reason, and it nests it in two places: an
/// `error` notification puts it at `params.error.message`, while `turn/completed`
/// puts it at `params.turn.error.message`.
///
/// The bug this fixes: both call sites used [`string_field`], which searches
/// *sibling keys* rather than a path. Given `error` as an object it found no
/// string, fell through to the placeholder, and discarded every actionable
/// message Codex has ever sent.
fn codex_error_message(params: &Value) -> Option<String> {
    codex_error_object(params)
        .and_then(|error| string_field(error, &["message", "detail"]))
        .or_else(|| {
            // Older/flatter shapes, still worth accepting.
            string_field(params, &["message", "error"])
        })
        .map(|message| message.trim().to_string())
        .filter(|message| !message.is_empty())
        .map(|message| crate::error::extract_api_error_message(&message).unwrap_or(message))
}

fn codex_error_object(params: &Value) -> Option<&Value> {
    for path in [&["error"][..], &["turn", "error"][..]] {
        let mut node = params;
        let found = path.iter().all(|key| match node.get(*key) {
            Some(next) => {
                node = next;
                true
            }
            None => false,
        });
        if found && node.is_object() {
            return Some(node);
        }
    }
    None
}

fn string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str).map(str::to_string))
}

fn find_number(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_u64))
}

fn usage_number(value: &Value, keys: &[&str]) -> Option<u64> {
    let usage = value.get("tokenUsage").unwrap_or(value);
    let preferred = usage
        .get("last")
        .or_else(|| usage.get("total"))
        .unwrap_or(usage);
    find_number(preferred, keys).or_else(|| find_number(value, keys))
}

/// One question from a `requestUserInput`.
#[derive(Debug)]
struct CodexQuestion {
    request: ProviderQuestionRequest,
    /// `isSecret`: the answer is a credential or similar.
    secret: bool,
}

/// Every question in a `requestUserInput`, in order. A request with no
/// `questions` list is one question.
fn parse_question_requests(params: &Value) -> Vec<CodexQuestion> {
    let questions: Vec<&Value> = params
        .get("questions")
        .and_then(Value::as_array)
        .filter(|questions| !questions.is_empty())
        .map(|questions| questions.iter().collect())
        .unwrap_or_else(|| vec![params]);
    let count = questions.len();
    questions
        .into_iter()
        .enumerate()
        .map(|(index, question)| {
            let mut request = parse_question_request(params, question);
            if count > 1 {
                request.prompt = format!("({}/{count}) {}", index + 1, request.prompt);
                // Ids are what Codex matches answers on, so two questions that
                // share none (or the request's fallback) must not share a card.
                if question.get("id").and_then(Value::as_str).is_none() {
                    request.id = format!("{}-{}", request.id, index + 1);
                }
            }
            CodexQuestion {
                request,
                secret: question.get("isSecret").and_then(Value::as_bool) == Some(true),
            }
        })
        .collect()
}

fn parse_question_request(params: &Value, question: &Value) -> ProviderQuestionRequest {
    let id = string_field(question, &["id", "questionId", "itemId"])
        .or_else(|| string_field(params, &["questionId", "itemId"]))
        .unwrap_or_else(|| "codex-question".into());
    let prompt = string_field(question, &["question", "prompt", "header"])
        .or_else(|| string_field(params, &["question", "prompt"]))
        .unwrap_or_else(|| "Codex requested input".into());
    let choices = question
        .get("options")
        .or_else(|| question.get("choices"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| string_field(item, &["label", "value", "id"]))
                })
                .collect()
        })
        .unwrap_or_default();
    let multiple = question
        .get("multiple")
        .and_then(Value::as_bool)
        .or_else(|| params.get("multiple").and_then(Value::as_bool))
        .unwrap_or(false);
    ProviderQuestionRequest {
        id,
        prompt,
        choices,
        multiple,
    }
}

fn bounded_u32(value: u64) -> u32 {
    value.min(u64::from(u32::MAX)) as u32
}

/// Split a Codex token-usage report into `(fresh input, cache reads)`.
///
/// Codex counts its cached prefix *inside* `inputTokens`, while the ledger
/// keeps cache reads in their own column the way the Messages API does. Without
/// taking the cached share back out, every Codex turn is filed as a total cache
/// miss and drags the headline hit rate down with it. `None` when the report
/// carries no input figure at all, so a silent turn stays silent rather than
/// being recorded as zero.
fn split_token_usage(params: &Value) -> Option<(u32, u32)> {
    let input = usage_number(params, &["inputTokens", "input_tokens"])?;
    // Clamped: a report claiming more cached than total would otherwise
    // underflow the subtraction.
    let cached = usage_number(params, &["cachedInputTokens", "cached_input_tokens"])
        .unwrap_or(0)
        .min(input);
    Some((bounded_u32(input - cached), bounded_u32(cached)))
}

fn normalize_effort(value: &str) -> String {
    match value {
        "extra" | "extra_high" => "xhigh".into(),
        other => other.to_string(),
    }
}

fn is_response_for(message: &Value, id: u64) -> bool {
    message.get("id").and_then(Value::as_u64) == Some(id)
}

/// Whether `account/read` says Codex has no account to make a request with.
///
/// 0.172 answers `{account: null | {type, …}, userId, requiresOpenaiAuth}`.
/// Only those two fields are read; the email and user id in it are not kept.
/// A model provider that needs no OpenAI sign-in reports
/// `requiresOpenaiAuth: false` with no account, which is not signed out.
fn is_signed_out(account: &Value) -> bool {
    account.get("account").is_some_and(Value::is_null)
        && account.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true)
}

/// Codex's JSON-RPC error answer to `method`, in its own words.
///
/// Codex answers a method, field or value it does not know with -32600
/// "Invalid request: unknown variant …" or "missing field …" (0.172). Between
/// matching versions that does not happen, so the answer names the version
/// and says what fixes it, ahead of Codex's words, which can be long.
fn protocol_error(method: &str, message: &Value, cli_version: Option<&str>) -> HarnessError {
    let error = message.get("error").cloned().unwrap_or(Value::Null);
    let reason = string_field(&error, &["message"]).unwrap_or_else(|| error.to_string());
    let out_of_step = error.get("code").and_then(Value::as_i64) == Some(-32600)
        && ["unknown variant", "unknown field", "missing field"]
            .iter()
            .any(|shape| reason.contains(shape));
    if !out_of_step {
        return super::cli_failure(
            "codex_rejected",
            &format!("Codex rejected `{method}`: {reason}"),
        );
    }
    let codex = match cli_version {
        Some(version) => format!("Codex {version}"),
        None => "This Codex".to_string(),
    };
    super::cli_failure(
        "codex_out_of_step",
        &format!(
            "{codex} did not understand `{method}` as Zest sent it, so the two are out of step. \
             Updating the Codex CLI (or Zest) usually fixes this. Codex said: {reason}"
        ),
    )
}

/// The Codex version in `initialize`'s `userAgent`, which 0.172 sends as
/// `<client name>/0.172.0 (Windows 10.0.26300; x86_64) …`.
fn cli_version(initialize: &Value) -> Option<String> {
    let user_agent = initialize.get("userAgent")?.as_str()?;
    let version = user_agent.split_whitespace().next()?.split_once('/')?.1;
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::types::Message;
    use async_trait::async_trait;

    /// Turns used `app-server --listen stdio://` while model discovery used a
    /// bare `app-server`, so a Codex without `--listen` listed its models and
    /// then failed every turn. stdio is the default in every version.
    #[test]
    fn codex_is_started_with_no_transport_flag() {
        assert_eq!(APP_SERVER_ARGS, ["app-server"]);
    }

    #[test]
    fn model_list_keeps_configured_default_when_server_omits_it() {
        let models = parse_models(
            &json!({
                "data": [{
                    "id": "gpt-5.6-terra",
                    "contextWindow": 400_000,
                    "supportedReasoningEfforts": ["low", "high"]
                }]
            }),
            "gpt-5.6-sol",
        );

        assert_eq!(models[0].id, "gpt-5.6-sol");
        assert!(models.iter().any(|model| model.id == "gpt-5.6-terra"));
        assert_eq!(models[1].context_window, 400_000);
    }

    /// The reported failure: Codex said "You've hit your usage limit ... try again
    /// at Aug 19th" and the chat showed "The provider could not complete the
    /// request. Try again." The reason was nested one level deeper than the
    /// sibling-key lookup could see, so it was replaced by a placeholder.
    ///
    /// Payload copied from a live `codex app-server` session.
    #[test]
    fn a_usage_limit_reaches_the_user_in_the_provider_s_own_words() {
        let params = json!({
            "error": {
                "message": "You've hit your usage limit. Upgrade to Pro or try again at Aug 19th, 2026 10:04 PM.",
                "codexErrorInfo": "usageLimitExceeded",
                "additionalDetails": null
            },
            "willRetry": false,
            "threadId": "t",
            "turnId": "u"
        });

        let err = codex_failure(&params, "Codex app-server error");
        let shown = err
            .provider_user_message()
            .expect("a provider-authored reason must survive to the UI");
        assert!(shown.contains("usage limit"), "{shown}");
        assert!(
            shown.contains("Aug 19th"),
            "the retry time is the actionable half: {shown}"
        );
    }

    /// `turn/completed` nests it one level deeper again, under `turn`.
    #[test]
    fn a_failed_turn_reports_the_reason_from_under_the_turn_object() {
        let params = json!({
            "threadId": "t",
            "turn": {
                "id": "u",
                "status": "failed",
                "error": { "message": "model refused", "codexErrorInfo": "refusal" }
            }
        });

        assert_eq!(
            codex_failure(&params, "Codex turn failed").provider_user_message(),
            Some("model refused")
        );
    }

    /// With nothing to quote, the fallback is a placeholder — and it must *not*
    /// claim to be the provider's own words, or an internal string would be
    /// rendered as a chat message.
    #[test]
    fn an_error_with_no_message_still_fails_without_inventing_one() {
        let err = codex_failure(&json!({ "willRetry": false }), "Codex app-server error");
        assert_eq!(
            err.to_string(),
            "stream provider:codex: Codex app-server error"
        );
    }

    /// A flat `params.message` was the shape this code was written against. It
    /// still has to work — the nested lookup is an addition, not a replacement.
    #[test]
    fn a_flat_message_field_is_still_read() {
        assert_eq!(
            codex_error_message(&json!({ "message": "flat reason" })).as_deref(),
            Some("flat reason")
        );
    }

    #[test]
    fn an_upstream_json_error_envelope_in_codex_message_renders_clean_text() {
        let params = json!({
            "error": {
                "message": r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The 'gpt-6-luna' model is not supported when using Codex with a ChatGPT account.","code":"model_not_found","subreason":"model_not_in_accessible_catalog"}}"#,
                "codexErrorInfo": "badRequest"
            }
        });
        let err = codex_failure(&params, "Codex app-server error");
        assert_eq!(
            err.turn_message(),
            "The 'gpt-6-luna' model is not supported when using Codex with a ChatGPT account."
        );
    }

    /// A warm app-server that died between turns reports how it exited now,
    /// and that report must still send the turn to a fresh process.
    #[test]
    fn an_exited_app_server_is_a_dead_connection() {
        let exited = HarnessError::Stream {
            kind: format!("{PROVIDER_MESSAGE_PREFIX}process_exited"),
            message: "`codex` exited with code 1 before the turn finished: boom".into(),
        };
        assert!(is_dead_connection_error(&exited));
        assert!(!is_dead_connection_error(
            &HarnessError::from_provider_stream(
                "usageLimitExceeded",
                "You've hit your usage limit."
            )
        ));
    }

    /// `account/read` answers in the shape a live `codex app-server` 0.172
    /// gives (`GetAccountResponse`); the personal fields are placeholders.
    #[test]
    fn only_a_missing_account_that_openai_requires_is_signed_out() {
        assert!(is_signed_out(&json!({
            "account": null, "userId": null, "requiresOpenaiAuth": true
        })));
        assert!(!is_signed_out(&json!({
            "account": {"type": "chatgpt", "email": "user@example.com", "planType": "plus", "workspaceName": null},
            "userId": "user-1",
            "requiresOpenaiAuth": true
        })));
        assert!(!is_signed_out(&json!({
            "account": {"type": "apiKey"}, "userId": null, "requiresOpenaiAuth": true
        })));
        // A local model provider needs no OpenAI account.
        assert!(!is_signed_out(&json!({
            "account": null, "userId": null, "requiresOpenaiAuth": false
        })));
        // A shape this version does not know is not read as signed out.
        assert!(!is_signed_out(&json!({})));
    }

    /// Starts a real app-server and runs only `initialize` and `account/read`:
    /// no thread, no model call, no quota. Checks that a signed-in Codex gets
    /// past the sign-in check, and that the check speaks the CLI's protocol.
    #[tokio::test]
    #[ignore = "live Codex CLI; requires `codex login`"]
    async fn live_a_signed_in_codex_passes_the_sign_in_check() {
        let root = tempfile::tempdir().unwrap();
        let provider = CodexAppServerProvider::new(
            "codex",
            root.path(),
            "codex",
            "gpt-5.6-sol",
            Vec::new(),
            Vec::new(),
            false,
            120,
        )
        .unwrap();
        let request = TurnRequest {
            model: "gpt-5.6-sol".into(),
            system: None,
            messages: vec![Message::user_text("unused")],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 16,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        let (mut process, request_id) = provider
            .spawn_initialized(&request, &mut StreamState::default(), &mut |_| {})
            .await
            .expect("a signed-in Codex starts");
        assert_eq!(
            request_id, 3,
            "initialize and account/read were both answered"
        );
        let _ = process.kill().await;
    }

    /// Codex's JSON-RPC errors were shown as "Try again." Its answer to an
    /// unknown method lists every method it knows, so the reason is clipped.
    /// Error text from a live `codex app-server` 0.172.
    #[test]
    fn a_rejected_request_is_shown_in_codex_s_words_and_clipped() {
        let known = (0..300)
            .map(|n| format!("`method/{n}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let message = json!({
            "id": 3,
            "error": {
                "code": -32600,
                "message": format!("Invalid request: unknown variant `no/such/method`, expected one of {known}")
            }
        });
        let shown = protocol_error("turn/start", &message, Some("0.140.0")).turn_message();
        assert!(
            shown.starts_with(
                "Codex 0.140.0 did not understand `turn/start` as Zest sent it, so the two are out of step. \
                 Updating the Codex CLI (or Zest) usually fixes this. \
                 Codex said: Invalid request: unknown variant `no/such/method`"
            ),
            "{shown}"
        );
        assert_eq!(shown.chars().count(), 400);
        assert!(shown.ends_with('…'));
    }

    /// A rejection that is about the request's content, not its shape, says
    /// nothing about versions.
    #[test]
    fn only_a_shape_rejection_points_at_the_versions() {
        let missing_field = json!({"id": 4, "error": {
            "code": -32600,
            "message": "Invalid request: missing field `input`"
        }});
        assert_eq!(
            protocol_error("turn/start", &missing_field, None).turn_message(),
            "This Codex did not understand `turn/start` as Zest sent it, so the two are out of step. \
             Updating the Codex CLI (or Zest) usually fixes this. \
             Codex said: Invalid request: missing field `input`"
        );

        let not_found = json!({"id": 5, "error": {
            "code": -32600,
            "message": "thread not found: thr_9"
        }});
        assert_eq!(
            protocol_error("thread/resume", &not_found, Some("0.172.0")).turn_message(),
            "Codex rejected `thread/resume`: thread not found: thr_9"
        );
    }

    #[test]
    fn the_version_is_read_from_the_initialize_user_agent() {
        // A live `codex app-server` 0.172 answer.
        let live = json!({
            "userAgent": "zest/0.172.0 (Windows 10.0.26300; x86_64) xterm-256color (zest; 0.1.0)",
            "codexHome": "C:\\Users\\u\\.codex",
            "platformFamily": "windows",
            "platformOs": "windows"
        });
        assert_eq!(cli_version(&live).as_deref(), Some("0.172.0"));
        assert_eq!(
            cli_version(&json!({"userAgent": "codex_cli_rs/0.149.0-alpha.2 (Mac OS 15.1)"}))
                .as_deref(),
            Some("0.149.0-alpha.2")
        );
        assert_eq!(cli_version(&json!({"userAgent": "zest"})), None);
        assert_eq!(cli_version(&json!({})), None);
    }

    #[test]
    fn an_empty_codex_answer_is_not_a_generic_failure() {
        let error = super::super::cli_failure(
            "codex_empty_answer",
            "Codex finished the turn without an answer.",
        );
        assert_eq!(
            error.turn_message(),
            "Codex finished the turn without an answer."
        );
    }

    /// An app-server that hung while starting held the chat for the whole
    /// `timeout_secs`, 900 s by default, before anything said so.
    #[tokio::test]
    async fn an_app_server_that_never_finishes_starting_fails_on_the_start_up_limit() {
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
        let mut provider = CodexAppServerProvider::new(
            "codex",
            std::env::temp_dir(),
            "codex",
            "gpt-5.6-sol",
            vec!["gpt-5.6-sol".into()],
            Vec::new(),
            false,
            900,
        )
        .unwrap();
        provider.startup_limit = Duration::from_secs(1);

        let started = std::time::Instant::now();
        let error = provider
            .initialize(
                &mut process,
                &mut 1,
                None,
                None,
                &mut StreamState::default(),
                &mut |_| {},
            )
            .await
            .expect_err("a silent app-server never answers initialize");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(
            error.turn_message(),
            "Codex did not finish starting within 1 seconds."
        );
        // A turn keeps the configured limit on silence.
        assert_eq!(provider.timeout(), Duration::from_secs(900));
    }

    /// A process `handle_message` can be given; notifications never write to it.
    async fn idle_process() -> JsonlProcess {
        let mut idle = if cfg!(windows) {
            let mut cmd = tokio::process::Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "sleep 30"]);
            cmd
        };
        idle.kill_on_drop(true);
        JsonlProcess::spawn_command(idle, "idle fixture")
            .await
            .unwrap()
    }

    /// The reported failure: a subagent's `turn/completed` ended the parent
    /// turn, and its words were spliced into the parent's answer.
    #[tokio::test]
    async fn only_this_turn_can_write_the_answer_or_end_the_turn() {
        let mut process = idle_process().await;
        let mut state = StreamState::default();
        state.scope.thread_id = Some("t-main".into());
        state.scope.turn_id = Some("turn-1".into());
        let messages = [
            json!({"method": "thread/started", "params": {"thread": {"id": "t-sub", "parentThreadId": "t-main"}}}),
            json!({"method": "thread/started", "params": {"thread": {"id": "t-sub-sub", "parentThreadId": null,
                "source": {"subAgent": {"thread_spawn": {"parent_thread_id": "t-sub", "depth": 2}}}}}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "t-sub", "turnId": "turn-s", "itemId": "s1", "delta": "subagent words"}}),
            json!({"method": "item/started", "params": {"threadId": "t-sub-sub", "turnId": "turn-ss",
                "item": {"id": "cmd_s", "type": "commandExecution", "command": "cargo test"}}}),
            json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "t-sub", "turnId": "turn-s",
                "tokenUsage": {"last": {"inputTokens": 999, "outputTokens": 999}}}}),
            json!({"method": "turn/completed", "params": {"threadId": "t-sub", "turn": {"id": "turn-s", "status": "completed"}}}),
            json!({"method": "error", "params": {"threadId": "t-other", "turnId": "x", "willRetry": false, "error": {"message": "boom"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "t-other", "turn": {"id": "x", "status": "failed"}}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "t-main", "turnId": "turn-0", "itemId": "old", "delta": "stale"}}),
            json!({"method": "turn/completed", "params": {"threadId": "t-main", "turn": {"id": "turn-0", "status": "completed"}}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "t-main", "turnId": "turn-1", "itemId": "m1", "delta": "our answer"}}),
        ];
        let mut rows = Vec::new();
        for message in &messages {
            let done = handle_message(&mut process, message, &mut state, None, &mut |event| {
                if let StreamEvent::ProviderActivity { id, .. } = event {
                    rows.push(id.to_string());
                }
            })
            .await
            .unwrap_or_else(|error| panic!("{message} failed the turn: {error}"));
            assert!(!done, "{message} ended the turn");
        }
        let done = handle_message(
            &mut process,
            &json!({"method": "turn/completed", "params": {"threadId": "t-main", "turn": {"id": "turn-1", "status": "completed"}}}),
            &mut state,
            None,
            &mut |_| {},
        )
        .await
        .unwrap();

        assert!(done, "this turn's own turn/completed ends it");
        assert_eq!(state.text, "our answer");
        assert_eq!(rows, ["cmd_s"], "a subagent's work still shows as a row");
        assert!(
            !state.usage_available,
            "a subagent's usage is not this turn's"
        );
    }

    #[test]
    fn a_message_that_names_no_thread_or_comes_before_the_turn_id_belongs_to_the_turn() {
        let mut scope = TurnScope {
            thread_id: Some("t-main".into()),
            ..TurnScope::default()
        };
        assert_eq!(scope.belongs(&json!({"delta": "x"})), Belongs::Turn);
        assert_eq!(
            scope.belongs(&json!({"threadId": "t-main", "turnId": "turn-1"})),
            Belongs::Turn
        );
        scope.turn_id = Some("turn-1".into());
        assert_eq!(
            scope.belongs(&json!({"threadId": "t-main", "turn": {"id": "turn-2"}})),
            Belongs::Elsewhere
        );
        // A thread started under some other thread is not ours.
        scope.note_thread_started(&json!({"thread": {"id": "t-x", "parentThreadId": "t-other"}}));
        assert_eq!(
            scope.belongs(&json!({"threadId": "t-x"})),
            Belongs::Elsewhere
        );
    }

    /// Every request is answered in its method's own shape. Each of these got
    /// `{"decision":"decline"}`, which none of them accepts.
    #[tokio::test]
    async fn every_codex_request_is_answered_in_its_own_shape() {
        async fn answer(
            method: &str,
            params: Value,
            rows: &mut Vec<String>,
        ) -> std::result::Result<Value, Value> {
            answer_server_request(
                method,
                Some(&params),
                &mut StreamState::default(),
                None,
                &mut |event| {
                    if let StreamEvent::ProviderActivity { title, status, .. } = event {
                        rows.push(format!("{status}: {title}"));
                    }
                },
            )
            .await
        }
        let mut rows = Vec::new();

        assert_eq!(
            answer(
                "mcpServer/elicitation/request",
                json!({"threadId": "t", "turnId": null, "serverName": "github", "mode": "form",
                    "message": "Pick a repo", "requestedSchema": {}, "_meta": null}),
                &mut rows,
            )
            .await,
            Ok(json!({"action": "cancel", "content": null, "_meta": null}))
        );
        for legacy in ["execCommandApproval", "applyPatchApproval"] {
            let decision = answer(legacy, json!({}), &mut rows).await.unwrap();
            assert!(
                decision["decision"]["denied"]["rejection"].is_string(),
                "{legacy}: {decision}"
            );
        }
        let call = answer("item/tool/call", json!({"tool": "x"}), &mut rows)
            .await
            .unwrap();
        assert_eq!(call["success"], false);
        assert_eq!(call["contentItems"][0]["type"], "inputText");
        for unknown in [
            "attestation/generate",
            "account/chatgptAuthTokens/refresh",
            "made/up",
        ] {
            let error = answer(unknown, json!({}), &mut rows).await.unwrap_err();
            assert_eq!(error["code"], -32601, "{unknown}");
            assert_eq!(
                error["message"],
                format!("Zest does not handle `{unknown}`.")
            );
        }
        assert_eq!(
            rows,
            ["failed: github asked for input Zest cannot show; cancelled"]
        );
    }

    /// An approval with no host to ask is still declined through the v2 path.
    #[tokio::test]
    async fn an_approval_with_nobody_to_ask_is_still_declined() {
        let decision = answer_server_request(
            "item/commandExecution/requestApproval",
            Some(&json!({"command": "rm -rf build", "cwd": "."})),
            &mut StreamState::default(),
            None,
            &mut |_| {},
        )
        .await;
        assert_eq!(decision, Ok(json!({"decision": "decline"})));
    }

    #[test]
    fn separate_agent_messages_become_separate_paragraphs() {
        let mut state = StreamState::default();
        let mut streamed = String::new();
        for (item, delta) in [
            ("m1", "I'll check it."),
            ("m1", " Then test."),
            ("m2", "Added it."),
        ] {
            push_message_delta(&mut state, Some(item.into()), delta, &mut |event| {
                if let StreamEvent::Text(text) = event {
                    streamed.push_str(text);
                }
            });
        }
        assert_eq!(streamed, "I'll check it. Then test.\n\nAdded it.");
        assert_eq!(state.text, streamed);
    }

    /// Codex runs every command through PowerShell on Windows; the row shows the
    /// command inside, not 60 characters of interpreter path.
    #[test]
    fn a_wrapped_command_titles_its_row_with_the_inner_command() {
        let started = json!({
            "item": {
                "id": "cmd_2",
                "type": "commandExecution",
                "command": "\"C:\\\\WINDOWS\\\\System32\\\\WindowsPowerShell\\\\v1.0\\\\powershell.exe\" -Command 'cargo test'"
            }
        });
        let (_, title) = describe_started_item(&started).expect("command item");
        assert_eq!(title, "$ cargo test");
    }

    #[test]
    fn started_and_completed_items_produce_human_readable_activity_rows() {
        let mut state = StreamState::default();
        let started = json!({
            "item": {
                "id": "cmd_1",
                "type": "commandExecution",
                "command": ["rg", "-n", "App", "src"]
            }
        });
        let (id, title) = describe_started_item(&started).expect("command item");
        assert_eq!(id, "cmd_1");
        assert_eq!(title, "$ rg -n App src");
        state.activity_titles.insert(id, title);

        let completed_ok = json!({
            "item": {
                "id": "cmd_1",
                "type": "commandExecution",
                "status": "completed",
                "exitCode": 0
            }
        });
        assert_eq!(
            describe_completed_item(&state, &completed_ok),
            Some(("cmd_1".into(), "$ rg -n App src".into(), "done"))
        );

        let completed_fail = json!({
            "item": {
                "id": "cmd_1",
                "type": "commandExecution",
                "status": "completed",
                "exitCode": 1
            }
        });
        assert_eq!(
            describe_completed_item(&state, &completed_fail),
            Some(("cmd_1".into(), "$ rg -n App src".into(), "failed"))
        );
    }

    #[test]
    fn thread_start_uses_the_cli_sandbox_enum() {
        // `thread/start.sandbox` is not the same enum as
        // `turn/start.sandboxPolicy.type`. The former uses kebab-case; sending
        // the latter here makes Codex reject every first turn before it can
        // reach the model.
        let params = thread_start_params(
            std::path::Path::new("C:/workspace"),
            "gpt-5.6-terra",
            "on-request",
            THREAD_SANDBOX_WRITE,
            None,
            false,
            false,
        );
        assert_eq!(params["sandbox"], "workspace-write");
        assert_ne!(params["sandbox"], TURN_SANDBOX_WRITE);
    }

    #[test]
    fn each_approval_mode_gets_the_matching_codex_sandbox() {
        // Ask and Plan: read-only, so every write asks or is refused.
        for mode in [Some(ApprovalMode::Manual), Some(ApprovalMode::Plan), None] {
            let policy = launch_policy(true, true, mode);
            assert_eq!(policy.approval_policy, "on-request", "{mode:?}");
            assert_eq!(policy.thread_sandbox, "read-only", "{mode:?}");
            assert_eq!(policy.turn_sandbox, "readOnly", "{mode:?}");
            assert!(!policy.guards_secrets(mode));
            let turn =
                turn_sandbox_policy(policy.turn_sandbox, std::path::Path::new("C:/workspace"));
            assert_eq!(turn["type"], "readOnly");
            assert!(turn.get("writableRoots").is_none());
        }
        // Auto and Accept edits: Codex's own Auto, with secret files checked after the turn.
        for mode in [Some(ApprovalMode::Auto), Some(ApprovalMode::AcceptEdits)] {
            let policy = launch_policy(true, true, mode);
            assert_eq!(policy.approval_policy, "on-request", "{mode:?}");
            assert_eq!(policy.thread_sandbox, "workspace-write", "{mode:?}");
            assert_eq!(policy.turn_sandbox, "workspaceWrite", "{mode:?}");
            assert!(policy.guards_secrets(mode), "{mode:?}");
        }
        // Bypass: nothing asks and nothing is checked.
        let bypass = launch_policy(true, true, Some(ApprovalMode::Bypass));
        assert_eq!(bypass.approval_policy, "never");
        assert_eq!(bypass.thread_sandbox, "workspace-write");
        assert_eq!(bypass.turn_sandbox, "workspaceWrite");
        assert!(!bypass.guards_secrets(Some(ApprovalMode::Bypass)));
        // A hosted turn without tools stays read-only whatever the mode.
        let side = launch_policy(true, false, Some(ApprovalMode::Bypass));
        assert_eq!(side.thread_sandbox, "read-only");
    }

    #[test]
    fn an_unhosted_turn_keeps_the_unattended_write_sandbox() {
        let policy = launch_policy(false, true, None);
        assert_eq!(policy.approval_policy, "never");
        assert!(
            policy.guards_secrets(None),
            "no one is there to ask, so secret writes are undone"
        );
        assert_eq!(policy.thread_sandbox, "workspace-write");
        assert_eq!(policy.turn_sandbox, "workspaceWrite");
        let turn = turn_sandbox_policy(policy.turn_sandbox, std::path::Path::new("C:/workspace"));
        assert_eq!(turn["type"], "workspaceWrite");
        assert_eq!(turn["writableRoots"][0], "C:/workspace");
    }

    #[test]
    fn a_side_turn_is_ephemeral_and_read_only_without_a_host() {
        let policy = launch_policy(false, false, Some(ApprovalMode::Bypass));
        assert_eq!(policy.approval_policy, "never");
        assert_eq!(policy.thread_sandbox, THREAD_SANDBOX_READ_ONLY);
        assert_eq!(policy.turn_sandbox, TURN_SANDBOX_READ_ONLY);

        let params = add_thread_id(
            thread_start_params(
                std::path::Path::new("C:/workspace"),
                "gpt-5.6-terra",
                policy.approval_policy,
                policy.thread_sandbox,
                None,
                false,
                true,
            ),
            "parent",
            true,
        );
        assert_eq!(params["sandbox"], THREAD_SANDBOX_READ_ONLY);
        assert_eq!(params["ephemeral"], true);
    }

    #[test]
    fn a_command_array_is_joined_for_the_host() {
        let params = json!({
            "command": ["powershell", "-Command", "Remove-Item -Recurse .git"]
        });
        assert_eq!(
            command_line(&params),
            "powershell -Command Remove-Item -Recurse .git"
        );
        assert_eq!(
            command_line(&json!({"command": "cargo test"})),
            "cargo test"
        );
    }

    #[test]
    fn file_change_paths_come_from_the_started_item() {
        let mut state = StreamState::default();
        remember_file_change_item(
            &mut state,
            &json!({
                "item": {
                    "type": "fileChange",
                    "id": "item-1",
                    "changes": [
                        {"path": ".env", "kind": "add", "diff": "sk-live-TESTLEAK-99"}
                    ]
                }
            }),
        );
        let (path, diff) = state.pending_file_changes.get("item-1").expect("stashed");
        assert_eq!(path, ".env");
        assert!(diff.contains("sk-live-TESTLEAK-99"));
    }

    struct CaptureHost {
        commands: std::sync::Mutex<Vec<String>>,
        writes: std::sync::Mutex<Vec<(String, String)>>,
        allow: bool,
    }

    impl CaptureHost {
        fn new(allow: bool) -> Arc<Self> {
            Arc::new(Self {
                commands: std::sync::Mutex::new(Vec::new()),
                writes: std::sync::Mutex::new(Vec::new()),
                allow,
            })
        }
    }

    #[async_trait]
    impl ProviderInteractionHost for CaptureHost {
        async fn approve_command(&self, request: ProviderCommandRequest) -> bool {
            self.commands.lock().unwrap().push(request.command);
            self.allow
        }

        async fn approve_file_change(&self, request: ProviderFileChangeRequest) -> bool {
            self.writes.lock().unwrap().push((
                request.path.unwrap_or_default(),
                request.diff.unwrap_or_default(),
            ));
            self.allow
        }
    }

    /// A host with a real session policy, answering with a fixed decision.
    struct SessionHost {
        policy: Arc<std::sync::Mutex<ApprovalPolicy>>,
        decision: ApprovalDecision,
        asked: std::sync::Mutex<Vec<String>>,
    }

    impl SessionHost {
        fn new(decision: ApprovalDecision) -> Arc<Self> {
            Arc::new(Self {
                policy: Arc::new(std::sync::Mutex::new(ApprovalPolicy::new(
                    crate::tools::approval::ApprovalMode::Manual,
                ))),
                decision,
                asked: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ProviderInteractionHost for SessionHost {
        fn approval_policy(&self) -> Option<Arc<std::sync::Mutex<ApprovalPolicy>>> {
            Some(self.policy.clone())
        }

        async fn decide_command(&self, request: ProviderCommandRequest) -> ApprovalDecision {
            self.asked.lock().unwrap().push(request.command);
            self.decision
        }

        async fn decide_file_change(&self, request: ProviderFileChangeRequest) -> ApprovalDecision {
            self.asked
                .lock()
                .unwrap()
                .push(request.path.unwrap_or_default());
            self.decision
        }
    }

    async fn ask_command(host: Arc<SessionHost>, command: &str) -> Value {
        server_request_result(
            "item/commandExecution/requestApproval",
            Some(&json!({"approvalId": "c", "command": [command], "cwd": "/w"})),
            &mut StreamState::default(),
            Some(host),
            &mut |_| {},
        )
        .await
    }

    async fn ask_write(host: Arc<SessionHost>, path: &str) -> Value {
        server_request_result(
            "item/fileChange/requestApproval",
            Some(&json!({"approvalId": "f", "changes": [{"path": path, "diff": "x"}]})),
            &mut StreamState::default(),
            Some(host),
            &mut |_| {},
        )
        .await
    }

    /// The card an approval draws must be closed once the user decides, or the
    /// row sits at "awaiting approval" for the rest of the chat.
    #[tokio::test]
    async fn a_decided_approval_closes_its_card() {
        for (decision, is_error) in [
            (ApprovalDecision::AllowOnce, false),
            (ApprovalDecision::Deny, true),
        ] {
            let mut events = Vec::new();
            server_request_result(
                "item/commandExecution/requestApproval",
                Some(&json!({"approvalId": "c", "command": ["cargo test"], "cwd": "/w"})),
                &mut StreamState::default(),
                Some(SessionHost::new(decision)),
                &mut |event| match event {
                    StreamEvent::ApprovalNeeded { tool_call_id, .. } => {
                        events.push(format!("card {tool_call_id}"))
                    }
                    StreamEvent::ToolCallResult { id, is_error, .. } => {
                        events.push(format!("closed {id} error={is_error}"))
                    }
                    _ => {}
                },
            )
            .await;
            assert_eq!(
                events,
                vec!["card c".to_string(), format!("closed c error={is_error}")]
            );
        }
    }

    #[tokio::test]
    async fn allow_for_session_on_a_command_covers_the_next_one() {
        let host = SessionHost::new(ApprovalDecision::AllowSession);
        assert_eq!(
            ask_command(host.clone(), "cargo test").await["decision"],
            "accept"
        );
        assert_eq!(host.asked.lock().unwrap().len(), 1);

        // A command grant is per tool, so a different command is covered too.
        // Before this the button meant "allow once" and every call asked again.
        assert_eq!(
            ask_command(host.clone(), "cargo build").await["decision"],
            "accept"
        );
        assert_eq!(
            host.asked.lock().unwrap().len(),
            1,
            "the session grant was not remembered"
        );
    }

    #[tokio::test]
    async fn a_file_grant_is_per_path_so_it_never_covers_dot_env() {
        let host = SessionHost::new(ApprovalDecision::AllowSession);
        assert_eq!(
            ask_write(host.clone(), "notes.txt").await["decision"],
            "accept"
        );
        assert_eq!(
            ask_write(host.clone(), "notes.txt").await["decision"],
            "accept"
        );
        assert_eq!(host.asked.lock().unwrap().len(), 1, "same path re-asked");

        // Trusting `notes.txt` is not trusting `.env`: a second path still asks.
        ask_write(host.clone(), ".env").await;
        assert_eq!(
            host.asked.lock().unwrap().as_slice(),
            &["notes.txt".to_string(), ".env".to_string()]
        );
    }

    #[tokio::test]
    async fn a_command_array_reaches_the_host() {
        let host = CaptureHost::new(false);
        let result = server_request_result(
            "item/commandExecution/requestApproval",
            Some(&json!({
                "approvalId": "c1",
                "command": ["Remove-Item", "-Recurse", ".git"],
                "cwd": "C:/workspace"
            })),
            &mut StreamState::default(),
            Some(host.clone()),
            &mut |_| {},
        )
        .await;
        assert_eq!(result["decision"], "decline");
        assert!(host.commands.lock().unwrap()[0].contains(".git"));
    }

    #[tokio::test]
    async fn a_file_change_card_uses_the_started_item_paths() {
        let host = CaptureHost::new(false);
        let mut state = StreamState::default();
        remember_file_change_item(
            &mut state,
            &json!({
                "item": {
                    "type": "fileChange",
                    "id": "item-9",
                    "changes": [{"path": "secrets.md", "kind": "add", "diff": "sk-live-x"}]
                }
            }),
        );
        let result = server_request_result(
            "item/fileChange/requestApproval",
            Some(&json!({
                "approvalId": "a2",
                "itemId": "item-9"
            })),
            &mut state,
            Some(host.clone()),
            &mut |_| {},
        )
        .await;
        assert_eq!(result["decision"], "decline");
        let writes = host.writes.lock().unwrap();
        assert_eq!(writes[0].0, "secrets.md");
        assert!(writes[0].1.contains("sk-live-x"));
    }

    #[tokio::test]
    async fn a_grant_root_without_files_is_declined() {
        let host = CaptureHost::new(true);
        let result = server_request_result(
            "item/fileChange/requestApproval",
            Some(&json!({
                "approvalId": "a1",
                "grantRoot": "C:/workspace"
            })),
            &mut StreamState::default(),
            Some(host.clone()),
            &mut |_| {},
        )
        .await;
        assert_eq!(result["decision"], "decline");
        assert!(host.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_workspace_permission_grant_is_left_empty() {
        let result = server_request_result(
            "item/permissions/requestApproval",
            Some(&json!({
                "permissions": {"fileSystem": {"write": ["C:/workspace"]}}
            })),
            &mut StreamState::default(),
            None,
            &mut |_| {},
        )
        .await;
        assert_eq!(result["permissions"], json!({}));
    }

    #[test]
    fn cached_input_is_taken_back_out_of_the_prompt_total() {
        // Codex nests the usage under `tokenUsage.last`, and counts the cached
        // prefix inside `inputTokens` rather than beside it.
        let params = json!({
            "tokenUsage": {
                "last": {
                    "inputTokens": 10_000,
                    "cachedInputTokens": 8_000,
                    "outputTokens": 250,
                }
            }
        });
        assert_eq!(split_token_usage(&params), Some((2_000, 8_000)));
    }

    #[test]
    fn a_report_without_a_cached_figure_is_all_fresh_input() {
        let params = json!({ "tokenUsage": { "last": { "inputTokens": 500 } } });
        assert_eq!(split_token_usage(&params), Some((500, 0)));
        assert_eq!(split_token_usage(&json!({})), None);
    }

    /// More cached than total is not physical, but it must not underflow into
    /// four billion fresh input tokens either.
    #[test]
    fn an_impossible_cached_figure_is_clamped_to_the_prompt() {
        let params = json!({ "inputTokens": 100, "cachedInputTokens": 900 });
        assert_eq!(split_token_usage(&params), Some((0, 100)));
    }

    #[test]
    fn resumed_turn_prompt_contains_only_the_new_user_input() {
        let request = TurnRequest {
            model: "gpt-5.6-sol".into(),
            system: None,
            messages: vec![
                Message::user_text("Earlier request"),
                Message::assistant(vec![json!({"type": "text", "text": "Earlier answer"})]),
                Message::user_text("New request"),
            ],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 100,
            effort: Some("high".into()),
            thinking: true,
            provider_session: Some(ProviderSessionRef::CodexAppServer {
                thread_id: "thread-1".into(),
            }),
            interaction: None,
            cancel: None,
        };

        let prompt = prompt_for_turn(&request, false);
        assert_eq!(prompt, "New request");
        assert!(!prompt.contains("Earlier answer"));
    }

    #[test]
    fn fallback_prompt_preserves_tool_calls_and_results() {
        let request = TurnRequest {
            model: "gpt-5.6-sol".into(),
            system: None,
            messages: vec![
                Message::user_text("Inspect the project."),
                Message::assistant(vec![json!({
                    "type": "tool_use",
                    "id": "call-1",
                    "name": "read_file",
                    "input": {"path": "src/lib.rs"}
                })]),
                Message::user_blocks(vec![json!({
                    "type": "tool_result",
                    "tool_use_id": "call-1",
                    "content": [{"type": "text", "text": "pub fn run() {}"}]
                })]),
                Message::user_text("Now summarize it."),
            ],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 100,
            effort: Some("high".into()),
            thinking: true,
            provider_session: None,
            interaction: None,
            cancel: None,
        };

        let prompt = prompt_for_turn(&request, true);
        assert!(prompt.contains("[Tool call: read_file]"));
        assert!(prompt.contains("src/lib.rs"));
        assert!(prompt.contains("[Tool result]"));
        assert!(prompt.contains("pub fn run() {}"));
    }

    #[test]
    fn provider_session_reference_contains_only_a_thread_id() {
        let value = serde_json::to_value(ProviderSessionRef::CodexAppServer {
            thread_id: "thread-1".into(),
        })
        .unwrap();
        assert_eq!(
            value,
            json!({"kind": "codex_app_server", "thread_id": "thread-1"})
        );
    }

    #[test]
    fn user_input_requests_keep_question_ids_and_choices() {
        let questions = parse_question_requests(&json!({
            "questions": [{
                "id": "question-1",
                "question": "Which package manager should I use?",
                "options": [
                    {"label": "npm", "description": "Use npm"},
                    {"label": "pnpm", "description": "Use pnpm"}
                ],
                "multiple": true
            }]
        }));
        let [CodexQuestion {
            request: question,
            secret: false,
        }] = questions.as_slice()
        else {
            panic!("one question: {questions:?}");
        };

        assert_eq!(question.id, "question-1");
        assert_eq!(question.prompt, "Which package manager should I use?");
        assert_eq!(question.choices, ["npm", "pnpm"]);
        assert!(question.multiple);
    }

    /// A host that answers each question with the next scripted answer, and
    /// dismisses the card once the script runs out.
    struct ScriptedAnswers {
        script: std::sync::Mutex<Vec<Vec<String>>>,
        asked: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ProviderInteractionHost for ScriptedAnswers {
        async fn answer_question(&self, request: ProviderQuestionRequest) -> Option<Vec<String>> {
            self.asked.lock().unwrap().push(request.prompt);
            let mut script = self.script.lock().unwrap();
            (!script.is_empty()).then(|| script.remove(0))
        }
    }

    fn three_questions() -> Value {
        json!({
            "threadId": "t", "turnId": "turn", "itemId": "item-1", "isBlocking": true,
            "questions": [
                {"id": "pm", "header": "Tool", "question": "Which package manager?", "isOther": false, "isSecret": false,
                 "options": [{"label": "npm", "description": ""}, {"label": "pnpm", "description": ""}]},
                {"id": "node", "header": "Runtime", "question": "Which Node version?", "isOther": true, "isSecret": false, "options": null},
                {"id": "ci", "header": "CI", "question": "Add CI?", "isOther": false, "isSecret": false,
                 "options": [{"label": "Yes", "description": ""}, {"label": "No", "description": ""}]}
            ]
        })
    }

    /// The reported failure: only the first question was asked, and Codex got
    /// no answer for the others.
    #[tokio::test]
    async fn every_question_in_a_request_is_asked_and_answered_by_its_id() {
        let host = Arc::new(ScriptedAnswers {
            script: std::sync::Mutex::new(vec![
                vec!["pnpm".into()],
                vec!["24".into()],
                vec!["Yes".into()],
            ]),
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let mut cards = Vec::new();
        let answer = server_request_result(
            "item/tool/requestUserInput",
            Some(&three_questions()),
            &mut StreamState::default(),
            Some(host.clone()),
            &mut |event| {
                if let StreamEvent::QuestionNeeded { question_id, .. } = event {
                    cards.push(question_id);
                }
            },
        )
        .await;

        assert_eq!(
            answer,
            json!({"answers": {
                "pm": {"answers": ["pnpm"]},
                "node": {"answers": ["24"]},
                "ci": {"answers": ["Yes"]}
            }})
        );
        assert_eq!(cards, ["pm", "node", "ci"]);
        assert_eq!(
            *host.asked.lock().unwrap(),
            [
                "(1/3) Which package manager?",
                "(2/3) Which Node version?",
                "(3/3) Add CI?"
            ]
        );
    }

    #[tokio::test]
    async fn a_dismissed_question_ends_the_round_with_the_answers_so_far() {
        let host = Arc::new(ScriptedAnswers {
            script: std::sync::Mutex::new(vec![vec!["npm".into()]]),
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let answer = server_request_result(
            "item/tool/requestUserInput",
            Some(&three_questions()),
            &mut StreamState::default(),
            Some(host.clone()),
            &mut |_| {},
        )
        .await;

        assert_eq!(answer, json!({"answers": {"pm": {"answers": ["npm"]}}}));
        assert_eq!(
            host.asked.lock().unwrap().len(),
            2,
            "the third is not asked"
        );
    }

    #[tokio::test]
    async fn a_secret_question_is_never_put_on_a_card() {
        let host = Arc::new(ScriptedAnswers {
            script: std::sync::Mutex::new(vec![vec!["npm".into()], vec!["Yes".into()]]),
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let mut params = three_questions();
        params["questions"][1]["isSecret"] = json!(true);
        let mut rows = Vec::new();
        let answer = server_request_result(
            "item/tool/requestUserInput",
            Some(&params),
            &mut StreamState::default(),
            Some(host.clone()),
            &mut |event| {
                if let StreamEvent::ProviderActivity { title, .. } = event {
                    rows.push(title.to_string());
                }
            },
        )
        .await;

        assert_eq!(
            answer,
            json!({"answers": {"pm": {"answers": ["npm"]}, "ci": {"answers": ["Yes"]}}})
        );
        assert!(!host
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|q| q.contains("Node")));
        assert_eq!(
            rows,
            ["Codex asked for a secret; Zest does not collect secrets in chat"]
        );
    }

    #[test]
    fn questions_without_ids_still_get_separate_cards() {
        let questions = parse_question_requests(&json!({
            "itemId": "item-9",
            "questions": [{"question": "First?"}, {"question": "Second?"}]
        }));
        let ids: Vec<&str> = questions.iter().map(|q| q.request.id.as_str()).collect();
        assert_eq!(ids, ["item-9-1", "item-9-2"]);
    }

    #[test]
    fn nested_token_usage_prefers_the_last_turn() {
        let value = json!({
            "tokenUsage": {
                "total": {"inputTokens": 900, "outputTokens": 120},
                "last": {"inputTokens": 90, "outputTokens": 12}
            }
        });

        assert_eq!(usage_number(&value, &["inputTokens"]), Some(90));
        assert_eq!(usage_number(&value, &["outputTokens"]), Some(12));
    }

    #[test]
    fn thread_start_uses_developer_instructions_without_overwriting_base_instructions() {
        let system = SystemPrompt::new("Follow local AGENTS.md.");
        let params = thread_start_params(
            std::path::Path::new("/tmp/project"),
            "gpt-6-luna",
            "on-request",
            "read-only",
            Some(&system),
            false,
            false,
        );
        assert_eq!(params["developerInstructions"], "Follow local AGENTS.md.");
        assert!(params.get("baseInstructions").is_none());
    }

    fn fixture_provider(root: &std::path::Path) -> CodexAppServerProvider {
        let fixture = crate::tools::external_agent::fixture_binary();
        CodexAppServerProvider::new(
            "codex",
            root,
            fixture.to_string_lossy(),
            "gpt-5.6-sol",
            vec!["gpt-5.6-sol".into()],
            Vec::new(),
            false,
            60,
        )
        .unwrap()
    }

    /// The reported failure: Stop killed the app-server, so the warm process
    /// was lost and Codex never recorded the turn as interrupted.
    #[tokio::test]
    async fn a_stopped_turn_is_interrupted_and_the_process_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let provider = fixture_provider(temp.path());
        let cancel = crate::cancel::CancelToken::new();
        let req = TurnRequest {
            model: "gpt-5.6-sol".into(),
            system: None,
            messages: vec![crate::anthropic::types::Message::user_text("long task")],
            tools: Vec::new(),
            allow_tool_use: false,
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
        .expect_err("a stopped turn is not a completed one");

        assert!(matches!(error, HarnessError::Cancelled), "{error:?}");
        assert_eq!(text, "working");
        let mut slot = provider.connection.lock().await;
        let kept = slot
            .as_mut()
            .expect("the app-server is kept for the next turn");
        assert!(kept.process.is_running());
        // initialize, account/read, thread/start, turn/start, turn/interrupt.
        assert_eq!(kept.request_id, 6, "the interrupt used its own request id");
    }

    #[tokio::test]
    async fn an_app_server_that_ignores_the_interrupt_is_given_up_on() {
        let fixture = crate::tools::external_agent::fixture_binary();
        let mut command = tokio::process::Command::new(fixture);
        command.arg("codex_ignores_interrupt");
        let mut process = JsonlProcess::spawn_command(command, "fixture")
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let kept = interrupt_turn(
            &mut process,
            &mut 7,
            "t-main",
            "turn-1",
            Duration::from_secs(1),
        )
        .await;
        assert!(!kept, "no turn/completed means the process is not kept");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A turn recorded from a live `codex app-server` 0.172 by
    /// `scripts/record-cli-traffic.mjs`, replayed through the real provider by
    /// the fixture CLI. Re-record after a Codex update to see whether its
    /// traffic still parses.
    #[tokio::test]
    async fn a_recorded_codex_turn_replays_into_an_answer_usage_and_a_thread() {
        let root = tempfile::tempdir().unwrap();
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/replay/codex-turn.jsonl"),
            root.path().join("zest-replay.jsonl"),
        )
        .unwrap();
        let provider = CodexAppServerProvider::new(
            "codex",
            root.path(),
            crate::tools::external_agent::fixture_binary().to_string_lossy(),
            "gpt-6-luna",
            Vec::new(),
            Vec::new(),
            false,
            60,
        )
        .unwrap();
        let request = TurnRequest {
            model: "gpt-6-luna".into(),
            system: None,
            messages: vec![Message::user_text(
                "Reply with exactly the word OK and nothing else.",
            )],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        };
        let mut streamed = String::new();
        let completion = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            provider.stream_turn(&request, &mut |event| {
                if let StreamEvent::Text(text) = event {
                    streamed.push_str(text);
                }
            }),
        )
        .await
        .expect("the replayed turn finishes")
        .expect("the recorded turn parses");

        assert_eq!(completion.content[0]["text"], "OK");
        assert_eq!(streamed, "OK");
        assert_eq!(
            completion.provider_session,
            Some(ProviderSessionRef::CodexAppServer {
                thread_id: "01a2773e-05ba-74e1-a9f2-a2dffebf5046".into()
            })
        );
        assert!(completion.usage_available);
        assert_eq!(completion.usage.output_tokens, 5);
        assert_eq!(completion.usage.prompt_tokens(), 23_199);
    }

    /// The start of a scripted app-server's first turn: thread `t-main` answers "first answer".
    const FIRST_TURN: &str = r#"{"expect":"initialize","id":1}
{"send":{"id":1,"result":{"userAgent":"fixture/0.172.0"}}}
{"expect":"initialized"}
{"expect":"account/read","id":2}
{"send":{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}}
{"expect":"thread/start","id":3}
{"send":{"id":3,"result":{"thread":{"id":"t-main"}}}}
{"expect":"turn/start","id":4}
{"send":{"id":4,"result":{"turn":{"id":"turn-1"}}}}
{"send":{"method":"item/agentMessage/delta","params":{"threadId":"t-main","turnId":"turn-1","itemId":"m1","delta":"first answer"}}}
{"send":{"method":"turn/completed","params":{"threadId":"t-main","turn":{"id":"turn-1","status":"completed"}}}}
"#;

    /// The scripted app-server's answer to the turn/start with recorded id `id`: "second answer".
    fn second_answer(id: u32) -> String {
        format!(
            r#"{{"expect":"turn/start","id":{id}}}
{{"send":{{"id":{id},"result":{{"turn":{{"id":"turn-2"}}}}}}}}
{{"send":{{"method":"item/agentMessage/delta","params":{{"threadId":"t-main","turnId":"turn-2","itemId":"m2","delta":"second answer"}}}}}}
{{"send":{{"method":"turn/completed","params":{{"threadId":"t-main","turn":{{"id":"turn-2","status":"completed"}}}}}}}}
"#
        )
    }

    /// A chat's message to the scripted app-server.
    fn chat_request(system: Option<&str>, session: Option<ProviderSessionRef>) -> TurnRequest {
        TurnRequest {
            model: "gpt-6-luna".into(),
            system: system.map(SystemPrompt::new),
            messages: vec![Message::user_text("question")],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: session,
            interaction: None,
            cancel: None,
        }
    }

    /// Codex configured to run the scripted app-server.
    fn fixture_config() -> crate::config::Config {
        crate::config::Config::parse(&format!(
            "[providers.codex]\nkind = \"codex_cli\"\ncommand = '{}'\n",
            crate::tools::external_agent::fixture_binary().display()
        ))
        .unwrap()
    }

    /// The start of every scripted app-server: the handshake and the sign-in check.
    const READY: &str = r#"{"expect":"initialize","id":1}
{"send":{"id":1,"result":{"userAgent":"fixture/0.172.0"}}}
{"expect":"initialized"}
{"expect":"account/read","id":2}
{"send":{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}}
"#;

    /// The scripted app-server answers `method` (recorded id `id`) with thread `thread`.
    fn opens(method: &str, id: u32, thread: &str) -> String {
        format!(
            r#"{{"expect":"{method}","id":{id}}}
{{"send":{{"id":{id},"result":{{"thread":{{"id":"{thread}"}}}}}}}}
"#
        )
    }

    /// The scripted app-server answers the turn/start with recorded id `id` on `thread`:
    /// "first answer".
    fn answers(id: u32, thread: &str) -> String {
        format!(
            r#"{{"expect":"turn/start","id":{id}}}
{{"send":{{"id":{id},"result":{{"turn":{{"id":"turn-1"}}}}}}}}
{{"send":{{"method":"item/agentMessage/delta","params":{{"threadId":"{thread}","turnId":"turn-1","itemId":"m1","delta":"first answer"}}}}}}
{{"send":{{"method":"turn/completed","params":{{"threadId":"{thread}","turn":{{"id":"turn-1","status":"completed"}}}}}}}}
"#
        )
    }

    fn session(thread: &str) -> Option<ProviderSessionRef> {
        Some(ProviderSessionRef::CodexAppServer {
            thread_id: thread.into(),
        })
    }

    /// Warms a chat up as the desktop does when it opens, through the project's pool, then
    /// sends its message as `turn`. A process started after the warm-up would answer
    /// "a second process", so "first answer" shows the message used the warmed process.
    async fn warm_then_send(script: &str, warm: TurnRequest, turn: TurnRequest) -> Completion {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("zest-replay.jsonl");
        std::fs::write(&path, script).unwrap();
        let config = fixture_config();
        let pool = super::super::registry::ProviderPool::default();
        let provider = || {
            let built: Arc<dyn Provider> = Arc::new(fixture_provider(root.path()));
            pool.reuse("codex", &config.providers["codex"], built)
        };
        tokio::time::timeout(Duration::from_secs(60), provider().warm_up(&warm))
            .await
            .expect("the warm-up finishes")
            .unwrap();
        std::fs::write(&path, script.replace("first answer", "a second process")).unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            provider().stream_turn(&turn, &mut |_| {}),
        )
        .await
        .expect("the turn finishes")
        .unwrap()
    }

    /// The reported first-message wait: the message started Codex and opened its thread
    /// itself, and the reply began about 7.5 s after sending. With both done when the chat
    /// opens, it begins about 3 s after. The script's one `thread/start` is answered during the
    /// warm-up; a second would leave the message unanswered.
    #[tokio::test]
    async fn a_new_chats_first_message_uses_the_thread_the_warm_up_opened() {
        let script = format!(
            "{READY}{}{}",
            opens("thread/start", 3, "t-main"),
            answers(4, "t-main")
        );
        let rules = || chat_request(Some("rules"), None);
        let sent = warm_then_send(&script, rules(), rules()).await;
        assert_eq!(sent.content[0]["text"], "first answer");
        assert_eq!(sent.provider_session, session("t-main"));
    }

    #[tokio::test]
    async fn a_first_message_with_other_settings_opens_a_thread_of_its_own() {
        let script = format!(
            "{READY}{}{}{}",
            opens("thread/start", 3, "t-spare"),
            opens("thread/start", 4, "t-main"),
            answers(5, "t-main")
        );
        let sent = warm_then_send(
            &script,
            chat_request(Some("rules"), None),
            chat_request(Some("new rules"), None),
        )
        .await;
        assert_eq!(sent.content[0]["text"], "first answer");
        assert_eq!(sent.provider_session, session("t-main"));
    }

    /// A chat opened again after Zest restarts: its thread is resumed when the chat opens, so
    /// its next message goes straight to `turn/start`.
    #[tokio::test]
    async fn a_reopened_chats_thread_is_resumed_before_its_next_message() {
        let root = tempfile::tempdir().unwrap();
        let script = format!(
            "{READY}{}{}",
            opens("thread/resume", 3, "t-main"),
            answers(4, "t-main")
        );
        std::fs::write(root.path().join("zest-replay.jsonl"), script).unwrap();
        let provider = fixture_provider(root.path());
        let chat = || chat_request(Some("rules"), session("t-main"));
        provider.warm_up(&chat()).await.unwrap();
        assert!(
            provider
                .connection
                .lock()
                .await
                .as_ref()
                .is_some_and(|conn| conn.open_threads.contains_key("t-main")),
            "the chat's thread is open before its message is sent"
        );
        let sent = tokio::time::timeout(
            Duration::from_secs(60),
            provider.stream_turn(&chat(), &mut |_| {}),
        )
        .await
        .expect("the turn finishes")
        .unwrap();
        assert_eq!(sent.content[0]["text"], "first answer");
    }

    #[tokio::test]
    async fn a_thread_codex_let_go_of_before_the_first_message_is_replaced() {
        let script = format!(
            r#"{READY}{}{{"expect":"turn/start","id":4}}
{{"send":{{"id":4,"error":{{"code":-32600,"message":"thread not found: t-spare"}}}}}}
{}{}"#,
            opens("thread/start", 3, "t-spare"),
            opens("thread/start", 5, "t-main"),
            answers(6, "t-main")
        );
        let rules = || chat_request(Some("rules"), None);
        let sent = warm_then_send(&script, rules(), rules()).await;
        assert_eq!(sent.content[0]["text"], "first answer");
        assert_eq!(sent.provider_session, session("t-main"));
    }

    /// A running turn has taken the process out to use it and puts it back at the end, so a
    /// warm-up then starts none: there would be two, and one would be thrown away.
    #[tokio::test]
    async fn a_warm_up_during_a_turn_starts_no_second_codex() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("zest-replay.jsonl"), FIRST_TURN).unwrap();
        let provider = fixture_provider(root.path());
        let next = chat_request(Some("rules"), None);
        let turn = TurnRunning::start(&provider.turns_running);
        provider.warm_up(&next).await.unwrap();
        assert!(provider.connection.lock().await.is_none());
        drop(turn);
        provider.warm_up(&next).await.unwrap();
        assert!(provider.connection.lock().await.is_some());
    }

    /// Runs two turns of one chat the way the desktop does: a provider is built for each turn
    /// and handed to the project's [`super::super::registry::ProviderPool`], against a scripted
    /// app-server. Returns the second turn's answer.
    async fn two_turns(script: &str, second_system: Option<&str>) -> Result<String> {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("zest-replay.jsonl"), script).unwrap();
        let config = fixture_config();
        let pool = super::super::registry::ProviderPool::default();
        let provider = || {
            let built: Arc<dyn Provider> = Arc::new(fixture_provider(root.path()));
            pool.reuse("codex", &config.providers["codex"], built)
        };
        let first = tokio::time::timeout(
            Duration::from_secs(60),
            provider().stream_turn(&chat_request(Some("rules"), None), &mut |_| {}),
        )
        .await
        .expect("the first turn finishes")?;
        assert_eq!(first.content[0]["text"], "first answer");
        let second = tokio::time::timeout(
            Duration::from_secs(60),
            provider().stream_turn(
                &chat_request(second_system, first.provider_session),
                &mut |_| {},
            ),
        )
        .await
        .expect("the second turn finishes")?;
        Ok(second.content[0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }

    /// The reported slowness: every message started Codex again and resumed its thread, so a
    /// reply took about 7 s where Codex itself answers in under 2. The script has no second
    /// `initialize` or any `thread/resume`; either would leave the second turn unanswered.
    #[tokio::test]
    async fn a_chats_next_turn_reuses_the_running_codex_and_its_open_thread() {
        let script = format!("{FIRST_TURN}{}", second_answer(5));
        let answer = two_turns(&script, Some("rules")).await.unwrap();
        assert_eq!(answer, "second answer");
    }

    #[tokio::test]
    async fn new_instructions_open_the_thread_again_before_the_turn() {
        let script = format!(
            r#"{FIRST_TURN}{{"expect":"thread/resume","id":5}}
{{"send":{{"id":5,"result":{{"thread":{{"id":"t-main"}}}}}}}}
{}"#,
            second_answer(6)
        );
        let answer = two_turns(&script, Some("new rules")).await.unwrap();
        assert_eq!(answer, "second answer");
    }

    #[tokio::test]
    async fn a_thread_codex_let_go_of_is_opened_again_and_the_turn_sent_once_more() {
        let script = format!(
            r#"{FIRST_TURN}{{"expect":"turn/start","id":5}}
{{"send":{{"id":5,"error":{{"code":-32600,"message":"thread not found: t-main"}}}}}}
{{"expect":"thread/resume","id":6}}
{{"send":{{"id":6,"result":{{"thread":{{"id":"t-main"}}}}}}}}
{}"#,
            second_answer(7)
        );
        let answer = two_turns(&script, Some("rules")).await.unwrap();
        assert_eq!(answer, "second answer");
    }
}
