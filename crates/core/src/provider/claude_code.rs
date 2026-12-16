//! Claude Code as a first-class parent provider.
//!
//! Claude Code owns the subscription session and its own model/tool loop. Zest
//! supplies the project root and the parent conversation, then treats the CLI's
//! completed answer as one provider completion. This is intentionally separate
//! from the delegate_external worker path: no second Zest agent is created and
//! no isolated worktree or diff is introduced.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::claude_aliases;
use super::claude_cli_version::{self, CliVersion};
use super::claude_control::{
    control_response, decide, grant_target, initialize_request_id, initialize_response,
    interrupt_request, prepare_approval, preview_permission, remember_session_grant, render_diff,
    risk_for, stream_json_user_message, summarize, surface_for, unhandled_request_response,
    Surface, ToolPermissionRequest,
};
use super::claude_stream::ClaudeNormalizer;
use super::session::JsonlProcess;
use super::stream_contract::{RunOutcome, StreamNormalizer};
use super::turn_spec::{compose, AgentProfile, CompositionCapabilities, ToolScope, TurnSpec};
use super::{
    catalogue, CliRequirement, Completion, EffortPolicy, ModelSpec, Provider, ProviderSessionRef,
    StreamEvent, SystemPrompt, TurnRequest,
};
use crate::anthropic::types::Usage;
use crate::auth::{detect_claude_code, AuthStatus};
use crate::config::{
    ClaudeCodePermissionMode, ExternalAgentConfig, ExternalAgentMode, ExternalWorkspace,
    DEFAULT_CLAUDE_CODE_MODEL,
};
use crate::error::{HarnessError, Result};
use crate::thread::new_id;
use crate::tools::approval::{ApprovalDecision, ApprovalMode, PolicyOutcome, ToolRisk};
use crate::tools::bash::auto_eligible_for_external_provider;
use crate::tools::external_agent::{
    run_headless_turn_on, start_headless_session, ControlResponder, ExternalAgentEvent,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// The models Zest offers for Claude Code when the config names none.
///
/// Explicit ids only. The CLI's bare aliases (`opus`, `sonnet`, ...) were here
/// too, but the CLI resolves them to older models (`opus` ran as
/// `claude-opus-5`, `haiku` as Haiku 4.5), so each family appeared twice with
/// the short name quietly meaning the previous generation. A configured alias
/// is still honoured and labelled; see [`super::claude_aliases`].
///
/// `pub(crate)` so the driver builds the picker catalogue from the same list the
/// provider accepts.
pub(crate) const BUILTIN_MODELS: &[&str] = &[
    "claude-opus-5-5",
    "claude-fable-5-2",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-mythos-5-2",
    "claude-fable-5-1",
];

/// The oldest Claude Code CLI the API accepts each explicit model from.
///
/// From the API's own refusal, which names the version: on 2026-10-17 CLI
/// 2.1.220 was refused Opus 5.5 ("2.1.280 or newer is required") and Fable 5.1
/// ("2.1.251"), and ran Sonnet 5.5 and Haiku 5.5. A model missing here is
/// treated as runnable.
///
/// The [model configuration](https://code.claude.com/docs/en/model-config)
/// page names later releases (Sonnet 5.5 2.1.284, Haiku 5.5 2.1.293, Fable 5.1
/// 2.1.257). 2.1.220 ran Sonnet 5.5 regardless, so those are not what the API
/// enforces, and marking the default model on a CLI that runs it would teach
/// users to ignore the mark.
const MIN_CLI_VERSIONS: &[(&str, CliVersion)] = &[
    ("claude-opus-5-5", CliVersion::new(2, 1, 280)),
    ("claude-fable-5-1", CliVersion::new(2, 1, 251)),
];

fn min_cli_version(model: &str) -> Option<CliVersion> {
    MIN_CLI_VERSIONS
        .iter()
        .find(|(id, _)| *id == model)
        .map(|(_, minimum)| *minimum)
}

/// Set [`ModelSpec::needs_cli`] on every model `installed` is known to be too
/// old for. An unknown version marks nothing.
pub(crate) fn mark_cli_requirements(
    mut models: Vec<ModelSpec>,
    installed: Option<CliVersion>,
) -> Vec<ModelSpec> {
    for model in &mut models {
        model.needs_cli = installed
            .zip(min_cli_version(&model.id))
            .filter(|(installed, minimum)| installed < minimum)
            .map(|(installed, minimum)| CliRequirement {
                cli: "Claude Code".into(),
                minimum: minimum.to_string(),
                installed: installed.to_string(),
                update: "claude update".into(),
            });
    }
    models
}

/// The catalogue as the picker shows it: [`effort_catalogue`] plus what the CLI
/// behind `command` is too old to run.
pub(crate) fn picker_catalogue(
    default_model: &str,
    models: &[String],
    command: &str,
) -> Vec<ModelSpec> {
    mark_cli_requirements(
        effort_catalogue(default_model, models),
        claude_cli_version::installed(command),
    )
}

fn supports_effort(model: &str) -> bool {
    // The alias can still resolve to Haiku 4.5 on older clients or third-party
    // deployments. Only the explicit 5.5 id guarantees effort support.
    !model.contains("haiku") || model == "claude-haiku-5-5"
}

/// What Claude Code may reach while it is standing in as Zest's parent agent.
///
/// Passed on `--tools`, which narrows the built-in set. This is a scope
/// boundary, not a permission decision: `--permission-mode` still decides who
/// approves what is inside it. Deliberately *not* `--allowedTools`, which means
/// "run without asking" and would route straight around the approval card.
///
/// Everything left out acts outside the turn or outside Zest's window:
/// `CronCreate` / `CronDelete` / `CronList` / `ScheduleWakeup` schedule work
/// that outlives the chat, `RemoteTrigger` starts cloud agents, `SendMessage`
/// and `PushNotification` talk to things that are not this conversation,
/// `DesignSync` and `ReportFindings` render in Claude Code's own host UI, and
/// `Workflow` fans out to dozens of agents Zest has no way to show. The two
/// worktree tools are excluded for a different reason: Zest already owns
/// worktree isolation through `isolated_workspace`, and a second one opened
/// behind its back is a checkout nothing is tracking.
///
/// `Task` *is* included. A Claude Code subagent stays inside the same session,
/// the same tool scope, and the same approval callback, so it is ordinary work
/// rather than an escape from any of them. Note that the CLI calls the same
/// tool two things: `--tools` and `system:init` name it `Task`, and the
/// `tool_use` block in the stream names it `Agent`. Both have to be spelled
/// correctly in the place that uses them.
pub(crate) const ZEST_TOOL_SCOPE: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "NotebookEdit",
    "Glob",
    "Grep",
    "Bash",
    "PowerShell",
    "WebSearch",
    "WebFetch",
    "Task",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "Skill",
    "ToolSearch",
    "Monitor",
];

/// How many Claude Code processes one project keeps waiting for a prompt: a
/// chat in each half of a split view, and one ready for a new chat.
const MAX_KEPT: usize = 3;

/// A Claude Code process waiting for its next prompt.
struct KeptClaude {
    process: JsonlProcess,
    /// What it was started with, apart from the session it resumed. A turn
    /// with other settings (model, effort, approval mode, tools) cannot use it.
    settings: String,
    /// The session it holds: `None` for one started for a new chat that has
    /// not sent anything yet.
    session: Option<String>,
}

/// The settings a process was started with: its model and arguments, less
/// the session it resumes, which is matched on its own.
fn settings_key(model: &str, args: &[String]) -> String {
    let mut kept = vec![model];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--resume" => {
                args.next();
            }
            "--fork-session" => {}
            other => kept.push(other),
        }
    }
    kept.join("\u{0}")
}

pub struct ClaudeCodeProvider {
    id: String,
    root: PathBuf,
    command: String,
    default_model: String,
    models: Vec<ModelSpec>,
    allow_mcp: bool,
    permission_mode: ClaudeCodePermissionMode,
    disallowed_tools: Vec<String>,
    timeout_secs: u64,
    auth: AuthStatus,
    /// Processes kept open after a turn or started ahead of one, oldest first.
    ///
    /// Starting Claude Code and loading the session it resumes took about
    /// 1.5 s of every message; a process kept open answers the next prompt
    /// straight away. Dropping one stops it.
    kept: Mutex<Vec<KeptClaude>>,
    /// Sessions a turn is running in, so a warm-up does not start a second
    /// process for one of them.
    busy: Mutex<HashSet<String>>,
}

impl ClaudeCodeProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        root: impl Into<PathBuf>,
        command: impl Into<String>,
        model: Option<String>,
        models: Vec<String>,
        allow_mcp: bool,
        permission_mode: ClaudeCodePermissionMode,
        disallowed_tools: Vec<String>,
        timeout_secs: u64,
    ) -> Result<Self> {
        let command = command.into();
        if command.trim().is_empty() {
            return Err(HarnessError::Other(
                "Claude Code command cannot be empty".into(),
            ));
        }
        if timeout_secs == 0 || timeout_secs > 3_600 {
            return Err(HarnessError::Other(
                "Claude Code timeout_secs must be between 1 and 3600".into(),
            ));
        }

        let default_model = model
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CLAUDE_CODE_MODEL.to_string());
        let models = if models.is_empty() {
            BUILTIN_MODELS
                .iter()
                .map(|value| (*value).to_string())
                .collect()
        } else {
            models
        };

        Ok(Self {
            id: id.into(),
            root: root.into(),
            command,
            default_model: default_model.clone(),
            models: effort_catalogue(&default_model, &models),
            allow_mcp,
            permission_mode,
            disallowed_tools,
            timeout_secs,
            auth: detect_claude_code(),
            kept: Mutex::default(),
            busy: Mutex::default(),
        })
    }

    /// The kept process for a turn with `settings` in `session`, while it runs.
    fn take_kept(&self, settings: &str, session: Option<&str>) -> Option<JsonlProcess> {
        let mut kept = self.kept.lock().ok()?;
        let at = kept
            .iter()
            .position(|entry| entry.settings == settings && entry.session.as_deref() == session)?;
        let mut entry = kept.remove(at);
        drop(kept);
        entry.process.is_running().then_some(entry.process)
    }

    /// Whether a running process is kept for `settings` in `session`.
    fn has_kept(&self, settings: &str, session: Option<&str>) -> bool {
        let Ok(mut kept) = self.kept.lock() else {
            return false;
        };
        kept.iter_mut().any(|entry| {
            entry.settings == settings
                && entry.session.as_deref() == session
                && entry.process.is_running()
        })
    }

    /// Keep a process for the session's next turn. It replaces any other kept
    /// for that session (or, for a new chat, the other spare), and the oldest
    /// goes past [`MAX_KEPT`].
    fn keep(&self, entry: KeptClaude) {
        let Ok(mut kept) = self.kept.lock() else {
            return;
        };
        let mut stopped: Vec<KeptClaude> = Vec::new();
        let mut at = 0;
        while at < kept.len() {
            if kept[at].session == entry.session {
                stopped.push(kept.remove(at));
            } else {
                at += 1;
            }
        }
        kept.push(entry);
        while kept.len() > MAX_KEPT {
            stopped.push(kept.remove(0));
        }
        drop(kept);
        drop(stopped);
    }

    /// Mark `session` as in use by a turn until the guard drops.
    fn running_in(&self, session: Option<&str>) -> RunningIn<'_> {
        let session = session.map(str::to_string);
        if let (Some(session), Ok(mut busy)) = (&session, self.busy.lock()) {
            busy.insert(session.clone());
        }
        RunningIn {
            busy: &self.busy,
            session,
        }
    }

    fn is_busy(&self, session: &str) -> bool {
        self.busy
            .lock()
            .map(|busy| busy.contains(session))
            .unwrap_or(false)
    }

    /// The mode the CLI actually runs in.
    ///
    /// This used to collapse every configured mode except `Plan` down to
    /// `default`, because `acceptEdits` and `bypassPermissions` both approve
    /// *before* the permission callback is consulted and would have silently
    /// defeated the approval card. The coercion made the setting a lie: a user
    /// who asked for `accept_edits` got manual approval anyway.
    ///
    /// It is no longer needed. CLI 2.1.220 ships `auto`, a classifier that
    /// approves ordinary work and still routes everything it is unsure about to
    /// the callback, so the card survives without overriding the user. Each
    /// configured mode now means what it says, and the legacy `default` value
    /// maps onto `auto` because that is the mode it was standing in for.
    fn effective_permission_mode(&self) -> ClaudeCodePermissionMode {
        match self.permission_mode {
            ClaudeCodePermissionMode::Default => ClaudeCodePermissionMode::Auto,
            mode => mode,
        }
    }

    /// The mode a turn runs in: the chat's approval mode when the turn has an
    /// approval host, so Manual, Plan and Bypass in the composer mean the same
    /// for Claude Code as for Zest's own tools. A hostless turn keeps the
    /// configured `permission_mode`.
    fn permission_mode_for(&self, req: &TurnRequest) -> ClaudeCodePermissionMode {
        match req.approval_mode() {
            Some(ApprovalMode::Manual) => ClaudeCodePermissionMode::Manual,
            Some(ApprovalMode::AcceptEdits) => ClaudeCodePermissionMode::AcceptEdits,
            Some(ApprovalMode::Plan) => ClaudeCodePermissionMode::Plan,
            Some(ApprovalMode::Auto) => ClaudeCodePermissionMode::Auto,
            Some(ApprovalMode::Bypass) => ClaudeCodePermissionMode::BypassPermissions,
            None => self.effective_permission_mode(),
        }
    }

    /// The tools Claude Code may reach, plus whatever the user vetoed.
    fn tool_scope(&self) -> ToolScope {
        ToolScope::new(ZEST_TOOL_SCOPE.iter().copied()).with_deny(self.disallowed_tools.clone())
    }

    /// Claude Code keeps its own conversation, so instructions and transcript
    /// travel once and `--resume` carries them afterwards.
    fn capabilities() -> CompositionCapabilities {
        CompositionCapabilities::SESSION_OWNING
    }

    /// The session to continue, when the stored one still describes this turn.
    ///
    /// A session holds a model as well as a history: resuming one under a
    /// different model would silently answer from a conversation the new model
    /// never had. The check is made here, before the process starts, so there
    /// is no failed `--resume` to recover from.
    fn resumable_session<'a>(&self, req: &'a TurnRequest) -> Option<&'a str> {
        match req.provider_session.as_ref()? {
            ProviderSessionRef::ClaudeCode { session_id, model }
            | ProviderSessionRef::ClaudeCodeFork { session_id, model }
                if model == &req.model =>
            {
                Some(session_id.as_str())
            }
            _ => None,
        }
    }

    fn args(&self, req: &TurnRequest, scope: &ToolScope, resume: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "--print".into(),
            "--verbose".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--include-partial-messages".into(),
            // Bidirectional stream-json plus `stdio` is what routes the
            // CLI's permission prompts to us instead of letting it decide
            // locally. Without the flag it silently denies whatever it
            // cannot auto-approve.
            "--input-format".into(),
            "stream-json".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
            "--permission-mode".into(),
            self.permission_mode_for(req).cli_value().into(),
            "--model".into(),
            "{model}".into(),
            // The prompt is a stdin JSON user message. `--input-format
            // stream-json` waits for that line and ignores a leftover argv
            // prompt, which left the child idle until the turn timed out.
        ];

        if !req.allow_tool_use {
            args.extend([
                "--tools".into(),
                String::new(),
                "--strict-mcp-config".into(),
                "--disable-slash-commands".into(),
            ]);
        } else if !scope.allow.is_empty() {
            args.push("--tools".into());
            args.push(scope.allow.join(","));
        }
        if !scope.deny.is_empty() {
            args.push("--disallowedTools".into());
            args.push(scope.deny.join(","));
        }

        // `Task` is in scope, so subagents run. Without this their text never
        // reaches the stream and the tool row sits silent for however long the
        // subagent takes.
        if scope.allow.iter().any(|tool| tool == "Task") {
            args.push("--forward-subagent-text".into());
        }

        // Older Haiku models reject effort rather than ignoring it.
        if let Some(effort) = req.effort.as_deref().filter(|effort| !effort.is_empty()) {
            if supports_effort(&req.model) {
                args.push("--effort".into());
                args.push(effort.to_string());
            }
        }

        if let Some(session_id) = resume {
            args.push("--resume".into());
            args.push(session_id.to_string());
            if matches!(
                req.provider_session,
                Some(ProviderSessionRef::ClaudeCodeFork { .. })
            ) {
                args.push("--fork-session".into());
            }
        }

        args
    }

    fn config_for(&self, model: &str, args: Vec<String>) -> ExternalAgentConfig {
        ExternalAgentConfig {
            mode: ExternalAgentMode::Headless,
            command: self.command.clone(),
            args,
            allow_mcp: self.allow_mcp,
            model: Some(model.to_string()),
            workspace: ExternalWorkspace::Current,
            timeout_secs: self.timeout_secs,
            idle_timeout_secs: None,
        }
    }
}

/// Claude Code's catalogue, with efforts where the CLI accepts them.
///
/// The provider used to declare [`EffortPolicy::Unsupported`], which was true
/// when it was written and is not now: CLI 2.1.220 takes `--effort` with the
/// same five levels Zest already calls standard. Explicit Haiku 5.5 supports
/// them too; legacy Haiku ids and the deployment-dependent alias do not.
pub(crate) fn effort_catalogue(default_model: &str, models: &[String]) -> Vec<ModelSpec> {
    let mut catalogue = catalogue(
        default_model,
        models,
        BUILTIN_MODELS,
        EffortPolicy::Standard(&[]),
    );
    for model in &mut catalogue {
        if !supports_effort(&model.id) {
            model.efforts.clear();
        }
    }
    claude_aliases::label(catalogue)
}

#[async_trait]
impl Provider for ClaudeCodeProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn models(&self) -> Vec<ModelSpec> {
        // Relabelled on every read: an alias resolves during the first turn
        // that uses it, after this catalogue was built.
        mark_cli_requirements(
            claude_aliases::label(self.models.clone()),
            claude_cli_version::installed(&self.command),
        )
    }

    fn successor_model(&self, model: &str) -> Option<String> {
        let successor = claude_aliases::successor(model)?;
        self.models
            .iter()
            .any(|spec| spec.id == successor)
            .then(|| successor.to_string())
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

    /// Start the Claude Code process the chat's next message will use, so the
    /// CLI loads and resumes the session while the user types.
    async fn warm_up(&self, next: &TurnRequest) -> Result<()> {
        // A side chat's first message forks its parent's session when it is
        // sent; there is nothing to resume ahead of it.
        if matches!(
            next.provider_session,
            Some(ProviderSessionRef::ClaudeCodeFork { .. })
        ) {
            return Ok(());
        }
        let resume = self.resumable_session(next);
        if resume.is_some_and(|session| self.is_busy(session)) {
            return Ok(());
        }
        let profile = AgentProfile::parent(self.tool_scope());
        let args = self.args(next, &profile.tools, resume);
        let settings = settings_key(&next.model, &args);
        if self.has_kept(&settings, resume) {
            return Ok(());
        }
        let config = self.config_for(&next.model, args);
        let process = start_headless_session(&self.root, &config).await?;
        self.keep(KeptClaude {
            process,
            settings,
            session: resume.map(str::to_string),
        });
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

        let resume = self.resumable_session(req);
        match self.run_turn(req, resume, on_event).await {
            // The CLI no longer has the session Zest saved (deleted, expired,
            // or made on another machine). It answers `--resume` with an error
            // before the model runs, so start a fresh session with the
            // transcript instead of failing every later turn the same way.
            Err(error) if resume.is_some() && is_missing_session(&error) => {
                on_event(StreamEvent::ProviderActivity {
                    id: "claude-session",
                    title: "Started a new Claude Code session: the saved one was not found",
                    status: "restarted",
                });
                self.run_turn(req, None, on_event).await
            }
            other => other,
        }
    }
}

impl ClaudeCodeProvider {
    /// One CLI run, resuming `resume` when it is set.
    async fn run_turn(
        &self,
        req: &TurnRequest,
        resume: Option<&str>,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        let profile = AgentProfile::parent(self.tool_scope());
        let scope = &profile.tools;
        let system = req.system.as_ref().map(SystemPrompt::text);
        let composed = compose(
            &TurnSpec {
                profile: &profile,
                system: system.as_deref(),
                messages: &req.messages,
                model: &req.model,
                effort: req.effort.as_deref(),
                resumed: resume.is_some(),
                policy_override: None,
            },
            &Self::capabilities(),
        );
        if diagnostics_enabled() {
            for entry in &composed.trace {
                eprintln!(
                    "[claude_code] composition {}={} ({})",
                    entry.step, entry.value, entry.reason
                );
            }
        }

        let prompt = composed.prompt;
        let args = self.args(req, scope, resume);
        let settings = settings_key(&req.model, &args);
        let config = self.config_for(&req.model, args);
        // A side chat's first turn forks its parent's session. The parent's
        // process would answer in the parent instead.
        let forking = matches!(
            req.provider_session,
            Some(ProviderSessionRef::ClaudeCodeFork { .. })
        );
        let mut normalizer =
            ClaudeNormalizer::new(self.root.clone()).requesting_tools(&scope.allow);
        if let Some(session_id) = resume.filter(|_| {
            !matches!(
                req.provider_session,
                Some(ProviderSessionRef::ClaudeCodeFork { .. })
            )
        }) {
            normalizer = normalizer.expecting_session(session_id);
        }
        let mut streamed_text = false;

        // Everything the turn wants to show the user goes through one channel.
        // The permission responder needs to render an approval card *and* the
        // stream needs to render text, and both cannot hold `on_event` at once —
        // so neither does. The loop below is the only thing that touches it.
        // Claude's own classifier approves some writes before Zest is asked, so a
        // secret file it writes is checked after the turn (any mode but Bypass).
        let secrets = if req.interaction.is_some()
            && req.allow_tool_use
            && req.approval_mode() != Some(ApprovalMode::Bypass)
        {
            crate::secret_guard::snapshot(&self.root).await
        } else {
            None
        };
        let approved = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = unbounded_channel::<TurnEvent>();
        let mut responder = ClaudePermissions {
            host: req.interaction.clone(),
            root: self.root.clone(),
            cards: tx.clone(),
            approved: approved.clone(),
        };
        let stream_tx = tx.clone();
        let mut on_external_event = move |event: ExternalAgentEvent| {
            let turn_event = match event {
                ExternalAgentEvent::TextDelta(text) => Some(TurnEvent::Text(text)),
                ExternalAgentEvent::Thinking(text) => Some(TurnEvent::Thinking(text)),
                ExternalAgentEvent::ToolCall { id, title, status } => {
                    Some(TurnEvent::Activity { id, title, status })
                }
                _ => None,
            };
            if let Some(turn_event) = turn_event {
                let _ = stream_tx.send(turn_event);
            }
        };
        // Dropped so the channel closes when the runner and responder are done.
        drop(tx);

        let _running = self.running_in(resume.filter(|_| !forking));
        let kept = (!forking)
            .then(|| self.take_kept(&settings, resume))
            .flatten();
        let mut process = match kept {
            Some(process) => process,
            None => start_headless_session(&self.root, &config).await?,
        };
        let outcome = {
            let runner = run_headless_turn_on(
                &mut process,
                &config,
                &prompt,
                req.cancel.as_ref(),
                &mut on_external_event,
                Some(&mut responder),
                Some(&mut normalizer),
            );
            tokio::pin!(runner);
            loop {
                tokio::select! {
                    biased;
                    Some(turn_event) = rx.recv() => {
                        emit(turn_event, on_event, &mut streamed_text);
                    }
                    result = &mut runner => {
                        // Drain whatever the final lines queued before settling.
                        while let Ok(turn_event) = rx.try_recv() {
                            emit(turn_event, on_event, &mut streamed_text);
                        }
                        break result;
                    }
                }
            }
        };

        // The report is the only place a schema change shows up. Take it on
        // every ending, because a stream that lost a record it needed is a more
        // likely explanation for a failure than for a success.
        report_stream_health(&normalizer, &outcome);
        if let Some(secrets) = secrets {
            let finished = outcome.is_ok()
                && !req
                    .cancel
                    .as_ref()
                    .is_some_and(|cancel| cancel.is_cancelled());
            let approved = approved
                .lock()
                .map(|paths| paths.clone())
                .unwrap_or_default();
            crate::secret_guard::settle(
                &secrets,
                finished,
                "Claude Code",
                "Write",
                &approved,
                req.interaction.clone(),
                on_event,
            )
            .await;
        }
        let run = outcome?;

        // What an alias ran as is known from `system:init`, whatever became of
        // the turn after it.
        if claude_aliases::is_alias(&req.model) {
            if let Some(model) = normalizer.model() {
                claude_aliases::record(&req.model, model);
            }
        }

        if req
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(HarnessError::Cancelled);
        }

        ensure_finished_stream(&normalizer)?;

        // Resuming into a conversation the CLI substituted would answer from a
        // history nobody asked for, so the session is not carried forward.
        if matches!(
            req.provider_session,
            Some(ProviderSessionRef::ClaudeCodeFork { .. })
        ) && resume.is_some()
            && normalizer.session_id() == resume
        {
            return Err(HarnessError::Other(
                "Claude Code did not create a separate side session.".into(),
            ));
        }
        let session = match normalizer.session_mismatch() {
            Some(_) => None,
            None => normalizer
                .session_id()
                .map(|session_id| ProviderSessionRef::ClaudeCode {
                    session_id: session_id.to_string(),
                    model: req.model.clone(),
                }),
        };

        let answer = run.text();
        if answer.trim().is_empty() {
            // Tag these so the desktop shows Claude's words. `Other` is
            // treated as internal and becomes "Try again."
            if let Some(error) = run.errors().first() {
                return Err(HarnessError::from_provider_stream("claude_code", *error));
            }
            return Err(HarnessError::from_provider_stream(
                "claude_code",
                "Claude Code returned no answer.",
            ));
        }

        // Claude's partial events have already reached the UI. The completed
        // answer is still retained for history, but emitting it here would
        // duplicate every streamed character in the transcript.
        if !streamed_text && !run.has_streamed_text() {
            on_event(StreamEvent::Text(&answer));
        }

        let reported = run.usage();
        let usage_available = reported.as_ref().is_some_and(|usage| usage.has_tokens());
        let usage = reported
            .as_ref()
            .map(|usage| Usage {
                input_tokens: bounded_u32(usage.input_tokens),
                output_tokens: bounded_u32(usage.output_tokens),
                cache_creation_input_tokens: bounded_u32(usage.cached_write_tokens),
                cache_read_input_tokens: bounded_u32(usage.cached_read_tokens),
            })
            .unwrap_or_default();

        // Only a turn that ended cleanly leaves a process worth keeping: it
        // holds the session the chat resumes next.
        if let Some(ProviderSessionRef::ClaudeCode { session_id, .. }) = &session {
            self.keep(KeptClaude {
                process,
                settings,
                session: Some(session_id.clone()),
            });
        }

        Ok(Completion {
            content: vec![json!({"type": "text", "text": answer})],
            stop_reason: Some("end_turn".into()),
            usage,
            usage_available,
            limits: run.limits(),
            served_model: None,
            provider_session: session,
        })
    }
}

/// Whether the CLI refused `--resume` because it has no such session.
/// Claude Code 2.1.302 says "No conversation found with session ID: <id>" in
/// the error `result` and on stderr, and exits 1.
fn is_missing_session(error: &HarnessError) -> bool {
    error
        .to_string()
        .contains("No conversation found with session ID")
}

fn ensure_finished_stream(normalizer: &ClaudeNormalizer) -> Result<()> {
    if !normalizer.has_finish() {
        return Err(HarnessError::from_provider_stream(
            "claude_code",
            "Claude Code stopped before finishing this turn.",
        ));
    }
    if let Some(error) = normalizer.result_error() {
        return Err(HarnessError::from_provider_stream("claude_code", error));
    }
    Ok(())
}

/// Opt-in diagnostics, matching the ACP timing switch: no prompts, no output
/// text, no workspace paths.
fn diagnostics_enabled() -> bool {
    std::env::var_os("ZEST_CLAUDE_CODE_DIAGNOSTICS").is_some_and(|value| !value.is_empty())
}

/// Report what the stream looked like, when it did not look like the contract.
///
/// Always on rather than behind the diagnostics switch: silent schema drift is
/// exactly the failure this cannot afford to hide, and the message names record
/// kinds only.
fn report_stream_health(
    normalizer: &ClaudeNormalizer,
    outcome: &Result<crate::tools::external_agent::ExternalAgentRun>,
) {
    let run_outcome = match outcome {
        Ok(_) => RunOutcome::Success,
        Err(HarnessError::Cancelled) => RunOutcome::Abort,
        Err(_) => RunOutcome::Error,
    };
    if let Some(message) = normalizer.report(run_outcome).describe() {
        eprintln!("[claude_code] {message}");
    }
    if !normalizer.dropped_tools().is_empty() {
        eprintln!(
            "[claude_code] the CLI did not recognise these tools: {}",
            normalizer.dropped_tools().join(", ")
        );
    }
    if let Some(session_id) = normalizer.session_mismatch() {
        eprintln!(
            "[claude_code] the CLI answered from session {session_id}, which is not the one \
             requested; the session was not carried forward"
        );
    }
}

/// A turn running in a session, which a warm-up leaves alone.
struct RunningIn<'a> {
    busy: &'a Mutex<HashSet<String>>,
    session: Option<String>,
}

impl Drop for RunningIn<'_> {
    fn drop(&mut self) {
        if let (Some(session), Ok(mut busy)) = (&self.session, self.busy.lock()) {
            busy.remove(session);
        }
    }
}

fn bounded_u32(value: Option<u64>) -> u32 {
    value.unwrap_or_default().min(u64::from(u32::MAX)) as u32
}

/// Anything the turn wants rendered, funnelled through one channel so that
/// exactly one place borrows the event sink.
enum TurnEvent {
    Text(String),
    Thinking(String),
    Activity {
        id: String,
        title: String,
        status: String,
    },
    Approval {
        approval_id: String,
        tool_name: String,
        risk: ToolRisk,
        path: String,
        summary: String,
        diff: String,
    },
    /// Close the Zest tool row after a decision. Without this the card stays
    /// `awaiting_approval`, sits at the head of the queue, and the next Allow
    /// hits a waiter that is already gone ("approval expired").
    ApprovalSettled {
        approval_id: String,
        tool_name: String,
        summary: String,
        allowed: bool,
    },
}

fn emit(
    event: TurnEvent,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    streamed_text: &mut bool,
) {
    match event {
        TurnEvent::Text(text) => {
            *streamed_text = true;
            on_event(StreamEvent::Text(&text));
        }
        TurnEvent::Thinking(text) => on_event(StreamEvent::Thinking(&text)),
        TurnEvent::Activity { id, title, status } => on_event(StreamEvent::ProviderActivity {
            id: &id,
            title: &title,
            status: &status,
        }),
        TurnEvent::Approval {
            approval_id,
            tool_name,
            risk,
            path,
            summary,
            diff,
        } => on_event(StreamEvent::ApprovalNeeded {
            approval_id: approval_id.clone(),
            tool_name,
            tool_call_id: approval_id,
            risk,
            path,
            summary,
            diff,
        }),
        TurnEvent::ApprovalSettled {
            approval_id,
            tool_name,
            summary,
            allowed,
        } => on_event(StreamEvent::ToolCallResult {
            name: &tool_name,
            id: &approval_id,
            summary: &summary,
            is_error: !allowed,
            path: None,
            diff: None,
            metadata: None,
        }),
    }
}

/// Turns the CLI's permission requests into zest approval cards.
struct ClaudePermissions {
    host: Option<std::sync::Arc<dyn super::ProviderInteractionHost>>,
    root: PathBuf,
    cards: UnboundedSender<TurnEvent>,
    /// Files the user allowed on a card this turn, so the secret guard does not
    /// ask about the same write again when the turn ends.
    approved: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ControlResponder for ClaudePermissions {
    fn prelude(&self, prompt: &str) -> Vec<Value> {
        vec![stream_json_user_message(prompt)]
    }

    fn interrupt(&mut self) -> Option<Value> {
        Some(interrupt_request(&new_id("zest-interrupt")))
    }

    /// After a Stop nobody is asked: a tool request is denied with a reason
    /// the model can read, and a late `initialize` is still acknowledged.
    fn answer_unattended(&mut self, message: &Value) -> Option<Value> {
        if let Some(request_id) = initialize_request_id(message) {
            return Some(initialize_response(request_id));
        }
        let request = ToolPermissionRequest::parse(message)?;
        Some(control_response(
            &request.request_id,
            false,
            "The user stopped the turn.",
        ))
    }

    async fn respond(&mut self, message: &Value) -> Option<Value> {
        if let Some(request_id) = initialize_request_id(message) {
            return Some(initialize_response(request_id));
        }
        let Some(request) = ToolPermissionRequest::parse(message) else {
            return unhandled_request_response(message);
        };
        let surface = surface_for(&request.tool_name);
        let approval_id = new_id("claude-approval");
        let summary = summarize(&request);
        let (path, diff) = match surface {
            Surface::FileChange => render_diff(&self.root, &request),
            Surface::Command(_) => (String::new(), String::new()),
        };
        let risk = risk_for(&request);
        let target = grant_target(&request, &path, &summary);
        let policy = self.host.as_ref().and_then(|host| host.approval_policy());

        // The CLI asks about every tool, including ordinary reads. Native Zest
        // tools do not. Consult the session policy before drawing a card so
        // Auto and "Allow for session" are not no-ops that re-ask on the next
        // slightly different path.
        let auto_eligible = request.tool_name == "Bash"
            && request
                .input
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(auto_eligible_for_external_provider);
        match preview_permission(
            policy.as_ref(),
            &request.tool_name,
            &target,
            risk,
            auto_eligible,
        ) {
            PolicyOutcome::Allow => {
                return Some(control_response(&request.request_id, true, ""));
            }
            PolicyOutcome::Block(reason) => {
                return Some(control_response(&request.request_id, false, &reason));
            }
            PolicyOutcome::Ask => {}
        }

        prepare_approval(self.host.as_ref(), &approval_id, surface).await;
        let _ = self.cards.send(TurnEvent::Approval {
            approval_id: approval_id.clone(),
            tool_name: request.tool_name.clone(),
            risk,
            path: path.clone(),
            summary: summary.clone(),
            diff: diff.clone(),
        });

        let decision = decide(
            self.host.as_ref(),
            &approval_id,
            surface,
            path.clone(),
            summary.clone(),
            diff,
        )
        .await;
        if decision == ApprovalDecision::AllowSession && risk != ToolRisk::Sensitive {
            if let Some(policy) = &policy {
                if let Ok(mut guard) = policy.lock() {
                    remember_session_grant(&mut guard, surface, &request.tool_name, &target);
                }
            }
        }
        let allowed = matches!(
            decision,
            ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession
        );
        if allowed && matches!(surface, Surface::FileChange) && !path.is_empty() {
            if let Ok(mut approved) = self.approved.lock() {
                approved.push(path);
            }
        }
        let _ = self.cards.send(TurnEvent::ApprovalSettled {
            approval_id,
            tool_name: request.tool_name.clone(),
            summary,
            allowed,
        });
        Some(control_response(
            &request.request_id,
            allowed,
            "the user did not approve this tool call",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::types::Message;

    /// The CLI waits for an answer to every control request. A subtype Zest
    /// does not handle used to get none, and the turn sat until the silence
    /// limit.
    #[tokio::test]
    async fn a_control_request_zest_does_not_handle_gets_an_error_answer() {
        let (cards, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut responder = ClaudePermissions {
            host: None,
            root: PathBuf::from("."),
            cards,
            approved: Arc::new(Mutex::new(Vec::new())),
        };
        let reply = responder
            .respond(&json!({
                "type": "control_request",
                "request_id": "req-7",
                "request": {"subtype": "hook_callback", "callback_id": "hook_0", "input": {}},
            }))
            .await
            .expect("every control request is answered");
        assert_eq!(
            reply,
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": "req-7",
                    "error": "Zest does not handle the `hook_callback` control request.",
                },
            })
        );

        // Transcript lines are not requests and pass through to the reader.
        let assistant = json!({"type": "assistant", "message": {"content": []}});
        assert_eq!(responder.respond(&assistant).await, None);
    }

    /// The reported failure: Stop killed Claude Code mid-turn, so it never
    /// closed the turn in its saved session.
    #[tokio::test]
    async fn a_stop_interrupts_claude_code_and_lets_it_close() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("closed");
        let config = crate::config::ExternalAgentConfig {
            mode: crate::config::ExternalAgentMode::Headless,
            command: crate::tools::external_agent::fixture_binary()
                .to_string_lossy()
                .into_owned(),
            args: vec![
                "claude_interrupt".into(),
                marker.to_string_lossy().into_owned(),
            ],
            allow_mcp: false,
            model: None,
            workspace: crate::config::ExternalWorkspace::Current,
            timeout_secs: 30,
            idle_timeout_secs: None,
        };
        let (cards, _rx) = unbounded_channel();
        let mut responder = ClaudePermissions {
            host: None,
            root: temp.path().to_path_buf(),
            cards,
            approved: Arc::new(Mutex::new(Vec::new())),
        };
        let cancel = crate::cancel::CancelToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            stopper.cancel();
        });
        let mut sink = |_event| {};
        let error = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mut process = start_headless_session(temp.path(), &config).await?;
            run_headless_turn_on(
                &mut process,
                &config,
                "long task",
                Some(&cancel),
                &mut sink,
                Some(&mut responder),
                None,
            )
            .await
        })
        .await
        .expect("a stop does not hang")
        .expect_err("a stopped turn is not a completed one");

        assert!(
            matches!(error, crate::error::HarnessError::Cancelled),
            "{error:?}"
        );
        assert!(
            marker.exists(),
            "Claude Code got the interrupt, its last request was denied, and it exited on stdin EOF"
        );
    }

    fn provider(permission_mode: ClaudeCodePermissionMode) -> ClaudeCodeProvider {
        ClaudeCodeProvider::new(
            "claude",
            ".",
            "claude",
            None,
            Vec::new(),
            false,
            permission_mode,
            Vec::new(),
            900,
        )
        .unwrap()
    }

    fn request(model: &str) -> TurnRequest {
        TurnRequest {
            model: model.into(),
            system: Some("Follow the project rules.".into()),
            messages: vec![
                Message::user_text("Inspect the loader."),
                Message::assistant(vec![json!({"type": "text", "text": "I will inspect it."})]),
                Message::user_text("Now implement the fix."),
            ],
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 100,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        }
    }

    fn args(provider: &ClaudeCodeProvider, req: &TurnRequest) -> String {
        let scope = provider.tool_scope();
        let resume = provider.resumable_session(req);
        provider.args(req, &scope, resume).join(" ")
    }

    fn prompt(provider: &ClaudeCodeProvider, req: &TurnRequest, resumed: bool) -> String {
        let system = req.system.as_ref().map(SystemPrompt::text);
        let profile = AgentProfile::parent(provider.tool_scope());
        compose(
            &TurnSpec {
                profile: &profile,
                system: system.as_deref(),
                messages: &req.messages,
                model: &req.model,
                effort: req.effort.as_deref(),
                resumed,
                policy_override: None,
            },
            &ClaudeCodeProvider::capabilities(),
        )
        .prompt
    }

    #[test]
    fn the_builtin_catalogue_is_explicit_models_only() {
        let provider = provider(ClaudeCodePermissionMode::AcceptEdits);
        let ids: Vec<String> = provider
            .models()
            .into_iter()
            .map(|model| model.id)
            .collect();

        assert_eq!(provider.default_model(), "claude-sonnet-5-5");
        assert_eq!(
            ids,
            [
                "claude-opus-5-5",
                "claude-fable-5-2",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-mythos-5-2",
                "claude-fable-5-1",
            ]
        );
        assert!(provider.owns_agent_loop());
    }

    /// An alias is no longer offered, but one the config names still is, and
    /// a remembered one finds the explicit model of its family.
    #[test]
    fn a_configured_alias_is_kept_and_a_dropped_one_has_a_successor() {
        let configured = ClaudeCodeProvider::new(
            "claude",
            ".",
            "claude",
            Some("opus".into()),
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            900,
        )
        .unwrap();
        assert!(configured.models().iter().any(|model| model.id == "opus"));
        assert!(configured.validate_selection("opus", "high").is_ok());

        let builtin = provider(ClaudeCodePermissionMode::Auto);
        assert!(builtin.validate_selection("opus", "high").is_err());
        assert_eq!(
            builtin.successor_model("opus").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            builtin.successor_model("haiku").as_deref(),
            Some("claude-haiku-5-5")
        );
        assert_eq!(builtin.successor_model("gpt-6-sol"), None);
    }

    #[test]
    fn config_requests_live_claude_stream_events() {
        let provider = provider(ClaudeCodePermissionMode::AcceptEdits);
        let interactive = args(&provider, &request("sonnet"));

        assert!(interactive.contains("--include-partial-messages"));
        // The flag that routes permission prompts to us. Without it the CLI
        // decides locally and denies whatever it cannot auto-approve.
        assert!(
            interactive.contains("--permission-prompt-tool stdio"),
            "{interactive}"
        );
        assert!(
            interactive.contains("--input-format stream-json"),
            "{interactive}"
        );
        assert!(
            !interactive.contains("{prompt}"),
            "stream-json input carries the prompt on stdin, not argv: {interactive}"
        );
    }

    #[test]
    fn a_nonempty_partial_stream_requires_a_result_record() {
        let normalizer = ClaudeNormalizer::new(".");
        assert!(ensure_finished_stream(&normalizer).is_err());
    }

    #[test]
    fn a_result_error_is_not_hidden_by_partial_text() {
        let mut normalizer = ClaudeNormalizer::new(".");
        normalizer.normalize(&serde_json::json!({
            "type": "result",
            "is_error": true,
            "result": "provider failed"
        }));
        assert!(ensure_finished_stream(&normalizer).is_err());
    }

    /// The provider used to collapse every mode except `plan` onto `default`,
    /// because `acceptEdits` approved before the callback was consulted. That
    /// override made the setting a lie: asking for `accept_edits` still got
    /// manual approval. `auto` refers what it is unsure about back to the
    /// callback, so each mode can now mean what it says.
    #[test]
    fn a_configured_permission_mode_reaches_the_cli() {
        for (configured, expected) in [
            (ClaudeCodePermissionMode::Auto, "auto"),
            (ClaudeCodePermissionMode::Manual, "manual"),
            (ClaudeCodePermissionMode::AcceptEdits, "acceptEdits"),
            (ClaudeCodePermissionMode::Plan, "plan"),
            (
                ClaudeCodePermissionMode::BypassPermissions,
                "bypassPermissions",
            ),
        ] {
            let provider = provider(configured);
            let interactive = args(&provider, &request("sonnet"));
            assert!(
                interactive.contains(&format!("--permission-mode {expected}")),
                "{configured:?}: {interactive}"
            );
        }
    }

    struct ModeHost(Arc<Mutex<crate::tools::approval::ApprovalPolicy>>);

    #[async_trait]
    impl super::super::ProviderInteractionHost for ModeHost {
        fn approval_policy(&self) -> Option<Arc<Mutex<crate::tools::approval::ApprovalPolicy>>> {
            Some(self.0.clone())
        }
    }

    /// The chat's approval mode, not the configured one, decides a turn that has
    /// an approval host. Before, a chat in Manual or Plan still ran Claude Code in
    /// `auto`, whose classifier approves ordinary edits before Zest is asked.
    #[test]
    fn the_chat_mode_decides_the_permission_mode_of_a_hosted_turn() {
        let auto = provider(ClaudeCodePermissionMode::Auto);
        for (mode, expected) in [
            (ApprovalMode::Manual, "manual"),
            (ApprovalMode::AcceptEdits, "acceptEdits"),
            (ApprovalMode::Plan, "plan"),
            (ApprovalMode::Auto, "auto"),
            (ApprovalMode::Bypass, "bypassPermissions"),
        ] {
            let mut req = request("sonnet");
            req.interaction = Some(Arc::new(ModeHost(Arc::new(Mutex::new(
                crate::tools::approval::ApprovalPolicy::new(mode),
            )))));
            let interactive = args(&auto, &req);
            assert!(
                interactive.contains(&format!("--permission-mode {expected}")),
                "{mode:?}: {interactive}"
            );
        }
        // A hostless turn keeps the configured mode.
        let plan = provider(ClaudeCodePermissionMode::Plan);
        assert!(args(&plan, &request("sonnet")).contains("--permission-mode plan"));
    }

    /// `default` is not among the CLI's documented choices. It is still taken
    /// today, but it stands for what `auto` now names, so nothing passes it on.
    #[test]
    fn the_legacy_default_mode_resolves_to_auto() {
        let provider = provider(ClaudeCodePermissionMode::Default);
        assert_eq!(
            provider.effective_permission_mode(),
            ClaudeCodePermissionMode::Auto
        );
        assert!(args(&provider, &request("sonnet")).contains("--permission-mode auto"));
    }

    /// The scope boundary. `--allowedTools` means "run without asking" and must
    /// never appear: it would route straight around the approval card.
    #[test]
    fn the_tool_scope_narrows_the_cli_without_auto_approving() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let interactive = args(&provider, &request("sonnet"));

        assert!(interactive.contains("--tools "), "{interactive}");
        assert!(
            !interactive.contains("--allowedTools"),
            "an allow-list bypasses the approval card: {interactive}"
        );
        for inside in ["Read", "Write", "Edit", "Bash", "PowerShell", "Task"] {
            assert!(
                ZEST_TOOL_SCOPE.contains(&inside),
                "{inside} should be in scope"
            );
        }
        for outside in [
            "CronCreate",
            "ScheduleWakeup",
            "RemoteTrigger",
            "PushNotification",
            "SendMessage",
            "DesignSync",
            "ReportFindings",
            "EnterWorktree",
            "ExitWorktree",
            "Workflow",
        ] {
            assert!(
                !ZEST_TOOL_SCOPE.contains(&outside),
                "{outside} acts outside the turn and should be out of scope"
            );
        }
    }

    /// `--tools` drops names it does not recognise in silence, so a wrong entry
    /// narrows the agent with nothing to show for it. Anygent's list carries
    /// `LS` and `TodoWrite`, which CLI 2.1.220 does not ship, and `Agent`, which
    /// is the name of the *call* in the stream rather than a name `--tools`
    /// accepts. The scope has to use `Task`, which is what `--tools` takes.
    #[test]
    fn the_scope_uses_the_names_the_tools_flag_accepts() {
        for wrong in ["LS", "TodoWrite", "Agent"] {
            assert!(
                !ZEST_TOOL_SCOPE.contains(&wrong),
                "`--tools` does not accept {wrong} and would drop it in silence"
            );
        }
        assert!(ZEST_TOOL_SCOPE.contains(&"Task"));
    }

    #[test]
    fn a_configured_deny_list_is_layered_on_the_scope() {
        let provider = ClaudeCodeProvider::new(
            "claude",
            ".",
            "claude",
            None,
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            vec!["Bash".to_string()],
            900,
        )
        .unwrap();

        let interactive = args(&provider, &request("sonnet"));
        assert!(
            interactive.contains("--disallowedTools Bash"),
            "{interactive}"
        );
        assert!(interactive.contains("--tools "), "{interactive}");
    }

    /// `Task` is in scope, so subagents run. Without this flag their text never
    /// reaches the stream and the tool row sits silent for as long as they take.
    #[test]
    fn subagent_output_is_forwarded_because_task_is_in_scope() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        assert!(args(&provider, &request("sonnet")).contains("--forward-subagent-text"));
    }

    #[test]
    fn effort_reaches_the_cli_except_on_the_model_that_rejects_it() {
        let provider = provider(ClaudeCodePermissionMode::Auto);

        let mut sonnet = request("sonnet");
        sonnet.effort = Some("xhigh".into());
        assert!(args(&provider, &sonnet).contains("--effort xhigh"));

        let mut haiku = request("haiku");
        haiku.effort = Some("xhigh".into());
        assert!(!args(&provider, &haiku).contains("--effort"));

        let mut current = request("claude-haiku-5-5");
        current.effort = Some("xhigh".into());
        assert!(args(&provider, &current).contains("--effort xhigh"));

        let mut legacy = request("claude-haiku-4-5-20251001");
        legacy.effort = Some("xhigh".into());
        assert!(!args(&provider, &legacy).contains("--effort"));
    }

    /// The picker must not offer a control the model rejects.
    #[test]
    fn the_catalogue_offers_effort_only_where_the_cli_takes_it() {
        // Aliases are no longer built in, but a config can still list them.
        let configured: Vec<String> = ["sonnet", "opus", "haiku"]
            .into_iter()
            .chain(BUILTIN_MODELS.iter().copied())
            .map(str::to_string)
            .collect();
        let catalogue = effort_catalogue(DEFAULT_CLAUDE_CODE_MODEL, &configured);
        let efforts = |id: &str| {
            catalogue
                .iter()
                .find(|model| model.id == id)
                .map(|model| model.efforts.clone())
                .expect(id)
        };

        assert!(efforts("sonnet").contains(&"xhigh".to_string()));
        assert!(efforts("opus").contains(&"low".to_string()));
        assert!(efforts("haiku").is_empty());
        assert_eq!(
            efforts("claude-haiku-5-5"),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            efforts("claude-sonnet-5-5"),
            ["low", "medium", "high", "xhigh", "max"]
        );
    }

    fn needs(catalogue: &[ModelSpec], id: &str) -> Option<String> {
        catalogue
            .iter()
            .find(|model| model.id == id)
            .expect(id)
            .needs_cli
            .as_ref()
            .map(|needs| needs.minimum.clone())
    }

    /// The picker says which models the installed CLI is too old for before a
    /// turn is spent finding out.
    #[test]
    fn an_old_cli_marks_the_models_it_cannot_run() {
        let configured: Vec<String> = ["opus", "fable"]
            .into_iter()
            .chain(BUILTIN_MODELS.iter().copied())
            .map(str::to_string)
            .collect();
        let catalogue = mark_cli_requirements(
            effort_catalogue(DEFAULT_CLAUDE_CODE_MODEL, &configured),
            Some(CliVersion::new(2, 1, 220)),
        );

        assert_eq!(
            needs(&catalogue, "claude-opus-5-5").as_deref(),
            Some("2.1.280")
        );
        assert_eq!(
            needs(&catalogue, "claude-fable-5-1").as_deref(),
            Some("2.1.251")
        );
        assert_eq!(needs(&catalogue, "claude-sonnet-5-5"), None);
        assert_eq!(needs(&catalogue, "claude-haiku-5-5"), None);
        // An alias runs whatever this CLI resolves it to, so it has no minimum.
        assert_eq!(needs(&catalogue, "opus"), None);
        assert_eq!(needs(&catalogue, "fable"), None);

        let opus = catalogue
            .iter()
            .find(|model| model.id == "claude-opus-5-5")
            .and_then(|model| model.needs_cli.clone())
            .unwrap();
        assert_eq!(
            opus,
            CliRequirement {
                cli: "Claude Code".into(),
                minimum: "2.1.280".into(),
                installed: "2.1.220".into(),
                update: "claude update".into(),
            }
        );
    }

    #[test]
    fn a_new_enough_or_unknown_cli_marks_nothing() {
        let builtin = || effort_catalogue(DEFAULT_CLAUDE_CODE_MODEL, &[]);

        let between = mark_cli_requirements(builtin(), Some(CliVersion::new(2, 1, 251)));
        assert_eq!(needs(&between, "claude-fable-5-1"), None);
        assert_eq!(
            needs(&between, "claude-opus-5-5").as_deref(),
            Some("2.1.280")
        );

        for installed in [
            Some(CliVersion::new(2, 1, 280)),
            Some(CliVersion::new(3, 0, 0)),
            None,
        ] {
            let catalogue = mark_cli_requirements(builtin(), installed);
            assert!(
                catalogue.iter().all(|model| model.needs_cli.is_none()),
                "{installed:?}"
            );
        }

        // A stale mark from an older reading is cleared, not kept.
        let marked = mark_cli_requirements(builtin(), Some(CliVersion::new(2, 1, 220)));
        let cleared = mark_cli_requirements(marked, Some(CliVersion::new(2, 1, 300)));
        assert!(cleared.iter().all(|model| model.needs_cli.is_none()));
    }

    /// Both ways a catalogue leaves core, the live provider and the config-only
    /// picker descriptor, carry the mark for the CLI the config names.
    #[test]
    fn the_provider_and_the_picker_share_passive_version_metadata() {
        let command = "zest-test-claude-2-1-220";
        claude_cli_version::seed(command, Some(CliVersion::new(2, 1, 220)));

        let provider = ClaudeCodeProvider::new(
            "claude",
            ".",
            command,
            None,
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            900,
        )
        .unwrap();
        let live = provider.models();
        assert_eq!(needs(&live, "claude-opus-5-5").as_deref(), Some("2.1.280"));
        assert_eq!(needs(&live, "claude-sonnet-5-5"), None);
        // Marked, not removed: the check could be wrong, so it stays selectable.
        assert!(provider
            .validate_selection("claude-opus-5-5", "high")
            .is_ok());

        let config = crate::config::Config::parse(&format!(
            "[providers.house]\nkind = \"claude_code\"\ncommand = \"{command}\"\n"
        ))
        .unwrap();
        let picker = super::super::descriptor_from_config("house", &config.providers["house"]);
        assert_eq!(picker.models, live);
    }

    #[test]
    fn a_fresh_turn_carries_the_whole_conversation() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let req = request("sonnet");

        assert!(provider.resumable_session(&req).is_none());
        assert!(!args(&provider, &req).contains("--resume"));

        let opening = prompt(&provider, &req, false);
        assert!(opening.contains("Follow the project rules."));
        assert!(opening.contains("Inspect the loader."));
        assert!(opening.contains("Now implement the fix."));
    }

    #[test]
    fn a_stored_session_is_resumed_instead_of_replayed() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let mut req = request("sonnet");
        req.provider_session = Some(ProviderSessionRef::ClaudeCode {
            session_id: "session-a".into(),
            model: "sonnet".into(),
        });

        assert_eq!(provider.resumable_session(&req), Some("session-a"));
        assert!(args(&provider, &req).contains("--resume session-a"));
        // The whole point: the operating context and the transcript were
        // delivered when the session opened and are not sent again.
        assert_eq!(prompt(&provider, &req, true), "Now implement the fix.");
    }

    #[test]
    fn btw_forks_the_parent_and_disables_cli_tools() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let mut req = request("claude-sonnet-4-6");
        req.allow_tool_use = false;
        req.provider_session = Some(ProviderSessionRef::ClaudeCodeFork {
            session_id: "parent".into(),
            model: req.model.clone(),
        });
        let argv = provider.args(
            &req,
            &provider.tool_scope(),
            provider.resumable_session(&req),
        );
        assert!(argv.windows(2).any(|a| a == ["--resume", "parent"]));
        assert!(argv.contains(&"--fork-session".into()));
        assert!(argv.windows(2).any(|a| a == ["--tools", ""]));
        assert!(argv.contains(&"--strict-mcp-config".into()));
        req.provider_session = Some(ProviderSessionRef::ClaudeCode {
            session_id: "child".into(),
            model: req.model.clone(),
        });
        assert!(!args(&provider, &req).contains("--fork-session"));
    }

    /// A session holds the model that produced it. Resuming one under another
    /// model would answer from a conversation that model never had, and the CLI
    /// would do it without complaining.
    #[test]
    fn a_session_from_another_model_is_not_resumed() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let mut req = request("opus");
        req.provider_session = Some(ProviderSessionRef::ClaudeCode {
            session_id: "session-a".into(),
            model: "sonnet".into(),
        });

        assert_eq!(provider.resumable_session(&req), None);
        assert!(!args(&provider, &req).contains("--resume"));
    }

    #[test]
    fn another_providers_session_is_never_resumed_here() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let mut req = request("sonnet");
        req.provider_session = Some(ProviderSessionRef::CodexAppServer {
            thread_id: "session-a".into(),
        });

        assert_eq!(provider.resumable_session(&req), None);
    }

    /// The old prompt told Claude not to delegate. Subagents are now inside the
    /// tool scope, so that instruction would forbid work the scope allows.
    #[test]
    fn the_prompt_no_longer_forbids_subagents() {
        let provider = provider(ClaudeCodePermissionMode::Auto);
        let opening = prompt(&provider, &request("sonnet"), false);

        assert!(!opening.contains("Do not delegate"), "{opening}");
    }

    /// Explicitly opt-in: consumes the signed-in Claude Code subscription.
    ///
    /// Two turns, so the thing this pass is actually about gets exercised: the
    /// first opens a session and the second has to resume it and send only the
    /// new message. Everything below the CLI boundary is covered by the unit
    /// tests; this is the part where the CLI has to agree.
    #[tokio::test]
    #[ignore = "live Claude Code turn; requires `claude auth login`"]
    async fn live_claude_code_session_survives_a_second_turn() {
        let root = std::env::var("ZEST_LIVE_ROOT").unwrap_or_else(|_| ".".into());
        let provider = ClaudeCodeProvider::new(
            "claude",
            root,
            "claude",
            Some("haiku".into()),
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            120,
        )
        .unwrap();

        let mut messages = vec![Message::user_text(
            "Reply with exactly the word ALPHA and nothing else.",
        )];
        let mut session = None;

        for (turn, expected) in [(1, "ALPHA"), (2, "BETA")] {
            let req = TurnRequest {
                model: "haiku".into(),
                system: Some("You are being driven by an automated test.".into()),
                messages: messages.clone(),
                tools: Vec::new(),
                allow_tool_use: false,
                max_tokens: 256,
                effort: None,
                thinking: false,
                provider_session: session.clone(),
                interaction: None,
                cancel: None,
            };

            let mut text = String::new();
            let completion = tokio::time::timeout(
                std::time::Duration::from_secs(180),
                provider.stream_turn(&req, &mut |event| {
                    if let StreamEvent::Text(chunk) = event {
                        text.push_str(chunk);
                    }
                }),
            )
            .await
            .expect("turn exceeded 180 seconds")
            .expect("live Claude Code turn failed");

            let answer = completion.content[0]["text"].as_str().unwrap_or_default();
            println!("turn {turn}: session={session:?} answer={answer:?}");
            assert!(
                answer.contains(expected),
                "turn {turn} should say {expected}: {answer}"
            );

            let next = completion.provider_session.clone();
            assert!(
                matches!(next, Some(ProviderSessionRef::ClaudeCode { .. })),
                "turn {turn} must carry a session forward: {next:?}"
            );
            if turn == 1 {
                messages.push(Message::assistant(vec![
                    json!({"type": "text", "text": answer}),
                ]));
                messages.push(Message::user_text(
                    "Now reply with exactly the word BETA and nothing else.",
                ));
            } else {
                assert_eq!(
                    session, next,
                    "the second turn must resume the first turn's session"
                );
            }
            session = next;
        }
    }

    /// Explicitly opt-in: consumes the signed-in Claude Code subscription.
    ///
    /// Stop asks the CLI to interrupt the turn rather than killing it, so its
    /// saved session is closed properly and the next turn can resume it. A
    /// session the CLI could not close would fail on `--resume`, or come back
    /// as a fresh session without the first turn.
    #[tokio::test]
    #[ignore = "live Claude Code turn; requires `claude auth login`"]
    async fn live_claude_code_stop_leaves_a_session_the_next_turn_resumes() {
        let root = std::env::var("ZEST_LIVE_ROOT").unwrap_or_else(|_| ".".into());
        let provider = ClaudeCodeProvider::new(
            "claude",
            root,
            "claude",
            Some("haiku".into()),
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            120,
        )
        .unwrap();
        let request =
            |messages: Vec<Message>,
             session: Option<ProviderSessionRef>,
             cancel: Option<crate::cancel::CancelToken>| TurnRequest {
                model: "haiku".into(),
                system: Some("You are being driven by an automated test.".into()),
                messages,
                tools: Vec::new(),
                allow_tool_use: false,
                max_tokens: 1024,
                effort: None,
                thinking: false,
                provider_session: session,
                interaction: None,
                cancel,
            };
        let first_question =
            Message::user_text("Remember the code word PELICAN. Reply with exactly the word OK.");
        let first = provider
            .stream_turn(
                &request(vec![first_question.clone()], None, None),
                &mut |_| {},
            )
            .await
            .expect("the first turn runs");
        let session = first.provider_session.clone();
        assert!(
            matches!(session, Some(ProviderSessionRef::ClaudeCode { .. })),
            "{session:?}"
        );
        let mut messages = vec![
            first_question,
            Message::assistant(first.content.clone()),
            Message::user_text("Count from 1 to 400, one number per line, with no other text."),
        ];

        let cancel = crate::cancel::CancelToken::new();
        let stopped_at = std::time::Instant::now();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            provider.stream_turn(
                &request(messages.clone(), session.clone(), Some(cancel.clone())),
                &mut |event| {
                    if let StreamEvent::Text(_) = event {
                        cancel.cancel();
                    }
                },
            ),
        )
        .await
        .expect("a stop does not hang")
        .expect_err("a stopped turn is not a completed one");
        assert!(
            matches!(error, crate::error::HarnessError::Cancelled),
            "{error:?}"
        );
        println!("stop took {:?}", stopped_at.elapsed());

        messages.push(Message::user_text(
            "Stop counting. What was the code word? Reply with the code word only.",
        ));
        let mut rows = Vec::new();
        let next = provider
            .stream_turn(&request(messages, session.clone(), None), &mut |event| {
                if let StreamEvent::ProviderActivity { title, status, .. } = event {
                    rows.push(format!("{status}: {title}"));
                }
            })
            .await
            .expect("the turn after a stop runs");
        let answer = next.content[0]["text"].as_str().unwrap_or_default();
        println!(
            "after stop: session={:?} answer={answer:?} rows={rows:?}",
            next.provider_session
        );
        assert!(answer.contains("PELICAN"), "{answer}");
        assert_eq!(
            next.provider_session, session,
            "the turn after a stop must resume the same session, not start a new one"
        );
    }

    /// A provider whose CLI is the fixture kept open between turns, in a
    /// project of its own. `marker` is what `zest-claude-turns` says.
    fn kept_provider(marker: &str) -> (tempfile::TempDir, ClaudeCodeProvider) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("zest-claude-turns"), marker).unwrap();
        let provider = ClaudeCodeProvider::new(
            "claude",
            temp.path(),
            crate::tools::external_agent::fixture_binary().to_string_lossy(),
            None,
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            60,
        )
        .unwrap();
        (temp, provider)
    }

    fn chat_message(text: &str, session: Option<&str>) -> TurnRequest {
        TurnRequest {
            model: "claude-fixture".into(),
            system: None,
            messages: vec![Message::user_text(text)],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: session.map(|session_id| ProviderSessionRef::ClaudeCode {
                session_id: session_id.into(),
                model: "claude-fixture".into(),
            }),
            interaction: None,
            cancel: None,
        }
    }

    /// The reply and the session it was given in.
    async fn reply_to(provider: &ClaudeCodeProvider, req: &TurnRequest) -> (String, String) {
        let completion = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            provider.stream_turn(req, &mut |_| {}),
        )
        .await
        .expect("the turn does not hang")
        .expect("the turn completes");
        let Some(ProviderSessionRef::ClaudeCode { session_id, .. }) = completion.provider_session
        else {
            panic!(
                "the turn names its session: {:?}",
                completion.provider_session
            );
        };
        let text = completion.content[0]["text"].as_str().unwrap().to_string();
        (text, session_id)
    }

    /// The arguments of every Claude Code process the fixture started, oldest first.
    fn started(temp: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(temp.path().join("zest-claude-spawns.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn kept_sessions(provider: &ClaudeCodeProvider) -> Vec<Option<String>> {
        provider
            .kept
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.session.clone())
            .collect()
    }

    /// The reported cost: every message started Claude Code again and had it
    /// load the session, about 1.5 s before the model saw the prompt.
    #[tokio::test]
    async fn a_chats_next_message_goes_to_the_process_that_answered_the_last() {
        let (temp, provider) = kept_provider("");
        let (first, session) = reply_to(&provider, &chat_message("hello", None)).await;
        let (second, _) = reply_to(&provider, &chat_message("again", Some(&session))).await;

        let process = first.strip_prefix("turn 1 on ").expect("a first turn");
        assert_eq!(second, format!("turn 2 on {process}"));
        assert_eq!(started(&temp).len(), 1, "{:?}", started(&temp));
    }

    #[tokio::test]
    async fn a_new_chats_first_message_uses_the_process_the_warm_up_started() {
        let (temp, provider) = kept_provider("");
        let next = chat_message("hello", None);
        provider.warm_up(&next).await.unwrap();
        assert_eq!(kept_sessions(&provider), vec![None]);
        let (reply, _) = reply_to(&provider, &next).await;

        assert_eq!(started(&temp).len(), 1, "{:?}", started(&temp));
        assert!(reply.starts_with("turn 1 on "), "{reply}");
    }

    #[tokio::test]
    async fn a_reopened_chats_session_is_resumed_before_its_next_message() {
        let (temp, provider) = kept_provider("");
        let next = chat_message("again", Some("saved-1"));
        provider.warm_up(&next).await.unwrap();
        assert_eq!(kept_sessions(&provider), vec![Some("saved-1".to_string())]);
        let (reply, session) = reply_to(&provider, &next).await;

        let processes = started(&temp);
        assert_eq!(processes.len(), 1, "{processes:?}");
        assert!(processes[0].contains("--resume saved-1"), "{processes:?}");
        assert_eq!(session, "saved-1");
        assert!(reply.starts_with("turn 1 on "), "{reply}");
    }

    /// Model, effort, approval mode and tools are fixed when Claude Code
    /// starts, so a message with other settings needs a process of its own,
    /// and the one it replaces is stopped.
    #[tokio::test]
    async fn a_message_with_other_settings_resumes_the_session_in_a_new_process() {
        let (temp, provider) = kept_provider("");
        let (_, session) = reply_to(&provider, &chat_message("hello", None)).await;
        let mut with_tools = chat_message("again", Some(&session));
        with_tools.allow_tool_use = true;
        let (reply, _) = reply_to(&provider, &with_tools).await;

        let processes = started(&temp);
        assert_eq!(processes.len(), 2, "{processes:?}");
        assert!(
            processes[1].contains(&format!("--resume {session}")),
            "{processes:?}"
        );
        assert!(reply.starts_with("turn 1 on "), "{reply}");
        assert_eq!(kept_sessions(&provider), vec![Some(session)]);
    }

    /// A side chat's first message forks the parent's session. The parent's
    /// process would have answered in the parent.
    #[tokio::test]
    async fn a_side_chat_never_borrows_its_parents_process() {
        let (temp, provider) = kept_provider("");
        let (_, parent) = reply_to(&provider, &chat_message("hello", None)).await;
        let mut side = chat_message("aside", None);
        side.provider_session = Some(ProviderSessionRef::ClaudeCodeFork {
            session_id: parent.clone(),
            model: "claude-fixture".into(),
        });
        let (_, forked) = reply_to(&provider, &side).await;

        let processes = started(&temp);
        assert_eq!(processes.len(), 2, "{processes:?}");
        assert!(processes[1].contains("--fork-session"), "{processes:?}");
        assert_ne!(forked, parent);
    }

    #[tokio::test]
    async fn a_process_that_exited_is_replaced_by_a_new_one() {
        let (temp, provider) = kept_provider("exit_after=1");
        let (_, session) = reply_to(&provider, &chat_message("hello", None)).await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while provider.has_kept(
            &settings_key(
                "claude-fixture",
                &provider.args(
                    &chat_message("again", Some(&session)),
                    &AgentProfile::parent(provider.tool_scope()).tools,
                    Some(&session),
                ),
            ),
            Some(&session),
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the fixture exits after its turn"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let (reply, _) = reply_to(&provider, &chat_message("again", Some(&session))).await;

        assert_eq!(started(&temp).len(), 2, "{:?}", started(&temp));
        assert!(reply.starts_with("turn 1 on "), "{reply}");
    }

    #[tokio::test]
    async fn a_warm_up_during_a_turn_in_that_session_starts_nothing() {
        let (_temp, provider) = kept_provider("");
        let _turn = provider.running_in(Some("saved-1"));
        provider
            .warm_up(&chat_message("", Some("saved-1")))
            .await
            .unwrap();

        assert!(kept_sessions(&provider).is_empty());
    }

    #[tokio::test]
    async fn a_project_keeps_at_most_three_processes_and_stops_the_oldest() {
        let (_temp, provider) = kept_provider("");
        for session in ["a", "b", "c", "d"] {
            provider
                .warm_up(&chat_message("", Some(session)))
                .await
                .unwrap();
        }

        assert_eq!(
            kept_sessions(&provider),
            vec![Some("b".into()), Some("c".into()), Some("d".into())]
        );
    }

    /// The reported failure: once the CLI lost the saved session (deleted,
    /// expired, another machine), every turn failed on `--resume` with
    /// "No conversation found with session ID" until the user started a
    /// new chat.
    #[tokio::test]
    async fn a_missing_session_starts_a_fresh_one_with_the_transcript() {
        fresh_session_after_a_missing_one("new question".into()).await;
    }

    /// The CLI refuses `--resume` and exits without reading its prompt, so
    /// writing the prompt can fail with a broken pipe. On CI that happened now
    /// and then; a prompt larger than a pipe holds makes it happen every time.
    /// The CLI's own answer must still decide the turn.
    #[tokio::test]
    async fn a_missing_session_is_recognised_when_the_cli_exits_before_reading_the_prompt() {
        // A resumed run sends only the newest message.
        let question = format!("new question {}", "x".repeat(1 << 20));
        fresh_session_after_a_missing_one(question).await;
    }

    async fn fresh_session_after_a_missing_one(question: String) {
        let temp = tempfile::tempdir().unwrap();
        let provider = ClaudeCodeProvider::new(
            "claude",
            temp.path(),
            crate::tools::external_agent::fixture_binary().to_string_lossy(),
            None,
            Vec::new(),
            false,
            ClaudeCodePermissionMode::Auto,
            Vec::new(),
            60,
        )
        .unwrap();
        let req = TurnRequest {
            model: "claude-fixture".into(),
            system: None,
            messages: vec![
                Message::user_text("earlier question"),
                Message::assistant(vec![json!({"type": "text", "text": "earlier answer"})]),
                Message::user_text(question),
            ],
            tools: Vec::new(),
            allow_tool_use: false,
            max_tokens: 64,
            effort: None,
            thinking: false,
            provider_session: Some(ProviderSessionRef::ClaudeCode {
                session_id: "gone-1".into(),
                model: "claude-fixture".into(),
            }),
            interaction: None,
            cancel: None,
        };
        let mut rows = Vec::new();
        let completion = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            provider.stream_turn(&req, &mut |event| {
                if let StreamEvent::ProviderActivity { title, status, .. } = event {
                    rows.push(format!("{status}: {title}"));
                }
            }),
        )
        .await
        .expect("the fallback does not hang")
        .expect("a missing session is not a failed turn");

        assert_eq!(completion.content[0]["text"], "fresh answer");
        assert_eq!(
            completion.provider_session,
            Some(ProviderSessionRef::ClaudeCode {
                session_id: "fresh-1".into(),
                model: "claude-fixture".into(),
            })
        );
        assert!(
            rows.contains(
                &"restarted: Started a new Claude Code session: the saved one was not found"
                    .to_string()
            ),
            "{rows:?}"
        );
    }
}
