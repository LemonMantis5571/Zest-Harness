//! The agent loop.
//!
//! Request the model, execute whatever tools it asks for, feed the results back,
//! repeat until it stops asking. Everything interesting about a harness lives
//! either side of this file — the provider layer above it, the tool layer and the
//! permission model below — but this is the spine.
//!
//! The loop is provider-agnostic. It describes the turn it wants and lets the
//! provider decide how to express that on the wire.
//!
//! Provider-facing history is staged while a turn runs and committed when it
//! ends. A finished turn commits everything. A failed or cancelled turn commits
//! the user message and every completed provider round and tool result, closes
//! any unanswered tool call, and ends with an interruption note, so the model
//! knows what it already did (tools may have changed files). Wire history never
//! holds a half-built assistant message. UI transcript is the front-end's job.
//!
//! Sensitive tool results are redacted when committed to durable wire history
//! while the live in-memory turn still sees the real body for the model.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::anthropic::types::{tool_result, tool_uses, Message, Usage};
use crate::cancel::{wait_cancel, CancelToken};
use crate::error::{HarnessError, Result};
use crate::inbox::InputInbox;
use crate::provider::{
    Completion, Provider, ProviderInteractionHost, ProviderSessionRef, StreamEvent, SystemPrompt,
    TurnRequest,
};
use crate::thread::{new_id, ThreadInput, ThreadInputTarget};
use crate::tools::approval::{
    ApprovalDecision, ApprovalMode, ApprovalPolicy, ApprovalRequest, Approver, DenyApprover,
    PolicyOutcome, ToolRisk,
};
use crate::tools::consult_advisor::ConsultAdvisor;
use crate::tools::prepared::PreparedToolCall;
use crate::tools::question::{parse_question_input, DenyQuestioner, Questioner, ASK_USER_TOOL};
use crate::tools::ToolRegistry;
use crate::usage::{Ledger, RequestSourceEstimates, TaskRequestUsage};

/// Provider rounds one turn may take before the model is asked to wrap up
/// without tools, unless a front-end configures another limit.
pub const DEFAULT_MAX_STEPS: u32 = 200;

/// Consecutive identical tool calls that make the agent ask whether the model
/// is stuck.
pub const REPEATED_CALL_LIMIT: u32 = 3;

/// Rounds in a row the agent asks the model to continue a response that was
/// empty or cut off before the turn gives up.
const MAX_CONTINUATIONS: u32 = 3;

/// Autonomous `/goal` evaluation follow-up rounds allowed inside one user turn.
const MAX_GOAL_CONTINUATIONS: u32 = 4;

fn is_prose_only_path(path: Option<&str>) -> bool {
    let Some(path) = path else {
        return false;
    };
    let parts: Vec<&str> = path
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    !parts.is_empty()
        && parts.into_iter().all(|part| {
            let lower = part.to_ascii_lowercase();
            matches!(
                std::path::Path::new(&lower)
                    .extension()
                    .and_then(|ext| ext.to_str()),
                Some("md" | "markdown" | "txt" | "rst" | "adoc")
            )
        })
}

fn assistant_text_from_blocks(blocks: &[serde_json::Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn pre_finish_harness_note(
    needs_verification: bool,
    pending_todos: &[crate::tools::todo::TodoItem],
) -> Option<String> {
    if !needs_verification && pending_todos.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if needs_verification {
        parts.push(
            "You modified code or configuration files in this turn without running a build, \
             typecheck, or test command via `bash`. Run the relevant verification check now \
             (or state explicitly why verification cannot run)."
                .to_string(),
        );
    }
    if !pending_todos.is_empty() {
        let items = pending_todos
            .iter()
            .map(|item| format!("`{}` ({})", item.content, item.id))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "Unfinished items remain in `todo_write`: {items}. Complete them and update \
             `todo_write` to `completed`, or explain why they are blocked."
        ));
    }
    Some(format!("[Zest harness check: {}]", parts.join(" ")))
}

fn goal_continuation_note(criteria: &str) -> String {
    format!(
        "[Zest goal check: The active goal is not marked complete yet (\"{criteria}\"). \
         Continue. Include `{}` when every requirement is met, or `{}` if you are blocked \
         on user input.]",
        crate::commands::GOAL_MET_MARKER,
        crate::commands::GOAL_BLOCKED_MARKER
    )
}

/// What the model is told after a response that did not finish, by stop
/// reason; `None` is an empty response.
fn continuation_note(reason: Option<&str>) -> String {
    match reason {
        None => "[Zest: your last response was empty. Continue with the task, or give \
                 your final answer.]"
            .into(),
        Some("max_tokens") => "[Zest: your last response hit the output token limit and \
                               was cut off. Continue from where it stopped, in smaller \
                               pieces: split a large file or edit into several smaller \
                               tool calls.]"
            .into(),
        Some(crate::provider::STREAM_INTERRUPTED) => "[Zest: your last response was cut off \
                                                      by a connection problem. Continue \
                                                      exactly where it stopped, without \
                                                      repeating what you already wrote.]"
            .into(),
        Some(other) => format!(
            "[Zest: your last response stopped unexpectedly (stop reason `{other}`). \
             Continue the task from where it stopped.]"
        ),
    }
}

/// The error for a turn whose responses kept stopping short.
fn stopped_after_continuations(reason: &str) -> HarnessError {
    HarnessError::StoppedEarly(match reason {
        "max_tokens" => format!(
            "hit max_tokens {MAX_CONTINUATIONS} times in a row — raise Agent::max_tokens \
             or lower effort"
        ),
        crate::provider::STREAM_INTERRUPTED => {
            "the provider kept cutting the response off".to_string()
        }
        other => format!("stopped with `{other}` {MAX_CONTINUATIONS} times in a row"),
    })
}

const REDACTED_SENSITIVE_RESULT: &str =
    "[redacted: sensitive tool result omitted from persisted history]";

fn runtime_input_text(input: &ThreadInput) -> String {
    let prefix = match input.target {
        ThreadInputTarget::Steer => "Steering instruction",
        ThreadInputTarget::Inject => "Runtime context update",
        ThreadInputTarget::Followup => "Followup",
    };
    let attachments = input
        .attachments
        .iter()
        .map(|attachment| format!("Attached: {} ({})", attachment.name, attachment.detail))
        .collect::<Vec<_>>();
    let body = if attachments.is_empty() {
        input.text.clone()
    } else if input.text.trim().is_empty() {
        attachments.join("\n")
    } else {
        format!("{}\n\n{}", input.text, attachments.join("\n"))
    };
    format!("{prefix}:\n{body}")
}

/// What one compaction actually did.
///
/// Pruning and summarizing are not two flavours of one result: one keeps the
/// conversation and shortens it, the other replaces it with a paraphrase. A
/// caller that cannot tell them apart cannot tell the user the truth about what
/// happened to their history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionOutcome {
    /// Over-long tool results were shortened and that was enough. No model call
    /// was made and the conversation is still the conversation.
    Pruned {
        results_pruned: usize,
        tokens_saved_estimate: u64,
    },
    /// The history was replaced by a model-written checkpoint.
    Summarized { summary: String },
}

/// Usage accumulated by every provider round in one user turn. This remains
/// separate from `last_usage`, which intentionally describes only the final
/// round for the context meter.
#[derive(Debug, Clone, Default)]
pub struct TurnUsageSummary {
    pub rounds: u32,
    pub usage: Usage,
    pub usage_available: bool,
}

impl TurnUsageSummary {
    fn record(&mut self, usage: &Usage, available: bool) {
        self.rounds = self.rounds.saturating_add(1);
        self.usage_available |= available;
        if available {
            self.usage.input_tokens = self.usage.input_tokens.saturating_add(usage.input_tokens);
            self.usage.output_tokens = self.usage.output_tokens.saturating_add(usage.output_tokens);
            self.usage.cache_creation_input_tokens = self
                .usage
                .cache_creation_input_tokens
                .saturating_add(usage.cache_creation_input_tokens);
            self.usage.cache_read_input_tokens = self
                .usage
                .cache_read_input_tokens
                .saturating_add(usage.cache_read_input_tokens);
        }
    }
}

pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    /// Shared so delegated sub-agents on other providers bill into the same book.
    ledger: Option<Arc<Mutex<Ledger>>>,
    /// How this agent's own tasks are labelled in the usage trace: `turn`, or
    /// `worker`/`reviewer` for a native delegated run.
    usage_task_kind: &'static str,
    /// Delegation job a native worker or reviewer runs for. Matched against the
    /// initiating turn's tool record; it is not a task id.
    usage_task_correlation_id: Option<String>,
    /// Set for the duration of one user or maintenance task.
    active_usage_task_id: Option<String>,
    next_run_id: Option<String>,
    active_run_id: Option<String>,
    /// Gate for write/exec tools. Defaults to deny-all when unset.
    approver: Arc<dyn Approver>,
    /// Mode + session grants, consulted before the approver is ever called.
    /// Shared so a front-end can flip the mode mid-session.
    policy: Arc<Mutex<ApprovalPolicy>>,
    /// Front-end hook for the provider-independent `ask_user` tool.
    questioner: Arc<dyn Questioner>,
    pub model: String,
    /// Budgets reasoning *and* text together on providers that think. Streaming
    /// means there is no HTTP timeout pressure, so this is a ceiling rather than
    /// a target.
    pub max_tokens: u32,
    /// A request, not a command — providers that have no notion of effort ignore it.
    pub effort: String,
    /// Provider rounds one turn may take. When it is reached the model gets
    /// one more round, without tools, to summarize where it stopped. `0`
    /// means no limit.
    pub max_steps: u32,
    pub system: Option<SystemPrompt>,
    pub messages: Vec<Message>,
    /// Provider-native continuation state. The desktop copies this to the
    /// durable thread only after a successful terminal turn.
    pub provider_session: Option<ProviderSessionRef>,
    pub provider_interaction: Option<Arc<dyn ProviderInteractionHost>>,
    /// Last completed turn's usage (input fills the context window estimate).
    pub last_usage: Option<Usage>,
    /// Every provider round completed for the current user turn, retained even
    /// if cancellation later discards the staged wire history.
    pub turn_usage: Option<TurnUsageSummary>,
    /// Tool-use ids whose results must be redacted when persisting wire history.
    sensitive_tool_ids: Vec<String>,
    /// The same advisor registered as `consult_advisor`, kept here so Zest can
    /// also consult it on its own (`docs/plans/advisor.md`, step 2).
    advisor: Option<Arc<ConsultAdvisor>>,
    /// Session checklist shared with the `todo_write` tool, checked before ending
    /// a turn while a `/goal` is active, and preserved across context compaction.
    todo_store: Option<crate::tools::todo::TodoStore>,
    /// Optional `/goal` acceptance criteria for autonomous multi-round completion.
    goal: Option<String>,
    /// Set when the most recent turn emitted `[GOAL_MET]` under an active goal.
    goal_satisfied: bool,
}

impl Agent {
    pub fn new(provider: Arc<dyn Provider>, tools: ToolRegistry) -> Self {
        let model = provider.default_model().to_string();
        Self {
            provider,
            tools,
            ledger: None,
            usage_task_kind: "turn",
            usage_task_correlation_id: None,
            active_usage_task_id: None,
            next_run_id: None,
            active_run_id: None,
            approver: Arc::new(DenyApprover),
            policy: Arc::new(Mutex::new(ApprovalPolicy::default())),
            questioner: Arc::new(DenyQuestioner),
            model,
            max_tokens: 32_000,
            effort: "high".to_string(),
            max_steps: DEFAULT_MAX_STEPS,
            system: None,
            messages: Vec::new(),
            provider_session: None,
            provider_interaction: None,
            last_usage: None,
            turn_usage: None,
            sensitive_tool_ids: Vec::new(),
            advisor: None,
            todo_store: None,
            goal: None,
            goal_satisfied: false,
        }
    }

    /// Share the checklist store registered on `todo_write` so Zest can guard
    /// premature completion and preserve unfinished items across compaction.
    pub fn with_todo_store(mut self, store: crate::tools::todo::TodoStore) -> Self {
        self.todo_store = Some(store);
        self
    }

    /// Configure an active `/goal` criteria string for autonomous continuation.
    pub fn with_goal(mut self, goal: Option<String>) -> Self {
        self.goal = goal.map(|g| g.trim().to_string()).filter(|g| !g.is_empty());
        self
    }

    /// True when the last completed turn satisfied its active `/goal`.
    pub fn goal_satisfied(&self) -> bool {
        self.goal_satisfied
    }

    /// Let Zest consult this advisor on its own. Register the same instance as
    /// a tool so both paths share one per-request budget.
    pub fn with_advisor(mut self, advisor: Arc<ConsultAdvisor>) -> Self {
        self.advisor = Some(advisor);
        self
    }

    /// Accepts a bare string for the common case where the whole prompt is
    /// stable, or a [`SystemPrompt`] when part of it describes the environment
    /// and must sit outside the cache breakpoint.
    pub fn with_system(mut self, system: impl Into<SystemPrompt>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// The system prompt as the model reads it, both halves in order.
    pub fn system_text(&self) -> String {
        self.system
            .as_ref()
            .map(SystemPrompt::text)
            .unwrap_or_default()
    }

    pub fn with_ledger(mut self, ledger: Arc<Mutex<Ledger>>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Associate the next submission with its host's non-secret lifecycle ID.
    /// Consumed once; a later submission receives a fresh identity.
    pub fn set_next_run_id(&mut self, run_id: impl Into<String>) {
        // A dropped send future can leave its active fields behind. This
        // exclusive borrow means no send is live; do not snapshot its old ID
        // into a side question while the new submission is preparing.
        self.active_usage_task_id = None;
        self.active_run_id = None;
        self.next_run_id = Some(run_id.into());
    }

    /// Label this agent's task traces, e.g. `worker` for delegation job
    /// `job-1`.
    pub fn with_usage_task_label(
        mut self,
        kind: &'static str,
        correlation_id: Option<String>,
    ) -> Self {
        self.usage_task_kind = kind;
        self.usage_task_correlation_id = correlation_id;
        self
    }

    /// Restore prior turns so the model sees conversation history after reopen.
    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self
    }

    pub fn with_provider_session(mut self, session: Option<ProviderSessionRef>) -> Self {
        self.provider_session = session;
        self
    }

    pub fn with_provider_interaction(
        mut self,
        interaction: Arc<dyn ProviderInteractionHost>,
    ) -> Self {
        self.provider_interaction = Some(interaction);
        self
    }

    pub fn provider_session(&self) -> Option<ProviderSessionRef> {
        self.provider_session.clone()
    }

    pub fn clear_provider_session(&mut self) {
        self.provider_session = None;
    }

    /// Hook for desktop (or a CLI prompt) to allow/deny gated tools.
    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = approver;
        self
    }

    /// Share the permission policy so a front-end can change mode mid-session.
    pub fn with_policy(mut self, policy: Arc<Mutex<ApprovalPolicy>>) -> Self {
        self.policy = policy;
        self
    }

    /// Hook for desktop or another interactive front-end to answer
    /// provider-neutral `ask_user` calls.
    pub fn with_questioner(mut self, questioner: Arc<dyn Questioner>) -> Self {
        self.questioner = questioner;
        self
    }

    pub fn policy(&self) -> Arc<Mutex<ApprovalPolicy>> {
        self.policy.clone()
    }

    pub fn clear_messages(&mut self) {
        self.messages.clear();
        self.sensitive_tool_ids.clear();
        self.provider_session = None;
    }

    /// Which provider this agent spends against. Keyed on by the usage ledger.
    pub fn provider_id(&self) -> &str {
        self.provider.id()
    }

    /// Shared provider handle for auxiliary display-only operations such as
    /// reading-diff generation. These operations never mutate agent history.
    pub fn provider(&self) -> Arc<dyn Provider> {
        self.provider.clone()
    }

    /// Freeze the completed context without changing the live agent, its
    /// usage meter, or its provider cursor. The side chat has no local tools.
    pub fn side_conversation(&self) -> crate::btw::SideConversation {
        self.side_conversation_with_messages(self.messages.clone(), &[])
    }

    /// Build a side conversation from a caller-supplied wire snapshot.
    ///
    /// The desktop uses this while a turn is still running: `self.messages`
    /// is only committed when the turn reaches a terminal state, but a side question should be able to see the user prompt and
    /// completed provider rounds that existed when it was opened.
    pub fn side_conversation_with_messages(
        &self,
        messages: Vec<Message>,
        extra_sensitive_ids: &[String],
    ) -> crate::btw::SideConversation {
        let mut sensitive_ids = self.sensitive_tool_ids.clone();
        sensitive_ids.extend(extra_sensitive_ids.iter().cloned());
        crate::btw::SideConversation::new(
            self.provider
                .side_conversation_provider()
                .unwrap_or_else(|| self.provider.clone()),
            self.ledger.clone(),
            self.active_usage_task_id.clone(),
            self.active_run_id
                .clone()
                .or_else(|| self.next_run_id.clone()),
            TurnRequest {
                model: self.model.clone(),
                system: self.system.clone(),
                messages: redact_sensitive_staged(messages, &sensitive_ids),
                tools: self.tools_for_model(),
                allow_tool_use: false,
                max_tokens: self.max_tokens,
                effort: self.effort_for_model(),
                thinking: true,
                provider_session: self
                    .provider_session
                    .as_ref()
                    .and_then(ProviderSessionRef::for_side_conversation),
                interaction: None,
                cancel: None,
            },
        )
    }

    pub fn turn_usage(&self) -> Option<TurnUsageSummary> {
        self.turn_usage.clone()
    }

    /// Lets the provider get ready for this chat's next turn before it is sent, so the turn
    /// does not wait for it: the Codex app-server starts and opens the chat's thread. The
    /// request is the one the turn will send, without its messages.
    pub async fn warm_up(&self) -> Result<()> {
        let next = TurnRequest {
            model: self.model.clone(),
            system: self.system.clone(),
            messages: Vec::new(),
            tools: self.tools_for_model(),
            allow_tool_use: true,
            max_tokens: self.max_tokens,
            effort: self.effort_for_model(),
            thinking: true,
            provider_session: self.provider_session.clone(),
            interaction: self.provider_interaction.clone(),
            cancel: None,
        };
        self.provider.warm_up(&next).await
    }

    /// Registered tool names (stable order). Used to assert worker-tool wiring.
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.names()
    }

    /// Project-relative directory holding oversized tool results, when this
    /// front-end supplied a conversation to keep them under.
    pub fn spill_dir(&self) -> Option<&str> {
        self.tools.spill_dir()
    }

    /// Validate a model/effort pair against this agent's provider catalogue.
    pub fn validate_options(&self, model: &str, effort: &str) -> std::result::Result<(), String> {
        self.provider.validate_selection(model, effort)
    }

    /// Provider catalogue for pickers.
    pub fn descriptor(&self) -> crate::provider::ProviderDescriptor {
        self.provider.descriptor()
    }

    /// Context window for the session model.
    ///
    /// The provider catalogue is authoritative where it states a capacity; the
    /// static table only keeps the number honest when nothing was configured. A
    /// method rather than a front-end helper so the chat chrome and compaction
    /// resolve the same window — a disagreement here would mean the meter and
    /// the compaction decision measure against different ceilings.
    pub fn context_window(&self) -> u64 {
        self.descriptor()
            .models
            .into_iter()
            .find(|model| model.id == self.model)
            .map(|model| model.context_window)
            .filter(|window| *window > 0)
            .unwrap_or_else(|| crate::provider::context_window_for_model(&self.model))
    }

    /// Wire history safe for durable persistence (sensitive tool bodies redacted).
    /// Live [`Self::messages`] keeps the real bodies for the in-session model.
    pub fn messages_for_persist(&self) -> Vec<Message> {
        redact_sensitive_staged(self.messages.clone(), &self.sensitive_tool_ids)
    }

    /// Replace a long wire history with a provider-generated checkpoint.
    ///
    /// The summarization request receives the persistence-safe history, so a
    /// sensitive tool result cannot be copied into the durable checkpoint. It
    /// calls no tools and omits the thinking and effort fields: compaction is
    /// maintenance, not a second agent turn, and it must remain cheap across
    /// providers. A model whose thinking is always on (Opus 5.5) still thinks,
    /// at the API's default effort. The tool
    /// list is still declared where that keeps the cached prefix intact — see
    /// `allow_tool_use`, which is what actually forbids the call.
    pub async fn compact_context(&mut self) -> Result<CompactionOutcome> {
        self.compact_context_for_run(self.active_run_id.clone(), None)
            .await
    }

    /// Attribute maintenance after an idle host turn to that turn's durable ID.
    /// `cancel` stops the summarization request, leaving history unchanged.
    pub async fn compact_context_for_run(
        &mut self,
        run_id: Option<String>,
        cancel: Option<&CancelToken>,
    ) -> Result<CompactionOutcome> {
        let task_id = new_id("task");
        let parent_task_id = self.active_usage_task_id.clone();
        let prior_task = self.active_usage_task_id.replace(task_id.clone());
        if let Some(ledger) = &self.ledger {
            if let Ok(mut ledger) = ledger.lock() {
                let parent_task_id = parent_task_id.or_else(|| {
                    let run_id = run_id.as_ref()?;
                    ledger
                        .tasks()
                        .iter()
                        .rev()
                        .find(|task| {
                            task.kind == self.usage_task_kind
                                && task.run_id.as_ref() == Some(run_id)
                        })
                        .map(|task| task.task_id.clone())
                });
                ledger.begin_run_task(
                    task_id.clone(),
                    "compaction",
                    parent_task_id,
                    self.usage_task_correlation_id.clone(),
                    run_id,
                );
            }
        }
        let trace = crate::usage::TaskTraceGuard::new(self.ledger.clone(), task_id);
        let result = self.compact_context_inner(cancel).await;
        trace.finish(match &result {
            Ok(_) => "completed",
            Err(HarnessError::Cancelled) => "cancelled",
            Err(_) => "failed",
        });
        self.active_usage_task_id = prior_task;
        result
    }

    async fn compact_context_inner(
        &mut self,
        cancel: Option<&CancelToken>,
    ) -> Result<CompactionOutcome> {
        if self.messages.len() < 4 {
            return Err(HarnessError::Other(
                "there is not enough conversation to compact yet".into(),
            ));
        }

        // Try the free thing first. Pruned against the *live* history, because
        // that is what will actually be resent if this is enough: measuring off
        // the redacted copy would credit a saving on bodies already collapsed to
        // a short constant there, and could skip the summarizer on relief that
        // does not exist.
        let mut pruned = self.messages.clone();
        let report =
            crate::prune::prune_tool_results(&mut pruned, crate::prune::KEEP_RECENT_MESSAGES);
        if report.replaced > 0 && self.pruning_relieves_pressure(&report) {
            self.messages = pruned;
            // A provider-side thread still mirrors the history that was rewritten.
            self.provider_session = None;
            // That measurement described a prompt that no longer exists.
            self.last_usage = None;
            // `sensitive_tool_ids` is deliberately *not* cleared: those bodies are
            // still in live history, still sensitive, and `messages_for_persist`
            // still finds them by the `tool_use_id` the prune preserved.
            return Ok(CompactionOutcome::Pruned {
                results_pruned: report.replaced,
                tokens_saved_estimate: report.tokens_saved_estimate(),
            });
        }

        let sensitive = self.sensitive_tool_ids.clone();
        let summary = self.write_checkpoint(pruned, &sensitive, cancel).await;
        self.provider_session = None;
        let summary = summary?;
        self.messages = checkpoint_messages(&summary);
        self.sensitive_tool_ids.clear();
        // The compaction request measured the old history, not the compacted
        // conversation. Do not let that maintenance request masquerade as the
        // next turn's context usage in the footer.
        self.last_usage = None;
        Ok(CompactionOutcome::Summarized { summary })
    }

    /// Ask the model for a checkpoint of `history` and return its text.
    ///
    /// The request receives the persistence-safe history, so a sensitive tool
    /// result cannot be copied into the durable checkpoint, and is fitted to
    /// the context window first: when even the history being summarized is too
    /// long, long tool results are shortened and then the oldest exchanges left
    /// out. It calls no tools and omits the thinking and effort fields (a model
    /// whose thinking is always on still thinks, at the API's default effort),
    /// and `cancel` stops it.
    async fn write_checkpoint(
        &mut self,
        history: Vec<Message>,
        sensitive_ids: &[String],
        cancel: Option<&CancelToken>,
    ) -> Result<String> {
        let window = self.context_window();
        // An eighth of the window at most, so a small local model still has
        // room for the history it is summarizing.
        let max_tokens = self
            .max_tokens
            .min(CHECKPOINT_MAX_TOKENS)
            .min(u32::try_from(window / 8).unwrap_or(u32::MAX))
            .max(1_024);
        let tools = self.tools_for_model();
        let fixed = crate::context_budget::system_tokens(self.system.as_ref())
            + crate::context_budget::tool_schema_tokens(&tools)
            + u64::from(max_tokens);
        // Nine tenths of what is left: the estimate under-counts code and JSON.
        let budget = (window.saturating_sub(fixed)).saturating_mul(9) / 10;
        // Redaction is last before the wire. It is the safety property, so
        // nothing may run after it that could resurrect a sensitive body.
        let mut messages =
            fit_history_for_checkpoint(redact_sensitive_staged(history, sensitive_ids), budget);
        messages.push(Message::user_text(CHECKPOINT_REQUEST));
        let request = TurnRequest {
            model: self.model.clone(),
            system: self.system.clone(),
            messages,
            // The tool list still goes on the wire, and `allow_tool_use` keeps
            // the model from touching it. Dropping the tools would make this
            // prompt diverge from a normal turn at byte zero, so compaction
            // would both miss the session's cached prefix and write a second
            // full copy of it — twice the price of the thing it exists to
            // make cheaper.
            tools,
            allow_tool_use: false,
            max_tokens,
            effort: None,
            thinking: false,
            provider_session: self.provider_session.clone(),
            interaction: self.provider_interaction.clone(),
            cancel: cancel.cloned(),
        };
        let mut sink = |_event: StreamEvent<'_>| {};
        let request_started = tokio::time::Instant::now();
        let streamed = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => Err(HarnessError::Cancelled),
            result = self.provider.stream_turn(&request, &mut sink) => result,
        };
        let elapsed_ms = request_started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let completion = match streamed {
            Ok(completion) => completion,
            Err(error) => {
                if let (Some(ledger), Some(task_id)) =
                    (&self.ledger, self.active_usage_task_id.as_deref())
                {
                    if let Ok(mut ledger) = ledger.lock() {
                        ledger.record_task_request(
                            task_id,
                            task_request_usage(
                                "compaction",
                                self.provider.id(),
                                &request,
                                elapsed_ms,
                                None,
                            ),
                        );
                    }
                }
                return Err(error);
            }
        };
        if let Some(ledger) = &self.ledger {
            if let Ok(mut ledger) = ledger.lock() {
                // The trace first: the spend record's save then persists both.
                if let Some(task_id) = self.active_usage_task_id.as_deref() {
                    ledger.record_task_request(
                        task_id,
                        task_request_usage(
                            "compaction",
                            self.provider.id(),
                            &request,
                            elapsed_ms,
                            Some(&completion),
                        ),
                    );
                }
                ledger.record(
                    self.provider.id(),
                    billed_model(&request.model, completion.served_model.as_deref()),
                    &completion,
                );
            }
        }

        let mut summary = completion
            .content
            .iter()
            .filter(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("text"))
            .filter_map(|block| block.get("text").and_then(|text| text.as_str()))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if summary.is_empty() {
            return Err(HarnessError::Other(
                "provider returned an empty context checkpoint".into(),
            ));
        }
        if let Some(store) = &self.todo_store {
            let items = crate::tools::todo::snapshot_todos(store);
            if !items.is_empty() {
                summary.push_str("\n\n## Active Checklist\n");
                summary.push_str(&crate::tools::todo::format_todo_checklist(&items));
            }
        }
        if let Some(goal) = &self.goal {
            summary.push_str("\n\n## Active Goal\n");
            summary.push_str(goal);
        }
        Ok(summary)
    }

    /// Compact a running turn's history in place.
    ///
    /// The same two steps as [`Self::compact_context`]: shorten long tool
    /// results, and when that does not bring `used` prompt tokens under the
    /// threshold (or `used` is `None` because the provider already said the
    /// prompt is too long) replace the history with a
    /// checkpoint followed by a note to carry on with the current task. Shown
    /// as a provider activity row. Returns whether the history changed.
    async fn compact_staged(
        &mut self,
        staged: &mut Vec<Message>,
        turn_start: &mut usize,
        turn_sensitive: &[String],
        used: Option<u64>,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<bool> {
        let id = new_id("compact");
        let turn_start_before = *turn_start;
        let running = "Compacting the conversation to fit the context window";
        on_event(StreamEvent::ProviderActivity {
            id: &id,
            title: running,
            status: "running",
        });
        let mut pruned = staged.clone();
        let report =
            crate::prune::prune_tool_results(&mut pruned, crate::prune::KEEP_RECENT_MESSAGES);
        let threshold = crate::context_budget::auto_compact_threshold(self.context_window());
        let pruning_is_enough = used.is_some_and(|used| {
            report.replaced > 0 && used.saturating_sub(report.tokens_saved_estimate()) < threshold
        });
        if pruning_is_enough {
            *staged = pruned;
            self.provider_session = None;
            let title = format!("Trimmed {} long tool results", report.replaced);
            on_event(StreamEvent::ProviderActivity {
                id: &id,
                title: &title,
                status: "completed",
            });
            return Ok(true);
        }

        let mut sensitive = self.sensitive_tool_ids.clone();
        sensitive.extend(turn_sensitive.iter().cloned());
        let summary = self.write_checkpoint(pruned, &sensitive, cancel).await;
        self.provider_session = None;
        match summary {
            Ok(summary) => {
                let mut compacted = checkpoint_messages(&summary);
                // The request this turn is working on stays word for word.
                *turn_start = compacted.len();
                if let Some(request) = staged.get(turn_start_before) {
                    compacted.push(request.clone());
                }
                compacted.push(Message::user_text(MID_TURN_CHECKPOINT_NOTE));
                *staged = compacted;
                on_event(StreamEvent::ProviderActivity {
                    id: &id,
                    title: "Compacted the conversation to fit the context window",
                    status: "completed",
                });
                Ok(true)
            }
            Err(error) => {
                on_event(StreamEvent::ProviderActivity {
                    id: &id,
                    title: "Could not compact the conversation",
                    status: "error",
                });
                Err(error)
            }
        }
    }

    /// The prompt a request built from `staged` would send, in tokens.
    ///
    /// Anchored on the provider's own count of an earlier request where there
    /// is one (`measured`: its prompt plus the reply, and how many messages it
    /// covered), with only the messages since then estimated.
    fn staged_prompt_tokens(&self, staged: &[Message], measured: Option<(u64, usize)>) -> u64 {
        match measured {
            Some((tokens, covered)) if covered <= staged.len() => {
                tokens + crate::context_budget::conversation_tokens(&staged[covered..])
            }
            _ => {
                crate::context_budget::system_tokens(self.system.as_ref())
                    + crate::context_budget::conversation_tokens(staged)
                    + crate::context_budget::tool_schema_tokens(&self.tools_for_model())
            }
        }
    }

    /// Would shortening those tool results alone bring the prompt back under the
    /// auto-compaction threshold?
    ///
    /// Anchored on the provider's own count of the last prompt where there is
    /// one; the estimate supplies only the *delta*. char/4 is far better at "how
    /// much did this shrink" than at "how big is this", and subtracting an
    /// absolute saving from a measured total keeps the unchanged system and tool
    /// schema tokens from being scaled down with the pruned conversation.
    ///
    /// The estimate under-counts tokens in code and JSON, so the projection
    /// over-states what remains and this errs toward still summarizing.
    fn pruning_relieves_pressure(&self, report: &crate::prune::PruneReport) -> bool {
        let anchor = self
            .last_usage
            .as_ref()
            .map(Usage::prompt_tokens)
            .filter(|prompt| *prompt > 0)
            .unwrap_or_else(|| {
                crate::context_budget::system_tokens(self.system.as_ref())
                    + crate::context_budget::conversation_tokens(&self.messages)
                    + crate::context_budget::tool_schema_tokens(&self.tools_for_model())
            });
        anchor.saturating_sub(report.tokens_saved_estimate())
            < crate::context_budget::auto_compact_threshold(self.context_window())
    }

    /// Send one user message and run to completion, executing tools as asked.
    ///
    /// Wire history is committed only after a complete terminal turn. Pass
    /// `cancel` to cooperatively abort between provider/tool steps.
    pub async fn send(
        &mut self,
        user_input: &str,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<()> {
        self.send_cancellable(user_input, on_event, None).await
    }

    pub async fn send_cancellable(
        &mut self,
        user_input: &str,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<()> {
        self.send_user_cancellable(Message::user_text(user_input), on_event, cancel, None, None)
            .await
    }

    /// Send a turn while accepting durable runtime inputs between provider
    /// steps. Existing callers keep the old API; the desktop uses this method
    /// with an inbox shared by its active thread.
    pub async fn send_cancellable_with_inbox(
        &mut self,
        user_input: &str,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
    ) -> Result<()> {
        self.send_user_cancellable(
            Message::user_text(user_input),
            on_event,
            cancel,
            inbox,
            None,
        )
        .await
    }

    /// Desktop variant that publishes a read-only snapshot after each
    /// completed provider/tool step. The callback is never part of the main
    /// turn's commit path: it only feeds a possible ephemeral `/btw` opener.
    pub async fn send_cancellable_with_inbox_and_side_context(
        &mut self,
        user_input: &str,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
        on_side_context: &mut (dyn FnMut(crate::btw::SideConversation) + Send),
    ) -> Result<()> {
        self.send_user_cancellable(
            Message::user_text(user_input),
            on_event,
            cancel,
            inbox,
            Some(on_side_context),
        )
        .await
    }

    /// Multimodal / structured user turn (text + image blocks, etc.).
    pub async fn send_blocks_cancellable(
        &mut self,
        content: Vec<serde_json::Value>,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Result<()> {
        if content.is_empty() {
            return Err(HarnessError::Other("empty user content".into()));
        }
        self.send_user_cancellable(Message::user_blocks(content), on_event, cancel, None, None)
            .await
    }

    pub async fn send_blocks_cancellable_with_inbox(
        &mut self,
        content: Vec<serde_json::Value>,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
    ) -> Result<()> {
        if content.is_empty() {
            return Err(HarnessError::Other("empty user content".into()));
        }
        self.send_user_cancellable(Message::user_blocks(content), on_event, cancel, inbox, None)
            .await
    }

    /// Multimodal desktop variant with the same in-flight side snapshot hook
    /// as [`Self::send_cancellable_with_inbox_and_side_context`].
    pub async fn send_blocks_cancellable_with_inbox_and_side_context(
        &mut self,
        content: Vec<serde_json::Value>,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
        on_side_context: &mut (dyn FnMut(crate::btw::SideConversation) + Send),
    ) -> Result<()> {
        if content.is_empty() {
            return Err(HarnessError::Other("empty user content".into()));
        }
        self.send_user_cancellable(
            Message::user_blocks(content),
            on_event,
            cancel,
            inbox,
            Some(on_side_context),
        )
        .await
    }

    async fn send_user_cancellable(
        &mut self,
        user_message: Message,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
        on_side_context: Option<&mut (dyn FnMut(crate::btw::SideConversation) + Send)>,
    ) -> Result<()> {
        let task_id = new_id("task");
        self.active_run_id = Some(self.next_run_id.take().unwrap_or_else(|| task_id.clone()));
        self.active_usage_task_id = Some(task_id.clone());
        if let Some(ledger) = &self.ledger {
            if let Ok(mut ledger) = ledger.lock() {
                ledger.begin_run_task(
                    task_id.clone(),
                    self.usage_task_kind,
                    None,
                    self.usage_task_correlation_id.clone(),
                    self.active_run_id.clone(),
                );
            }
        }
        // Finishes the trace even if this future is dropped mid-turn, as an
        // aborted delegation worker is.
        let trace = crate::usage::TaskTraceGuard::new(self.ledger.clone(), task_id);
        let result = self
            .send_user_cancellable_inner(user_message, on_event, cancel, inbox, on_side_context)
            .await;
        trace.finish(if result.is_ok() {
            "completed"
        } else if matches!(&result, Err(HarnessError::Cancelled)) {
            "cancelled"
        } else {
            "failed"
        });
        self.active_usage_task_id = None;
        self.active_run_id = None;
        result
    }

    async fn send_user_cancellable_inner(
        &mut self,
        user_message: Message,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
        mut on_side_context: Option<&mut (dyn FnMut(crate::btw::SideConversation) + Send)>,
    ) -> Result<()> {
        self.turn_usage = None;
        if let Some(advisor) = &self.advisor {
            advisor.begin_request();
        }
        let mut progress = TurnProgress {
            staged: self.messages.clone(),
            sensitive: Vec::new(),
            last_usage: None,
        };
        progress.staged.push(user_message);
        let result = self
            .run_turn_steps(&mut progress, on_event, cancel, inbox, &mut on_side_context)
            .await;
        match &result {
            Ok(()) => self.commit_turn(progress),
            Err(error) => self.commit_interrupted_turn(progress, error),
        }
        result
    }

    /// Commit a finished turn's wire history.
    fn commit_turn(&mut self, progress: TurnProgress) {
        self.sensitive_tool_ids.extend(progress.sensitive);
        // Live memory keeps real tool bodies; persist path redacts.
        self.messages = progress.staged;
        self.last_usage = progress.last_usage;
    }

    /// Commit what a failed or cancelled turn already did.
    ///
    /// Tools may have edited files before the failure, and those edits stay.
    /// Dropping the turn from the wire history would leave the model unaware of
    /// its own changes, so the user message, every completed provider round and
    /// every tool result are kept. Tool calls that never got a result are
    /// closed with an error result (providers reject an unanswered call), and a
    /// closing note tells the model the turn was interrupted.
    fn commit_interrupted_turn(&mut self, mut progress: TurnProgress, error: &HarnessError) {
        let staged = &mut progress.staged;
        if let Some(last) = staged.last().filter(|message| message.role == "assistant") {
            let unanswered = tool_uses(&last.content);
            if !unanswered.is_empty() {
                let results = unanswered
                    .iter()
                    .map(|call| {
                        tool_result(
                            &call.id,
                            "Not run: the turn was interrupted before this tool ran.",
                            true,
                        )
                    })
                    .collect();
                staged.push(Message::user_blocks(results));
            }
        }
        staged.push(Message::user_text(interrupted_turn_note(error)));
        self.sensitive_tool_ids.extend(progress.sensitive);
        self.messages = progress.staged;
        // The last completed round still measures the prompt better than the
        // previous turn did; with no completed round, keep the old reading.
        if progress.last_usage.is_some() {
            self.last_usage = progress.last_usage;
        }
        // A provider-side thread never saw the interruption note.
        if !self.keeps_session_after(error) {
            self.provider_session = None;
        }
    }

    /// Whether the provider's own session survives this failed turn.
    ///
    /// A CLI provider that owns the loop records a user Stop in its own
    /// session (Codex marks the turn interrupted, Claude Code ends it), and
    /// its next prompt carries only the new message. Dropping the
    /// session there opened a fresh native thread and replayed the whole
    /// transcript as text. Any other failure, and any API provider, still
    /// starts over.
    fn keeps_session_after(&self, error: &HarnessError) -> bool {
        matches!(error, HarnessError::Cancelled) && self.provider.owns_agent_loop()
    }

    async fn run_turn_steps(
        &mut self,
        progress: &mut TurnProgress,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
        inbox: Option<&InputInbox>,
        on_side_context: &mut Option<&mut (dyn FnMut(crate::btw::SideConversation) + Send)>,
    ) -> Result<()> {
        let TurnProgress {
            staged,
            sensitive: turn_sensitive,
            last_usage,
        } = progress;
        self.goal_satisfied = false;
        // Zest's own advisor consultations: at most one before a turn that
        // changed files ends, and one after two failed tool calls in a row.
        let mut wrote_files = false;
        let mut unverified_code_writes = false;
        let mut user_denied_exec = false;
        let mut reminded_before_finish = false;
        let mut goal_continuations = 0u32;
        let mut failure_streak = 0u32;
        let mut reviewed_before_finish = false;
        let mut consulted_on_failures = false;
        // Rounds in a row that ended part-way and were asked to continue.
        let mut continuations = 0u32;
        let mut steps = 0u32;
        // Why the next request is made, for the usage trace; see
        // `TaskRequestUsage::trigger`.
        let mut trigger: &'static str = "step";
        // Set once the step limit is reached: the next round may not call tools.
        let mut wrapping_up = false;
        let mut repeats = RepeatTracker::default();
        // The provider's own count of the latest request (prompt plus reply)
        // and how many staged messages it covered; the previous turn's last
        // round to begin with.
        let mut measured: Option<(u64, usize)> = self
            .last_usage
            .as_ref()
            .map(|usage| usage.prompt_tokens() + u64::from(usage.output_tokens))
            .filter(|tokens| *tokens > 0)
            .map(|tokens| (tokens, self.messages.len()));
        // Set after compacting because the provider said the prompt was too
        // long, so a second rejection ends the turn instead of looping.
        let mut compacted_for_limit = false;
        // Where this turn's user message sits in `staged`.
        let mut turn_start = self.messages.len();

        publish_side_context(self, staged, turn_sensitive, on_side_context);

        loop {
            Self::check_cancel(cancel)?;

            // Step-scoped inputs are ordinary model-visible user messages, but
            // their delivery point is explicit and durable rather than an
            // implicit UI-state append.
            if let Some(inbox) = inbox {
                let inputs = inbox.claim_next_step();
                let had_inputs = !inputs.is_empty();
                for input in inputs {
                    staged.push(Message::user_text(runtime_input_text(&input)));
                }
                if had_inputs {
                    // A side panel opened while this provider call is running
                    // should see injected context that has already been sent,
                    // even though its response is not complete yet.
                    publish_side_context(self, staged, turn_sensitive, on_side_context);
                }
            }

            // Compact before a step whose prompt is near the window, as a
            // front-end does between turns, so a long turn (or a CLI session,
            // which has no between-turn compaction) does not run into it.
            let window = self.context_window();
            let used = self.staged_prompt_tokens(staged, measured);
            if crate::context_budget::auto_compaction_due(
                used,
                window,
                crate::context_budget::conversation_tokens(staged),
                staged.len(),
            ) {
                match self
                    .compact_staged(
                        staged,
                        &mut turn_start,
                        turn_sensitive,
                        Some(used),
                        on_event,
                        cancel,
                    )
                    .await
                {
                    Ok(_) => measured = None,
                    Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                    // The step may still fit; the provider says so if not.
                    Err(_) => {}
                }
                publish_side_context(self, staged, turn_sensitive, on_side_context);
            }

            steps += 1;
            if self.max_steps > 0 && steps > self.max_steps && !wrapping_up {
                wrapping_up = true;
                trigger = "step_limit";
                staged.push(Message::user_text(step_limit_note(self.max_steps)));
                publish_side_context(self, staged, turn_sensitive, on_side_context);
            }

            let request = TurnRequest {
                model: self.model.clone(),
                system: self.system.clone(),
                messages: staged.clone(),
                // A model catalogue is a capability contract, not just picker
                // decoration. Do not send function definitions to a text-only
                // model, and do not send an effort request to a model whose
                // provider has no wire-level effort control.
                tools: self.tools_for_model(),
                allow_tool_use: !wrapping_up,
                max_tokens: self.max_tokens,
                effort: self.effort_for_model(),
                thinking: true,
                provider_session: self.provider_session.clone(),
                interaction: self.provider_interaction.clone(),
                cancel: cancel.cloned(),
            };

            let request_started = tokio::time::Instant::now();
            let completion = match self.provider.stream_turn(&request, &mut *on_event).await {
                Ok(c) => c,
                Err(e) => {
                    if let (Some(ledger), Some(task_id)) =
                        (&self.ledger, self.active_usage_task_id.as_deref())
                    {
                        if let Ok(mut ledger) = ledger.lock() {
                            ledger.record_task_request(
                                task_id,
                                loop_request_usage(
                                    self.provider.id(),
                                    &request,
                                    request_started
                                        .elapsed()
                                        .as_millis()
                                        .min(u128::from(u64::MAX))
                                        as u64,
                                    None,
                                    trigger,
                                ),
                            );
                        }
                    }
                    if !self.keeps_session_after(&e) {
                        self.provider_session = None;
                    }
                    // Too long for the model: compact and try the step again,
                    // once.
                    if e.is_context_limit() && !compacted_for_limit && staged.len() >= 4 {
                        compacted_for_limit = true;
                        Self::check_cancel(cancel)?;
                        match self
                            .compact_staged(
                                staged,
                                &mut turn_start,
                                turn_sensitive,
                                None,
                                on_event,
                                cancel,
                            )
                            .await
                        {
                            Ok(_) => {
                                measured = None;
                                publish_side_context(self, staged, turn_sensitive, on_side_context);
                                continue;
                            }
                            Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                            Err(_) => return Err(e),
                        }
                    }
                    return Err(e);
                }
            };
            compacted_for_limit = false;

            self.provider_session = completion.provider_session.clone();

            // Say so when the endpoint served something other than what was
            // asked for. Only on disagreement: a notice on every turn would be
            // noise, and this is the one fact no other surface can supply.
            if let Some(served) = completion.served_model.as_deref() {
                if !models_agree(&request.model, served) {
                    on_event(StreamEvent::ModelSubstituted {
                        requested: request.model.clone(),
                        served: served.to_string(),
                    });
                }
            }

            // Bill completed paid responses before a late cancel can discard the
            // staged wire history. Accounting must never abort a paid-for turn.
            if let Some(ledger) = &self.ledger {
                if let Ok(mut ledger) = ledger.lock() {
                    // The trace first: the spend record's save then persists both.
                    if let Some(task_id) = self.active_usage_task_id.as_deref() {
                        ledger.record_task_request(
                            task_id,
                            loop_request_usage(
                                self.provider.id(),
                                &request,
                                request_started
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX))
                                    as u64,
                                Some(&completion),
                                trigger,
                            ),
                        );
                    }
                    ledger.record(
                        self.provider.id(),
                        billed_model(&request.model, completion.served_model.as_deref()),
                        &completion,
                    );
                }
            }
            self.turn_usage
                .get_or_insert_with(TurnUsageSummary::default)
                .record(&completion.usage, completion.usage_available);
            *last_usage = Some(completion.usage.clone());
            // Whatever asked for this round has been answered; the next one is
            // an ordinary step unless a harness note below says otherwise.
            trigger = "step";

            // Arguments a model got almost right are repaired here; the rest
            // are answered with an error result below instead of running.
            let mut content = completion.content.clone();
            let invalid_calls = crate::tool_input_repair::repair_tool_calls(&mut content, |name| {
                self.tools.input_schema(name)
            });

            // The wrap-up round after the step limit ends the turn whatever it
            // says. A tool call in it is dropped, not run.
            if wrapping_up {
                content.retain(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) != Some("tool_use")
                });
                if Self::has_assistant_output(&content) {
                    staged.push(Message::assistant(content));
                }
                return Ok(());
            }

            let stop = completion.stop_reason.as_deref();
            let has_output = Self::has_assistant_output(&content);
            let has_calls = !tool_uses(&content).is_empty();

            // A response with nothing in it is asked for again rather than
            // ending the turn, a few times at most.
            if matches!(stop, Some("end_turn") | None) && !has_output {
                Self::check_cancel(cancel)?;
                continuations += 1;
                if continuations > MAX_CONTINUATIONS {
                    return Err(HarnessError::Other(
                        "provider returned an empty assistant response".into(),
                    ));
                }
                trigger = "continuation";
                staged.push(Message::user_text(continuation_note(None)));
                publish_side_context(self, staged, turn_sensitive, on_side_context);
                continue;
            }

            // Echo the assistant turn back verbatim — thinking signatures and
            // tool_use blocks both have to survive intact. Staged before the
            // cancel check: this response was paid for, and an interrupted turn
            // still commits it. A response with no visible output (only
            // thinking, cut off) is not worth sending back.
            if has_output {
                staged.push(Message::assistant(content.clone()));
                publish_side_context(self, staged, turn_sensitive, on_side_context);
            }
            let reply_tokens =
                completion.usage.prompt_tokens() + u64::from(completion.usage.output_tokens);
            measured = (completion.usage_available && reply_tokens > 0)
                .then_some((reply_tokens, staged.len()));
            Self::check_cancel(cancel)?;

            match stop {
                Some("end_turn") | None => {
                    if !reminded_before_finish {
                        let mode = self
                            .policy
                            .lock()
                            .map(|guard| guard.mode())
                            .unwrap_or_default();
                        // Not for models that check their own work: there the
                        // note only buys an extra round.
                        let needs_verification = unverified_code_writes
                            && !user_denied_exec
                            && mode != ApprovalMode::Plan
                            && self.tools.risk("bash").is_some()
                            && !crate::provider::verifies_unprompted(&self.model);
                        // The checklist is the model's own; it is held to it
                        // only while a `/goal` asks for completion.
                        let pending_todos = if self.goal.is_some() {
                            self.todo_store
                                .as_ref()
                                .map(crate::tools::todo::unfinished_todo_items)
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        if let Some(note) =
                            pre_finish_harness_note(needs_verification, &pending_todos)
                        {
                            reminded_before_finish = true;
                            trigger = "harness_check";
                            staged.push(Message::user_text(note));
                            publish_side_context(self, staged, turn_sensitive, on_side_context);
                            continue;
                        }
                    }
                    if wrote_files && !reviewed_before_finish {
                        reviewed_before_finish = true;
                        let review = self
                            .harness_consult(
                                staged,
                                turn_sensitive,
                                crate::advisor::FINISH_REVIEW_QUESTION,
                                on_event,
                                cancel,
                            )
                            .await;
                        Self::check_cancel(cancel)?;
                        if let Some(advice) =
                            review.filter(|advice| !crate::advisor::approves(advice))
                        {
                            // One more round to act on it; the review does not
                            // run again this turn.
                            trigger = "finish_review";
                            staged.push(Message::user_text(crate::advisor::finish_review_note(
                                &advice,
                            )));
                            publish_side_context(self, staged, turn_sensitive, on_side_context);
                            continue;
                        }
                    }
                    if let Some(criteria) = self.goal.clone() {
                        let text = assistant_text_from_blocks(&content);
                        if text.contains(crate::commands::GOAL_MET_MARKER) {
                            self.goal_satisfied = true;
                        } else if !text.contains(crate::commands::GOAL_BLOCKED_MARKER)
                            && goal_continuations < MAX_GOAL_CONTINUATIONS
                        {
                            goal_continuations += 1;
                            // The harness check stays once per turn: a goal
                            // round does not re-arm it.
                            trigger = "goal_round";
                            staged.push(Message::user_text(goal_continuation_note(&criteria)));
                            publish_side_context(self, staged, turn_sensitive, on_side_context);
                            continue;
                        }
                    }
                    return Ok(());
                }

                // A server-side tool hit its iteration cap. Resend as-is; the
                // server picks up where it left off.
                Some("pause_turn") => {
                    trigger = "pause_turn";
                    continue;
                }

                Some("refusal") => {
                    return Err(HarnessError::StoppedEarly(
                        "the model declined this request".into(),
                    ))
                }

                // Tool calls run whatever the stop reason says, so a response
                // cut off at `max_tokens` keeps the calls it finished. Its
                // cut-off call fails to parse and gets an error result.
                Some(reason) if reason == "tool_use" || has_calls => {
                    if reason == "tool_use" {
                        continuations = 0;
                    } else {
                        continuations += 1;
                        if continuations > MAX_CONTINUATIONS {
                            return Err(stopped_after_continuations(reason));
                        }
                    }
                    let calls = tool_uses(&content);
                    if calls.is_empty() {
                        return Err(HarnessError::Other(
                            "stop_reason was tool_use but no tool_use block was present".into(),
                        ));
                    }

                    let valid = calls
                        .iter()
                        .filter(|call| !invalid_calls.contains_key(&call.id));
                    if let Some(repeated) = repeats.observe(valid) {
                        if !self.confirm_repeated_call(repeated, on_event, cancel).await {
                            Self::check_cancel(cancel)?;
                            return Err(HarnessError::StoppedEarly(format!(
                                "`{}` was called with the same input {REPEATED_CALL_LIMIT} times \
                                 in a row",
                                repeated.name
                            )));
                        }
                    }

                    Self::check_cancel(cancel)?;
                    // Only when a tool in *this* round will read it. Building it
                    // clones the entire conversation and walks it to redact
                    // sensitive tool bodies; doing that on every tool round
                    // because delegation happens to be configured spends a
                    // transcript-sized copy per file read, in sessions that may
                    // never delegate at all. It still runs immediately before
                    // the call that consumes it, so what the worker sees is
                    // exactly as fresh as it was.
                    let called: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
                    if self.tools.round_uses_context(&called) {
                        let mut sensitive_ids = self.sensitive_tool_ids.clone();
                        sensitive_ids.extend(turn_sensitive.iter().cloned());
                        let handoff_messages =
                            redact_sensitive_staged(staged.clone(), &sensitive_ids);
                        self.tools.update_context(&handoff_messages);
                    }
                    // Cancellation is honored after the results are staged:
                    // a tool that ran may have changed files, and an
                    // interrupted turn commits what it did.
                    let runnable: Vec<_> = calls
                        .iter()
                        .filter(|call| !invalid_calls.contains_key(&call.id))
                        .cloned()
                        .collect();
                    let mut ran = self
                        .execute_tool_calls(&runnable, staged.as_slice(), on_event, cancel)
                        .await
                        .into_iter();
                    let outcomes: Vec<ToolCallOutcome> = calls
                        .iter()
                        .map(|call| match invalid_calls.get(&call.id) {
                            Some(error) => ToolCallOutcome::failed(error.clone(), ToolRisk::Read),
                            None => ran.next().unwrap_or_else(|| {
                                ToolCallOutcome::failed("tool did not report", ToolRisk::Read)
                            }),
                        })
                        .collect();

                    // Emission and wire order both follow the order the model
                    // asked in, never completion order.
                    let mut results = Vec::with_capacity(calls.len());
                    for (call, outcome) in calls.iter().zip(outcomes) {
                        if let (Some(ledger), Some(task_id)) =
                            (&self.ledger, self.active_usage_task_id.as_deref())
                        {
                            if let Ok(mut ledger) = ledger.lock() {
                                let correlation_id =
                                    outcome
                                        .metadata
                                        .as_ref()
                                        .and_then(|metadata| match metadata {
                                            crate::tools::ToolMetadata::Delegation {
                                                job_id,
                                                ..
                                            } => job_id.clone(),
                                            crate::tools::ToolMetadata::HtmlDocument { .. } => None,
                                        });
                                // A name the registry does not know is model
                                // output, not tool metadata; do not keep it.
                                let name = if self.tools.risk(&call.name).is_some() {
                                    call.name.as_str()
                                } else {
                                    crate::usage::UNKNOWN_TOOL_NAME
                                };
                                ledger.record_task_tool(
                                    task_id,
                                    name,
                                    outcome.body.len(),
                                    outcome.is_error,
                                    correlation_id,
                                );
                            }
                        }
                        if outcome.risk == ToolRisk::Sensitive {
                            turn_sensitive.push(call.id.clone());
                        }
                        if outcome.risk == ToolRisk::Write && !outcome.is_error {
                            wrote_files = true;
                            if !is_prose_only_path(outcome.path.as_deref()) {
                                unverified_code_writes = true;
                            }
                        }
                        if matches!(call.name.as_str(), "bash" | "html_preview") {
                            if outcome.denied {
                                user_denied_exec = true;
                            } else if !outcome.is_error {
                                unverified_code_writes = false;
                            }
                        }
                        // The advisor's own failures (a spent budget, a timeout)
                        // say nothing about the work, so they neither count nor
                        // break a streak.
                        if call.name != crate::advisor::ADVISOR_TOOL {
                            if outcome.is_error || outcome.failed {
                                failure_streak += 1;
                            } else {
                                failure_streak = 0;
                            }
                        }
                        if let Some(crate::tools::ToolMetadata::Delegation {
                            provider_id,
                            usage,
                            ..
                        }) = outcome.metadata.as_ref()
                        {
                            if let Some(ledger) = &self.ledger {
                                if let Ok(mut ledger) = ledger.lock() {
                                    ledger.record_external(provider_id, usage.as_deref());
                                }
                            }
                        }
                        let summary = if outcome.risk == ToolRisk::Sensitive {
                            // A tool's own summary says what it did without
                            // quoting what it read ("Read the page").
                            outcome
                                .summary
                                .clone()
                                .unwrap_or_else(|| "sensitive content (hidden)".to_string())
                        } else if let Some(report) = outcome
                            .metadata
                            .as_ref()
                            .and_then(|m| m.delegation_summary(&outcome.body))
                        {
                            // The worker's report, bounded; the full body stays on the wire.
                            report
                        } else if let Some(summary) = outcome.summary.clone() {
                            summary
                        } else {
                            summarize_tool_body(&outcome.body)
                        };
                        let delegation_diff = outcome
                            .metadata
                            .as_ref()
                            .and_then(|metadata| metadata.delegation_diff())
                            .map(str::to_string);
                        on_event(StreamEvent::ToolCallResult {
                            name: &call.name,
                            id: &call.id,
                            summary: &summary,
                            is_error: outcome.is_error,
                            path: outcome.path.as_deref(),
                            diff: outcome.diff.as_deref().or(delegation_diff.as_deref()),
                            metadata: outcome.metadata,
                        });
                        // Live staged history keeps the real body for the model.
                        let supports_vision = self
                            .provider
                            .models()
                            .iter()
                            .any(|model| model.id == self.model && model.supports_vision);
                        results.push(tool_result_with_images(
                            &call.id,
                            &outcome.body,
                            outcome.is_error,
                            &outcome.images,
                            supports_vision,
                        ));
                    }

                    // One user message carrying every result.
                    staged.push(Message::user_blocks(results));
                    Self::check_cancel(cancel)?;
                    if failure_streak >= 2 && !consulted_on_failures {
                        consulted_on_failures = true;
                        let advice = self
                            .harness_consult(
                                staged,
                                turn_sensitive,
                                crate::advisor::FAILURE_QUESTION,
                                on_event,
                                cancel,
                            )
                            .await;
                        Self::check_cancel(cancel)?;
                        // Its own message, after the results: OpenAI-format
                        // endpoints need tool results to follow their calls
                        // directly, so text cannot ride in the results message.
                        if let Some(advice) = advice {
                            staged.push(Message::user_text(crate::advisor::failure_note(&advice)));
                        }
                    }
                    if reason != "tool_use" {
                        trigger = "continuation";
                        staged.push(Message::user_text(continuation_note(Some(reason))));
                    }
                    publish_side_context(self, staged, turn_sensitive, on_side_context);
                }

                // Cut off (`max_tokens`, a broken stream) or stopped for a
                // reason Zest does not know: keep what arrived and ask the model
                // to carry on, a few rounds in a row at most.
                Some(reason) => {
                    continuations += 1;
                    if continuations > MAX_CONTINUATIONS {
                        return Err(stopped_after_continuations(reason));
                    }
                    trigger = "continuation";
                    staged.push(Message::user_text(continuation_note(Some(reason))));
                    publish_side_context(self, staged, turn_sensitive, on_side_context);
                }
            }
        }
    }

    fn has_assistant_output(content: &[serde_json::Value]) -> bool {
        content.iter().any(
            |block| match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => block
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty()),
                Some("thinking" | "redacted_thinking" | "reasoning_encrypted") | None => false,
                Some(_) => true,
            },
        )
    }

    /// Return only the tools the selected model advertises support for.
    ///
    /// Provider implementations still own the final wire conversion. This
    /// small gate keeps the agent loop from asking a text-only model to reason
    /// about a function schema it cannot use.
    pub fn tools_for_model(&self) -> Vec<crate::anthropic::types::ToolDef> {
        let supports_tools = self
            .provider
            .models()
            .into_iter()
            .find(|spec| spec.id == self.model)
            .map(|spec| spec.supports_tools)
            .unwrap_or(true);
        if supports_tools {
            self.tools.definitions()
        } else {
            Vec::new()
        }
    }

    /// Return an effort request only when the selected model exposes one.
    ///
    /// `Agent::effort` remains a stable session value for persistence and the
    /// UI, but providers without an effort control must receive `None` rather
    /// than a plausible-looking `high` field that a vendor may reject or
    /// interpret differently.
    /// A consultation Zest starts itself, shown as an ordinary "Ask advisor"
    /// row. Only when it needs no approval right now: the advisor shares the
    /// chat's provider, the user allowed it for the session, or the mode allows
    /// everything. Otherwise it is skipped, and the model can still ask through
    /// the tool, which shows the card.
    async fn harness_consult(
        &self,
        staged: &[Message],
        turn_sensitive: &[String],
        question: &str,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Option<String> {
        let advisor = self
            .advisor
            .as_ref()
            .filter(|advisor| advisor.auto_review())?;
        let target = advisor.approval_target();
        if advisor.needs_approval() {
            let allowed = self.policy.lock().is_ok_and(|policy| {
                matches!(
                    policy.decide(crate::advisor::ADVISOR_TOOL, &target, ToolRisk::Exec, false),
                    PolicyOutcome::Allow
                )
            });
            if !allowed {
                return None;
            }
        }
        let mut sensitive_ids = self.sensitive_tool_ids.clone();
        sensitive_ids.extend(turn_sensitive.iter().cloned());
        let messages = redact_sensitive_staged(staged.to_vec(), &sensitive_ids);
        let id = new_id("advisor");
        on_event(StreamEvent::ToolCallStart {
            name: crate::advisor::ADVISOR_TOOL,
            id: &id,
        });
        let result = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => Err("turn cancelled before the advisor answered".to_string()),
            result = advisor.review(&messages, question) => result,
        };
        let summary = match &result {
            Ok(advice) => advice.trim().chars().take(4_000).collect(),
            Err(error) => error.clone(),
        };
        on_event(StreamEvent::ToolCallResult {
            name: crate::advisor::ADVISOR_TOOL,
            id: &id,
            summary: &summary,
            is_error: result.is_err(),
            path: Some(&target),
            diff: None,
            metadata: None,
        });
        result.ok()
    }

    fn effort_for_model(&self) -> Option<String> {
        let supports_effort = self
            .provider
            .models()
            .into_iter()
            .find(|spec| spec.id == self.model)
            .map(|spec| !spec.efforts.is_empty())
            .unwrap_or(true);
        supports_effort.then(|| self.effort.clone())
    }

    fn check_cancel(cancel: Option<&CancelToken>) -> Result<()> {
        if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
            Err(HarnessError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Run every tool the model asked for, returning one outcome per call **in
    /// call order** regardless of the order they finish in.
    ///
    /// Ungated calls run concurrently. They are independent by construction —
    /// the model issued them all before seeing any result — so serializing them
    /// only ever costs wall-clock, and a one-second `web_search` should not
    /// stall three instant file reads.
    ///
    /// Gated calls stay strictly sequential and run after the concurrent batch.
    /// Two reasons: the user must see one approval card at a time, and two
    /// writes to the same path must never race. Running them last also means a
    /// read in the same batch observes the pre-write file deterministically,
    /// rather than depending on who won.
    async fn execute_tool_calls(
        &self,
        calls: &[crate::anthropic::types::ToolUse],
        history: &[Message],
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> Vec<ToolCallOutcome> {
        let mut slots: Vec<Option<ToolCallOutcome>> = (0..calls.len()).map(|_| None).collect();

        if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
            return slots
                .into_iter()
                .map(|_| ToolCallOutcome::failed("turn cancelled before tool ran", ToolRisk::Read))
                .collect();
        }

        // Prepare once, up front, for every call: preview, path, and pre-image
        // fingerprint must be the same plan that later executes. Preparing the
        // whole batch is also what tells us which calls need a human.
        let mut auto: Vec<(usize, PreparedToolCall)> = Vec::new();
        let mut gated: Vec<(usize, PreparedToolCall)> = Vec::new();
        let mut question: Option<(usize, PreparedToolCall)> = None;
        for (index, call) in calls.iter().enumerate() {
            let prepared = match self.tools.prepare(&call.name, call.input.clone()) {
                Ok(prepared) => prepared,
                Err(message) => {
                    slots[index] = Some(ToolCallOutcome::failed(
                        format!("cannot prepare `{}`: {message}", call.name),
                        ToolRisk::Read,
                    ));
                    continue;
                }
            };

            if let Some(metadata) = prepared.metadata.clone() {
                on_event(StreamEvent::ToolCallUpdate {
                    name: &call.name,
                    id: &call.id,
                    metadata,
                });
            }

            if call.name == ASK_USER_TOOL {
                if question.is_some() {
                    slots[index] = Some(ToolCallOutcome::failed(
                        "ask_user accepts one question at a time",
                        ToolRisk::Read,
                    ));
                } else {
                    question = Some((index, prepared));
                }
            } else if prepared.risk.requires_approval() {
                gated.push((index, prepared));
            } else {
                auto.push((index, prepared));
            }
        }

        // A question controls what the next tool batch should do. Resolve it
        // before ordinary reads or approvals rather than letting a concurrent
        // call run against a decision the user has not made yet.
        if let Some((index, prepared)) = question {
            slots[index] = Some(
                self.run_question_call(&calls[index], prepared, on_event, cancel)
                    .await,
            );
        }

        if !auto.is_empty() {
            let planned: Vec<(usize, ToolRisk, Option<String>, Option<String>)> = auto
                .iter()
                .map(|(i, p)| {
                    (
                        *i,
                        p.risk,
                        (!p.preview.path.is_empty()).then(|| p.preview.path.clone()),
                        (!p.preview.diff.is_empty()).then(|| p.preview.diff.clone()),
                    )
                })
                .collect();
            let running = auto
                .into_iter()
                .map(|(_, prepared)| self.tools.execute_prepared(prepared));

            let finished = tokio::select! {
                biased;
                _ = wait_cancel(cancel) => None,
                results = futures_util::future::join_all(running) => Some(results),
            };

            match finished {
                Some(results) => {
                    for ((index, risk, path, diff), exec) in planned.into_iter().zip(results) {
                        slots[index] = Some(match exec {
                            Ok(outcome) => ToolCallOutcome {
                                body: outcome.body,
                                is_error: false,
                                risk,
                                path,
                                diff,
                                metadata: outcome.metadata,
                                images: outcome.images,
                                summary: outcome.summary,
                                failed: outcome.failed,
                                denied: false,
                            },
                            Err(message) => {
                                let mut failed = ToolCallOutcome::failed(message, risk);
                                failed.path = path;
                                failed.diff = diff;
                                failed
                            }
                        });
                    }
                }
                None => {
                    for (index, risk, _, _) in planned {
                        slots[index] = Some(ToolCallOutcome::failed(
                            "turn cancelled before tool finished",
                            risk,
                        ));
                    }
                }
            }
        }

        // Prepare snapshots the file once for the whole batch. After the first
        // write to a path lands, later prepared calls for that same path still
        // hold the old BLAKE3 — they have to be built again against the file
        // the previous write left behind, or commit aborts as a stale approval.
        let mut dirty_paths = HashSet::new();
        for (index, mut prepared) in gated {
            if should_reprepare(&prepared, &dirty_paths) {
                match self
                    .tools
                    .prepare(&calls[index].name, calls[index].input.clone())
                {
                    Ok(fresh) => {
                        if let Some(metadata) = fresh.metadata.clone() {
                            on_event(StreamEvent::ToolCallUpdate {
                                name: &calls[index].name,
                                id: &calls[index].id,
                                metadata,
                            });
                        }
                        prepared = fresh;
                    }
                    Err(message) => {
                        slots[index] = Some(ToolCallOutcome::failed(
                            format!("cannot prepare `{}`: {message}", calls[index].name),
                            prepared.risk,
                        ));
                        continue;
                    }
                }
            }
            let touched: Vec<String> = prepared
                .touched_paths()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let outcome = self
                .run_gated_call(&calls[index], prepared, history, on_event, cancel)
                .await;
            if !outcome.is_error {
                for path in touched {
                    if !path.is_empty() {
                        dirty_paths.insert(path);
                    }
                }
            }
            slots[index] = Some(outcome);
        }

        slots
            .into_iter()
            .enumerate()
            .map(|(index, slot)| {
                slot.unwrap_or_else(|| {
                    ToolCallOutcome::failed(
                        format!(
                            "internal error: no outcome recorded for `{}`",
                            calls[index].name
                        ),
                        ToolRisk::Read,
                    )
                })
            })
            .collect()
    }

    /// One interactive question: reserve the waiter, notify the front-end,
    /// then turn the answer into the ordinary model-visible tool result.
    /// Ask the user whether a model that keeps repeating one call may go on.
    /// Without an interactive front-end the answer is no.
    async fn confirm_repeated_call(
        &self,
        call: &crate::anthropic::types::ToolUse,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> bool {
        let request = crate::tools::QuestionRequest {
            question_id: new_id("question"),
            tool_call_id: call.id.clone(),
            prompt: format!(
                "The model called `{}` with the same input {REPEATED_CALL_LIMIT} times in a \
                 row and may be stuck. Let it keep going?",
                call.name
            ),
            choices: vec![KEEP_GOING.into(), STOP_TURN.into()],
            multiple: false,
            placeholder: None,
        };
        self.questioner.prepare(&request.question_id).await;
        on_event(StreamEvent::QuestionNeeded {
            question_id: request.question_id.clone(),
            tool_call_id: request.tool_call_id.clone(),
            prompt: request.prompt.clone(),
            choices: request.choices.clone(),
            multiple: false,
            placeholder: None,
        });
        let answer = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => Err("turn cancelled".to_string()),
            answer = self.questioner.answer(&request) => answer,
        };
        matches!(answer, Ok(answer) if answer.trim() == KEEP_GOING)
    }

    async fn run_question_call(
        &self,
        call: &crate::anthropic::types::ToolUse,
        prepared: PreparedToolCall,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> ToolCallOutcome {
        if cancel.map(|token| token.is_cancelled()).unwrap_or(false) {
            return ToolCallOutcome::failed(
                "turn cancelled before waiting for an answer",
                ToolRisk::Read,
            );
        }

        let input = match prepared.plain_input() {
            Some(input) => input,
            None => {
                return ToolCallOutcome::failed(
                    "internal error: ask_user prepared kind mismatch",
                    ToolRisk::Read,
                )
            }
        };
        let question_id = new_id("question");
        let request = match parse_question_input(input, &question_id, &call.id) {
            Ok(request) => request,
            Err(message) => return ToolCallOutcome::failed(message, ToolRisk::Read),
        };

        self.questioner.prepare(&question_id).await;
        on_event(StreamEvent::QuestionNeeded {
            question_id: request.question_id.clone(),
            tool_call_id: request.tool_call_id.clone(),
            prompt: request.prompt.clone(),
            choices: request.choices.clone(),
            multiple: request.multiple,
            placeholder: request.placeholder.clone(),
        });

        let answer = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => Err("turn cancelled while waiting for an answer".into()),
            result = self.questioner.answer(&request) => result,
        };

        match answer {
            Ok(answer) if !answer.trim().is_empty() => ToolCallOutcome {
                body: answer,
                is_error: false,
                risk: ToolRisk::Read,
                path: None,
                diff: None,
                metadata: None,
                images: Vec::new(),
                summary: None,
                failed: false,
                denied: false,
            },
            Ok(_) => ToolCallOutcome::failed("the user submitted an empty answer", ToolRisk::Read),
            Err(message) => ToolCallOutcome::failed(message, ToolRisk::Read),
        }
    }

    /// Claude-style Auto for a provider that opts in: its own model reviews a
    /// command or browser action that would otherwise ask, and a plain `ALLOW`
    /// runs it. Any other reply, an error or a slow review asks the person.
    /// Sensitive reads always ask.
    async fn auto_review_allows(
        &self,
        call: &crate::anthropic::types::ToolUse,
        prepared: &PreparedToolCall,
        history: &[Message],
        cancel: Option<&CancelToken>,
    ) -> bool {
        let auto = self
            .policy
            .lock()
            .is_ok_and(|policy| policy.mode() == ApprovalMode::Auto);
        if !auto || prepared.risk != ToolRisk::Exec || !self.provider.reviews_auto_approvals() {
            return false;
        }
        let request = crate::auto_review::request(
            &self.model,
            history,
            &call.name,
            &prepared.preview.path,
            &prepared.preview.summary,
        );
        let mut sink = |_event: StreamEvent<'_>| {};
        let reply = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => return false,
            reply = tokio::time::timeout(
                crate::auto_review::TIMEOUT,
                self.provider.stream_turn(&request, &mut sink),
            ) => reply,
        };
        let Ok(Ok(completion)) = reply else {
            return false;
        };
        if let Some(ledger) = &self.ledger {
            if let Ok(mut ledger) = ledger.lock() {
                ledger.record(self.provider.id(), &self.model, &completion);
            }
        }
        crate::auto_review::allows(&completion)
    }

    /// One approval-gated call: prompt, wait, then execute if allowed.
    async fn run_gated_call(
        &self,
        call: &crate::anthropic::types::ToolUse,
        prepared: PreparedToolCall,
        history: &[Message],
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        cancel: Option<&CancelToken>,
    ) -> ToolCallOutcome {
        if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
            return ToolCallOutcome::failed("turn cancelled before tool ran", prepared.risk);
        }

        let risk = prepared.risk;
        // The target is what the user was actually shown — a file path, or the
        // command line itself — so a session grant covers exactly that.
        let target = prepared.preview.path.clone();

        let outcome = match self.policy.lock() {
            Ok(policy) => policy.decide(&call.name, &target, risk, prepared.auto_eligible),
            // A poisoned lock must not become an open door.
            Err(_) => PolicyOutcome::Ask,
        };

        match outcome {
            PolicyOutcome::Allow => return self.run_prepared(prepared, risk, cancel).await,
            PolicyOutcome::Block(reason) => return ToolCallOutcome::failed(reason, risk),
            PolicyOutcome::Ask => {
                if self
                    .auto_review_allows(call, &prepared, history, cancel)
                    .await
                {
                    return self.run_prepared(prepared, risk, cancel).await;
                }
            }
        }

        {
            let mut preview = prepared.preview.clone();
            // Hide sensitive diffs/summaries from durable UI cards.
            if risk == ToolRisk::Sensitive {
                preview.diff.clear();
                if preview.summary.is_empty() {
                    preview.summary = format!("Access sensitive path {}", preview.path);
                }
            }
            let approval_id = new_id("approval");
            // Register the waiter before the UI sees the event.
            self.approver.prepare(&approval_id).await;

            on_event(StreamEvent::ApprovalNeeded {
                approval_id: approval_id.clone(),
                tool_name: call.name.clone(),
                tool_call_id: call.id.clone(),
                risk,
                path: preview.path.clone(),
                summary: preview.summary.clone(),
                diff: preview.diff.clone(),
            });

            let summary_for_deny = preview.summary.clone();
            let request = ApprovalRequest {
                approval_id,
                tool_name: call.name.clone(),
                tool_call_id: call.id.clone(),
                risk,
                preview,
            };

            let decision = tokio::select! {
                biased;
                _ = wait_cancel(cancel) => ApprovalDecision::Deny,
                d = self.approver.decide(&request) => d,
            };

            match decision {
                ApprovalDecision::AllowOnce => {}
                ApprovalDecision::AllowSession => {
                    // Record against the exact target that was on the card;
                    // sensitive secret files remain strictly per-call.
                    if risk != ToolRisk::Sensitive {
                        if let Ok(mut policy) = self.policy.lock() {
                            policy.trust(&call.name, &target);
                        }
                    }
                }
                ApprovalDecision::Deny => {
                    if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
                        return ToolCallOutcome::failed("turn cancelled during approval", risk);
                    }
                    return ToolCallOutcome::denied(
                        denial_message(&call.name, &summary_for_deny, self.approver.attended()),
                        risk,
                    );
                }
            }

            if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
                return ToolCallOutcome::failed("turn cancelled during approval", risk);
            }
        }

        self.run_prepared(prepared, risk, cancel).await
    }

    /// Execute an approved call, racing the cancel token.
    async fn run_prepared(
        &self,
        prepared: PreparedToolCall,
        risk: ToolRisk,
        cancel: Option<&CancelToken>,
    ) -> ToolCallOutcome {
        let path = (!prepared.preview.path.is_empty()).then(|| prepared.preview.path.clone());
        let diff = (!prepared.preview.diff.is_empty()).then(|| prepared.preview.diff.clone());
        let exec = tokio::select! {
            biased;
            _ = wait_cancel(cancel) => {
                return ToolCallOutcome::failed("turn cancelled before tool finished", risk);
            }
            result = self.tools.execute_prepared(prepared) => result,
        };

        match exec {
            Ok(outcome) => ToolCallOutcome {
                body: outcome.body,
                is_error: false,
                risk,
                path,
                diff,
                metadata: outcome.metadata,
                images: outcome.images,
                summary: outcome.summary,
                failed: outcome.failed,
                denied: false,
            },
            Err(message) => {
                let mut failed = ToolCallOutcome::failed(message, risk);
                failed.path = path;
                failed.diff = diff;
                failed
            }
        }
    }
}

/// One tool call's result, kept beside the risk that produced it so the caller
/// can decide about redaction and UI summaries without re-querying the registry.
struct ToolCallOutcome {
    body: String,
    is_error: bool,
    risk: ToolRisk,
    path: Option<String>,
    diff: Option<String>,
    metadata: Option<crate::tools::ToolMetadata>,
    images: Vec<crate::tools::outcome::ToolImage>,
    /// Replaces the one-line digest of `body` in the UI when the tool set one.
    summary: Option<String>,
    /// The tool ran, but what it ran failed (a non-zero exit).
    failed: bool,
    /// The approver refused the call: a user said no, or nobody was there to
    /// ask.
    denied: bool,
}

fn should_reprepare(prepared: &PreparedToolCall, dirty_paths: &HashSet<String>) -> bool {
    prepared
        .touched_paths()
        .into_iter()
        .any(|path| !path.is_empty() && dirty_paths.contains(path))
}

impl ToolCallOutcome {
    fn failed(body: impl Into<String>, risk: ToolRisk) -> Self {
        Self {
            body: body.into(),
            is_error: true,
            risk,
            path: None,
            diff: None,
            metadata: None,
            images: Vec::new(),
            summary: None,
            failed: false,
            denied: false,
        }
    }

    fn denied(body: impl Into<String>, risk: ToolRisk) -> Self {
        Self {
            denied: true,
            ..Self::failed(body, risk)
        }
    }
}

/// What the model is told when the approver refused `tool`. An unattended run
/// has nobody to ask, so it must not read as a person's decision the model
/// could wait out or ask about again.
fn denial_message(tool: &str, summary: &str, attended: bool) -> String {
    if attended {
        format!("user denied permission to run `{tool}` ({summary})")
    } else {
        format!(
            "`{tool}` was not run ({summary}): this run is unattended, so nothing that needs \
             approval can run. Only allowlisted inspection and check commands run here. Carry \
             on without it, and say in your report what you could not do."
        )
    }
}

fn tool_result_with_images(
    id: &str,
    body: &str,
    is_error: bool,
    images: &[crate::tools::outcome::ToolImage],
    supports_vision: bool,
) -> serde_json::Value {
    if images.is_empty() {
        return tool_result(id, body, is_error);
    }
    if !supports_vision {
        return tool_result(id, &format!("{body}\nScreenshot captured, but this selected model is not declared vision-capable; pixels were not sent."), is_error);
    }
    let mut content = vec![serde_json::json!({"type":"text","text":body})];
    content.extend(
        images
            .iter()
            .map(crate::tools::outcome::ToolImage::content_block),
    );
    serde_json::json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":is_error})
}

/// Short one-line preview for UI / CLI tool result markers.
/// Which model a turn is billed to.
///
/// The requested name, unless the endpoint served something genuinely different.
///
/// Not simply `served_model`: providers routinely answer an alias with its dated
/// build, and billing those apart would split one model across two ledger rows
/// while leaving both unmatched by a price book keyed on the alias. `models_agree`
/// already draws that line for the substitution warning, so accounting draws it
/// the same way — one rule, one place. A real substitution does bill to what ran,
/// because that is what spent the money.
pub(crate) fn billed_model<'a>(requested: &'a str, served: Option<&'a str>) -> &'a str {
    match served {
        Some(served) if !models_agree(requested, served) => served,
        _ => requested,
    }
}

/// Whether a served model name is the one that was requested.
///
/// Deliberately loose. Providers routinely answer with a more specific name than
/// the alias you asked for — `claude-opus-5` is served by `claude-opus-5-<date>`,
/// and gateways append their own suffixes. Treating that as a substitution would
/// fire a warning on every healthy turn, which would train people to ignore the
/// one that matters. So one name containing the other counts as agreement, and
/// only a genuinely different family is reported.
fn models_agree(requested: &str, served: &str) -> bool {
    let requested = comparable_model_name(requested);
    let served = comparable_model_name(served);
    if requested.is_empty() || served.is_empty() {
        return true;
    }
    requested == served || served.starts_with(&requested) || requested.starts_with(&served)
}

/// Some OpenAI-compatible endpoints report a stable short alias in the
/// response even when the request used the vendor's versioned id. Keep those
/// aliases together for substitution warnings and billing; otherwise every
/// successful DeepSeek Flash turn looks like a silent model downgrade.
///
/// DeepSeek retired V4 Flash and routes its name to V4.1 Flash, which the API
/// calls `deepseek-flash`; configs written before that still request
/// `deepseek-v4-flash`, and a gateway may report the versioned name.
fn comparable_model_name(model: &str) -> String {
    let normalized = model.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "deepseek-v4-flash" | "deepseek-v4.1-flash" => "deepseek-flash".into(),
        _ => normalized,
    }
}

fn summarize_tool_body(body: &str) -> String {
    const MAX: usize = 160;
    let flat: String = body
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= MAX {
        return flat;
    }
    let truncated: String = flat.chars().take(MAX.saturating_sub(1)).collect();
    format!("{truncated}…")
}

/// Character-based section estimates are diagnostic only. Provider usage is
/// retained separately, and no cached billing tokens are allocated to a
/// section when the provider does not expose that mapping.
pub(crate) fn request_source_estimates(request: &TurnRequest) -> RequestSourceEstimates {
    use crate::context_budget::{chars_to_tok, system_tokens, tool_schema_tokens};

    let system_text = request
        .system
        .as_ref()
        .map(|system| system.cacheable.as_str())
        .unwrap_or_default();
    // Only the headings `prompt::compose_system_with_docs` itself writes, and
    // only in the order it writes them, move the boundary. Project docs and
    // skill bodies are pasted verbatim and full of their own `# ` lines.
    const SECTIONS: [(&str, &str); 5] = [
        ("Project instructions", "project"),
        ("Operating rules", "system"),
        ("Project documentation", "project"),
        ("Available skills", "skills"),
        ("Skill details", "skills"),
    ];
    let mut section = "system";
    let mut next_section = 0usize;
    let mut project_chars = 0u64;
    let mut skill_chars = 0u64;
    for line in system_text.split_inclusive('\n') {
        if let Some(heading) = line.strip_prefix("# ") {
            let heading = heading.trim();
            if let Some(offset) = SECTIONS[next_section..]
                .iter()
                .position(|(name, _)| *name == heading)
            {
                section = SECTIONS[next_section + offset].1;
                next_section += offset + 1;
            }
        }
        match section {
            "project" => project_chars = project_chars.saturating_add(line.chars().count() as u64),
            "skills" => skill_chars = skill_chars.saturating_add(line.chars().count() as u64),
            _ => {}
        }
    }
    let project_context_tokens = chars_to_tok(project_chars);
    let skill_context_tokens = chars_to_tok(skill_chars);
    let full_system_tokens = system_tokens(request.system.as_ref());
    let mut estimates = RequestSourceEstimates {
        system_tokens: full_system_tokens
            .saturating_sub(project_context_tokens)
            .saturating_sub(skill_context_tokens),
        project_context_tokens,
        skill_context_tokens,
        tools_tokens: tool_schema_tokens(&request.tools),
        ..Default::default()
    };
    for message in &request.messages {
        let mut user_chars = 0u64;
        let mut history_chars = 0u64;
        let mut tool_output_chars = 0u64;
        for block in &message.content {
            let chars = block.to_string().chars().count() as u64;
            if block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result") {
                tool_output_chars = tool_output_chars.saturating_add(chars);
            } else if message.role == "user" {
                user_chars = user_chars.saturating_add(chars);
            } else {
                history_chars = history_chars.saturating_add(chars);
            }
        }
        estimates.user_tokens = estimates
            .user_tokens
            .saturating_add(chars_to_tok(user_chars));
        estimates.history_tokens = estimates
            .history_tokens
            .saturating_add(chars_to_tok(history_chars));
        estimates.tool_output_tokens = estimates
            .tool_output_tokens
            .saturating_add(chars_to_tok(tool_output_chars));
    }
    estimates
}

pub(crate) fn task_request_usage(
    kind: &str,
    provider_id: &str,
    request: &TurnRequest,
    elapsed_ms: u64,
    completion: Option<&Completion>,
) -> TaskRequestUsage {
    let available = completion.is_some_and(|completion| completion.usage_available);
    let usage = completion.map(|completion| &completion.usage);
    TaskRequestUsage {
        kind: kind.into(),
        provider_id: provider_id.into(),
        requested_model: request.model.clone(),
        served_model: completion.and_then(|completion| completion.served_model.clone()),
        elapsed_ms,
        usage_available: available,
        failed: completion.is_none(),
        input_tokens: if available {
            usage.map_or(0, |usage| usage.input_tokens as u64)
        } else {
            0
        },
        output_tokens: if available {
            usage.map_or(0, |usage| usage.output_tokens as u64)
        } else {
            0
        },
        cache_write_tokens: if available {
            usage.map_or(0, |usage| usage.cache_creation_input_tokens as u64)
        } else {
            0
        },
        cache_read_tokens: if available {
            usage.map_or(0, |usage| usage.cache_read_input_tokens as u64)
        } else {
            0
        },
        source_estimates: request_source_estimates(request),
        trigger: None,
        stop_reason: completion.and_then(|completion| completion.stop_reason.clone()),
    }
}

/// [`task_request_usage`] for a round of the agent loop, labelled with why
/// the loop made it.
fn loop_request_usage(
    provider_id: &str,
    request: &TurnRequest,
    elapsed_ms: u64,
    completion: Option<&Completion>,
    trigger: &str,
) -> TaskRequestUsage {
    TaskRequestUsage {
        trigger: Some(trigger.to_string()),
        ..task_request_usage("agent", provider_id, request, elapsed_ms, completion)
    }
}

/// Output budget for a checkpoint, capped by `Agent::max_tokens` and by an
/// eighth of the context window.
const CHECKPOINT_MAX_TOKENS: u32 = 16_000;

const CHECKPOINT_REQUEST: &str = "Create a concise context checkpoint for the next coding \
    turn. Preserve the user's goals, decisions, constraints, files changed, unfinished work, \
    and important tool findings. If a request is still being worked on, say what it is, what \
    has been done so far, and the next step. Do not invent facts. Return only the checkpoint, \
    with compact headings.";

const MID_TURN_CHECKPOINT_NOTE: &str = "[Zest: the conversation was compacted to fit the \
    context window while this turn was running. Continue the current task from the \
    checkpoint above.]";

/// The two messages a summarized history becomes.
fn checkpoint_messages(summary: &str) -> Vec<Message> {
    vec![
        Message::user_text(
            "[Zest context checkpoint] The earlier conversation is represented by the ".to_string()
                + "assistant checkpoint that follows. Use it as working context.",
        ),
        Message::assistant(vec![serde_json::json!({
            "type": "text",
            "text": summary,
        })]),
    ]
}

/// Make the history sent to the summarizer fit `budget` tokens.
///
/// Every long tool result is shortened first, the recent ones too: the
/// checkpoint needs what they found, not every line. If that is still too
/// long, the oldest exchanges are left out, always cutting at a user message
/// that is not a tool result so no call loses its result.
fn fit_history_for_checkpoint(mut messages: Vec<Message>, budget: u64) -> Vec<Message> {
    use crate::context_budget::conversation_tokens;
    if conversation_tokens(&messages) <= budget {
        return messages;
    }
    crate::prune::prune_tool_results(&mut messages, 0);
    let mut dropped = false;
    while conversation_tokens(&messages) > budget {
        let next = messages.iter().skip(1).position(|message| {
            message.role == "user"
                && !message.content.iter().any(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                })
        });
        let Some(next) = next else { break };
        messages.drain(..=next);
        dropped = true;
    }
    if dropped {
        messages.insert(
            0,
            Message::user_text(
                "[Zest: the oldest part of the conversation was left out to fit the context \
                 window.]",
            ),
        );
    }
    messages
}

const KEEP_GOING: &str = "Keep going";
const STOP_TURN: &str = "Stop the turn";

/// The note that ends a turn at its step limit: one last round, no tools.
fn step_limit_note(max_steps: u32) -> String {
    format!(
        "[Zest: this turn has reached its limit of {max_steps} steps. Do not call any more \
         tools. Summarize what you did, what is left, and how to continue.]"
    )
}

/// Counts how many times in a row the model has made the same tool call.
#[derive(Default)]
struct RepeatTracker {
    last: Option<(String, serde_json::Value)>,
    count: u32,
}

impl RepeatTracker {
    /// Feed one round's calls in order. Returns the call that made
    /// [`REPEATED_CALL_LIMIT`] identical calls in a row, across rounds (a
    /// call repeated within one batch counts once), and starts counting
    /// again from zero so a user who lets it go on is asked again only after
    /// as many more.
    fn observe<'c>(
        &mut self,
        calls: impl IntoIterator<Item = &'c crate::anthropic::types::ToolUse>,
    ) -> Option<&'c crate::anthropic::types::ToolUse> {
        let mut hit = None;
        let mut previous_in_round: Option<&crate::anthropic::types::ToolUse> = None;
        for call in calls {
            // One batch asking for the same call several times is one step.
            if previous_in_round.is_some_and(|p| p.name == call.name && p.input == call.input) {
                continue;
            }
            previous_in_round = Some(call);
            let same = self
                .last
                .as_ref()
                .is_some_and(|(name, input)| *name == call.name && *input == call.input);
            if same {
                self.count += 1;
            } else {
                self.last = Some((call.name.clone(), call.input.clone()));
                self.count = 1;
            }
            if self.count >= REPEATED_CALL_LIMIT && hit.is_none() {
                hit = Some(call);
                self.count = 0;
            }
        }
        hit
    }
}

/// Wire history a turn has built so far, kept outside the step loop so a
/// failed or cancelled turn can still commit it.
struct TurnProgress {
    staged: Vec<Message>,
    /// Tool-use ids whose results must be redacted from durable history.
    sensitive: Vec<String>,
    /// The latest completed provider round's usage.
    last_usage: Option<Usage>,
}

/// The note that closes an interrupted turn in wire history, so the next turn
/// knows the work above it stopped part-way.
fn interrupted_turn_note(error: &HarnessError) -> String {
    let reason = match error {
        HarnessError::Cancelled => "the user stopped it".to_string(),
        other => format!("it failed ({})", other.turn_message().trim_end_matches('.')),
    };
    format!(
        "[Zest: this turn was interrupted because {reason}. The tool calls and results above \
         really happened and any file changes they made are still in place. Do not assume \
         unfinished steps were done; wait for the user's next message.]"
    )
}

fn publish_side_context(
    agent: &Agent,
    messages: &[Message],
    extra_sensitive_ids: &[String],
    callback: &mut Option<&mut (dyn FnMut(crate::btw::SideConversation) + Send)>,
) {
    let Some(callback) = callback.as_deref_mut() else {
        return;
    };
    callback(
        agent
            .side_conversation_with_messages(messages.to_vec(), extra_sensitive_ids)
            .without_provider_session(),
    );
}

fn redact_sensitive_staged(messages: Vec<Message>, sensitive_ids: &[String]) -> Vec<Message> {
    let mut sensitive_ids: HashSet<String> = sensitive_ids.iter().cloned().collect();
    // Older saved chats redacted results but retained the original arguments.
    // Their result marker preserves the sensitivity even after live IDs are lost.
    for block in messages.iter().flat_map(|message| &message.content) {
        if block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
            && block.get("content").and_then(serde_json::Value::as_str)
                == Some(REDACTED_SENSITIVE_RESULT)
        {
            if let Some(id) = block.get("tool_use_id").and_then(serde_json::Value::as_str) {
                sensitive_ids.insert(id.to_owned());
            }
        }
    }
    if sensitive_ids.is_empty() {
        return messages;
    }
    let mut out = messages;
    for msg in &mut out {
        for block in &mut msg.content {
            let (id_field, content_field) =
                match block.get("type").and_then(serde_json::Value::as_str) {
                    Some("tool_use") => ("id", "input"),
                    Some("tool_result") => ("tool_use_id", "content"),
                    _ => continue,
                };
            let id = block.get(id_field).and_then(|v| v.as_str()).unwrap_or("");
            if sensitive_ids.contains(id) {
                block[content_field] = if content_field == "input" {
                    serde_json::json!({"redacted": "sensitive tool arguments omitted from shared history"})
                } else {
                    serde_json::Value::String(REDACTED_SENSITIVE_RESULT.into())
                };
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "agent_resilience_tests.rs"]
mod resilience_tests;

#[cfg(test)]
mod billing_tests {
    use super::billed_model;

    #[test]
    fn a_dated_build_bills_to_the_alias_that_was_asked_for() {
        // Otherwise one model becomes two ledger rows, and neither matches a
        // price book keyed on the alias.
        assert_eq!(
            billed_model("claude-opus-5", Some("claude-opus-5-20260101")),
            "claude-opus-5"
        );
        assert_eq!(
            billed_model("gpt-5.6-sol", Some("gpt-5.6-sol")),
            "gpt-5.6-sol"
        );
    }

    #[test]
    fn a_real_substitution_bills_to_what_actually_ran() {
        assert_eq!(
            billed_model("claude-opus-5", Some("claude-haiku-4-5")),
            "claude-haiku-4-5"
        );
    }

    #[test]
    fn a_silent_endpoint_bills_to_the_request() {
        assert_eq!(billed_model("gpt-5.6-sol", None), "gpt-5.6-sol");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::types::Usage;
    use crate::auth::AuthStatus;
    use crate::provider::Completion;
    use crate::provider::ModelSpec;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[test]
    fn empty_provider_responses_are_not_assistant_output() {
        assert!(!Agent::has_assistant_output(&[]));
        assert!(!Agent::has_assistant_output(&[json!({
            "type": "reasoning_encrypted", "id": "rs_1", "data": "opaque"
        })]));
        assert!(!Agent::has_assistant_output(&[json!({
            "type": "text",
            "text": "  "
        })]));
        assert!(Agent::has_assistant_output(&[json!({
            "type": "text",
            "text": "answer"
        })]));
        assert!(Agent::has_assistant_output(&[json!({"type":"tool_use"})]));
        assert!(Agent::has_assistant_output(&[
            json!({"type":"server_tool_use"})
        ]));
    }

    struct FakeProvider {
        calls: AtomicUsize,
        fail_after: Option<usize>,
        stop: &'static str,
    }

    struct HtmlFixtureProvider(AtomicUsize);

    #[async_trait]
    impl Provider for HtmlFixtureProvider {
        fn id(&self) -> &str {
            "html-fixture"
        }
        fn default_model(&self) -> &str {
            "vision-fixture"
        }
        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }
        fn models(&self) -> Vec<ModelSpec> {
            vec![ModelSpec {
                id: self.default_model().into(),
                efforts: Vec::new(),
                context_window: 200_000,
                supports_tools: true,
                supports_vision: true,
                resolves_to: None,
                needs_cli: None,
            }]
        }
        async fn stream_turn(
            &self,
            req: &TurnRequest,
            _: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let round = self.0.fetch_add(1, AtomicOrdering::SeqCst);
            let content = match round {
                0 => vec![
                    json!({"type":"tool_use","id":"preview","name":"html_preview","input":{"title":"Counter","html":"<button>Broken</button><script>throw new Error('fixture-preview-error')</script>"}}),
                ],
                1 => {
                    let result = req
                        .messages
                        .last()
                        .unwrap()
                        .content
                        .iter()
                        .find(|b| b["tool_use_id"] == "preview")
                        .unwrap();
                    assert_eq!(result["is_error"], false, "preview failed: {result}");
                    assert!(result["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("fixture-preview-error"));
                    let pixels = &result["content"][1];
                    assert_eq!(pixels["type"], "image");
                    assert_eq!(pixels["source"]["media_type"], "image/png");
                    assert!(pixels["source"]["data"].as_str().unwrap().len() > 1000);
                    vec![
                        json!({"type":"tool_use","id":"render","name":"html_render","input":{"title":"Fixed counter","html":"<button onclick=\"this.textContent=Number(this.textContent)+1\">0</button>"}}),
                    ]
                }
                2 => {
                    assert_eq!(
                        req.messages.last().unwrap().content[0]["tool_use_id"],
                        "render"
                    );
                    vec![
                        json!({"type":"text","text":"Published the corrected interactive counter."}),
                    ]
                }
                _ => panic!("unexpected fixture round"),
            };
            Ok(Completion {
                content,
                stop_reason: Some(if round < 2 { "tool_use" } else { "end_turn" }.into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    #[tokio::test]
    #[ignore = "requires installed Chromium/Edge; no provider credentials or paid calls"]
    async fn html_agent_preview_receives_pixels_corrects_and_publishes_end_to_end() {
        let provider = Arc::new(HtmlFixtureProvider(AtomicUsize::new(0)));
        let mut tools = ToolRegistry::new();
        crate::tools::html::register_html_tools(&mut tools, true);
        let policy = Arc::new(Mutex::new(ApprovalPolicy::new(
            crate::tools::approval::ApprovalMode::Bypass,
        )));
        let mut agent = Agent::new(provider.clone(), tools).with_policy(policy);
        let mut published = None;
        agent
            .send(
                "Build an interactive counter; preview it, correct errors, and publish",
                &mut |event| {
                    if let StreamEvent::ToolCallResult {
                        metadata: Some(crate::tools::ToolMetadata::HtmlDocument { title, html }),
                        ..
                    } = event
                    {
                        published = Some((title, html));
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(provider.0.load(AtomicOrdering::SeqCst), 3);
        let (title, html) = published.unwrap();
        assert_eq!(title, "Fixed counter");
        assert!(html.contains("onclick"));
        assert!(agent
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| b["tool_use_id"] == "preview" && b["content"][1]["type"] == "image"));
    }

    #[tokio::test]
    #[ignore = "requires installed Chromium/Edge; no provider credentials or paid calls"]
    async fn html_agent_preview_session_grant_does_not_execute_a_changed_document() {
        struct SessionApprover(AtomicUsize);
        #[async_trait]
        impl Approver for SessionApprover {
            async fn decide(&self, _: &ApprovalRequest) -> ApprovalDecision {
                if self.0.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    ApprovalDecision::AllowSession
                } else {
                    ApprovalDecision::Deny
                }
            }
        }

        let provider = Arc::new(RefusingProvider {
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let approver = Arc::new(SessionApprover(AtomicUsize::new(0)));
        let mut tools = ToolRegistry::new();
        crate::tools::html::register_html_tools(&mut tools, true);
        let agent = Agent::new(provider, tools).with_approver(approver.clone());
        let mut cards = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ApprovalNeeded { path, .. } = event {
                cards.push(path);
            }
        };
        for (index, source) in [
            "<button>1</button>",
            "<button>1</button>",
            "<button>2</button>",
        ]
        .into_iter()
        .enumerate()
        {
            let call = crate::anthropic::types::ToolUse {
                id: format!("preview-{index}"),
                name: "html_preview".into(),
                input: json!({"title":"Counter","html":source}),
            };
            let prepared = agent.tools.prepare(&call.name, call.input.clone()).unwrap();
            let result = agent
                .run_gated_call(&call, prepared, &[], &mut sink, None)
                .await;
            if index < 2 {
                assert!(!result.is_error, "{}", result.body);
                assert_eq!(result.images.len(), 1);
            } else {
                assert!(result.is_error);
                assert_eq!(result.body, "user denied permission to run `html_preview` (html_preview: Counter (18 bytes; offline))");
                assert_eq!(result.images.len(), 0);
            }
        }
        assert_eq!(approver.0.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(cards.len(), 2);
        assert_ne!(cards[0], cards[1]);
    }

    #[test]
    fn screenshot_feedback_preserves_text_shape_and_reports_nonvision_models() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZpVYAAAAASUVORK5CYII=";
        let image = crate::tools::outcome::ToolImage::png(png.into()).unwrap();
        assert_eq!(
            tool_result_with_images("c", "text", false, &[], true),
            tool_result("c", "text", false)
        );
        let result =
            tool_result_with_images("c", "text", false, std::slice::from_ref(&image), false);
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("pixels were not sent"));
        let result = tool_result_with_images("c", "text", false, &[image], true);
        assert_eq!(result["content"][1]["source"]["data"], png);
    }

    #[tokio::test]
    async fn host_run_identity_is_consumed_by_only_one_submission() {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: None,
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new()).with_ledger(ledger.clone());
        agent.set_next_run_id("run-host");
        agent.send("first", &mut |_| {}).await.unwrap();
        agent.send("second", &mut |_| {}).await.unwrap();
        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks()[0].run_id.as_deref(), Some("run-host"));
        assert_ne!(ledger.tasks()[1].run_id.as_deref(), Some("run-host"));
        assert_ne!(ledger.tasks()[0].task_id, ledger.tasks()[1].task_id);
    }

    struct PendingFirstProvider(FakeProvider);

    #[async_trait]
    impl Provider for PendingFirstProvider {
        fn id(&self) -> &str {
            self.0.id()
        }
        fn default_model(&self) -> &str {
            self.0.default_model()
        }
        fn auth_status(&self) -> AuthStatus {
            self.0.auth_status()
        }

        async fn stream_turn(
            &self,
            req: &TurnRequest,
            on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            if self.0.calls.load(AtomicOrdering::SeqCst) == 0 {
                self.0.calls.fetch_add(1, AtomicOrdering::SeqCst);
                std::future::pending::<()>().await;
            }
            self.0.stream_turn(req, on_event).await
        }
    }

    #[tokio::test]
    async fn preparing_side_question_does_not_inherit_a_dropped_turn() {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider = Arc::new(PendingFirstProvider(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: None,
            stop: "end_turn",
        }));
        let mut agent = Agent::new(provider, ToolRegistry::new()).with_ledger(ledger.clone());
        let mut sink = |_event: StreamEvent<'_>| {};
        agent.set_next_run_id("run-aborted");
        {
            let mut turn = Box::pin(agent.send("interrupted", &mut sink));
            assert!(futures_util::poll!(turn.as_mut()).is_pending());
        }
        assert_eq!(ledger.lock().unwrap().tasks()[0].status, "cancelled");
        agent.set_next_run_id("run-next");
        let mut side = agent.side_conversation();
        side.send("question while preparing", &CancelToken::new(), &mut sink)
            .await
            .unwrap();
        agent.send("next submission", &mut sink).await.unwrap();
        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks()[1].run_id.as_deref(), Some("run-next"));
        assert_eq!(ledger.tasks()[1].parent_task_id, None);
        assert_eq!(ledger.tasks()[2].run_id.as_deref(), Some("run-next"));
        assert_ne!(ledger.tasks()[0].run_id, ledger.tasks()[1].run_id);
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn default_model(&self) -> &str {
            "fake-model"
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if self.fail_after == Some(n) {
                return Err(HarnessError::Other("provider boom".into()));
            }
            on_event(StreamEvent::Text("hi"));
            Ok(Completion {
                content: vec![json!({ "type": "text", "text": "hi" })],
                stop_reason: Some(self.stop.into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    /// A provider that hands back session `thread-1`, fails its second turn
    /// with `failure`, and records the session each request carried.
    struct SessionProvider {
        owns_loop: bool,
        failure: fn() -> HarnessError,
        seen: Arc<Mutex<Vec<Option<ProviderSessionRef>>>>,
    }

    #[async_trait]
    impl Provider for SessionProvider {
        fn id(&self) -> &str {
            "session-test"
        }

        fn default_model(&self) -> &str {
            "fake-model"
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        fn owns_agent_loop(&self) -> bool {
            self.owns_loop
        }

        async fn stream_turn(
            &self,
            req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let turn = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(req.provider_session.clone());
                seen.len()
            };
            if turn == 2 {
                return Err((self.failure)());
            }
            Ok(Completion {
                content: vec![json!({ "type": "text", "text": "done" })],
                stop_reason: Some("end_turn".into()),
                usage: Usage::default(),
                usage_available: false,
                limits: None,
                served_model: None,
                provider_session: Some(ProviderSessionRef::CodexAppServer {
                    thread_id: "thread-1".into(),
                }),
            })
        }
    }

    /// Runs three turns with the second one failing, and returns the session
    /// the third turn was sent with.
    async fn session_after_a_failed_turn(
        owns_loop: bool,
        failure: fn() -> HarnessError,
    ) -> Option<ProviderSessionRef> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(SessionProvider {
            owns_loop,
            failure,
            seen: seen.clone(),
        });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        for prompt in ["first", "second", "third"] {
            let _ = agent
                .send_user_cancellable(Message::user_text(prompt), &mut |_| {}, None, None, None)
                .await;
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        seen[2].clone()
    }

    /// The reported failure: after a Stop, the next Codex or Claude Code turn
    /// opened a fresh native thread and replayed the transcript.
    #[tokio::test]
    async fn a_cli_session_survives_a_user_stop() {
        assert_eq!(
            session_after_a_failed_turn(true, || HarnessError::Cancelled).await,
            Some(ProviderSessionRef::CodexAppServer {
                thread_id: "thread-1".into()
            })
        );
    }

    #[tokio::test]
    async fn a_failed_turn_or_an_api_provider_still_starts_over() {
        assert_eq!(
            session_after_a_failed_turn(true, || HarnessError::Other("boom".into())).await,
            None,
            "a failure is not a stop"
        );
        assert_eq!(
            session_after_a_failed_turn(false, || HarnessError::Cancelled).await,
            None,
            "an API provider's thread never saw the interruption note"
        );
    }

    type CapabilityObservations = Arc<Mutex<Vec<(Option<String>, usize)>>>;

    struct CapabilityProvider {
        seen: CapabilityObservations,
    }

    #[async_trait]
    impl Provider for CapabilityProvider {
        fn id(&self) -> &str {
            "capability-test"
        }

        fn default_model(&self) -> &str {
            "text-only-model"
        }

        fn models(&self) -> Vec<ModelSpec> {
            vec![ModelSpec {
                id: "text-only-model".into(),
                efforts: Vec::new(),
                context_window: 16_000,
                supports_tools: false,
                supports_vision: false,
                resolves_to: None,
                needs_cli: None,
            }]
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            self.seen
                .lock()
                .unwrap()
                .push((req.effort.clone(), req.tools.len()));
            Ok(Completion {
                content: vec![json!({ "type": "text", "text": "done" })],
                stop_reason: Some("end_turn".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    /// Records the messages it was asked to send, then answers.
    ///
    /// Declares a small context window so a compaction threshold is easy to
    /// cross deliberately.
    struct RecordingProvider {
        seen: Arc<Mutex<Vec<Vec<Message>>>>,
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        fn id(&self) -> &str {
            "recording"
        }

        fn default_model(&self) -> &str {
            "small-window-model"
        }

        fn models(&self) -> Vec<ModelSpec> {
            vec![ModelSpec {
                id: "small-window-model".into(),
                efforts: Vec::new(),
                context_window: 16_000,
                supports_tools: true,
                supports_vision: false,
                resolves_to: None,
                needs_cli: None,
            }]
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            self.seen.lock().unwrap().push(req.messages.clone());
            Ok(Completion {
                content: vec![json!({ "type": "text", "text": "checkpoint" })],
                stop_reason: Some("end_turn".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    /// Fails if it is called at all. The only way to assert that a code path
    /// spent no model call.
    struct RefusingProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Provider for RefusingProvider {
        fn id(&self) -> &str {
            "refusing"
        }

        fn default_model(&self) -> &str {
            "small-window-model"
        }

        fn models(&self) -> Vec<ModelSpec> {
            vec![ModelSpec {
                id: "small-window-model".into(),
                efforts: Vec::new(),
                context_window: 16_000,
                supports_tools: true,
                supports_vision: false,
                resolves_to: None,
                needs_cli: None,
            }]
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            Err(HarnessError::Other(
                "the summarizer must not be called".into(),
            ))
        }
    }

    /// The checkpoint text, or `None` when nothing was summarized.
    ///
    /// Lives here rather than on `CompactionOutcome` because the desktop matches
    /// the enum directly and nothing in production wants this shape.
    fn summary_of(outcome: &CompactionOutcome) -> Option<&str> {
        match outcome {
            CompactionOutcome::Summarized { summary } => Some(summary),
            CompactionOutcome::Pruned { .. } => None,
        }
    }

    /// A history whose oldest tool result is far past the prune threshold, plus
    /// enough recent messages that the pruner's keep-window does not protect it.
    fn history_with_a_huge_tool_result(id: &str) -> Vec<Message> {
        let big = "x".repeat(50_000);
        let mut messages = vec![
            Message::user_text("do the thing"),
            Message::user_blocks(vec![tool_result(id, &big, false)]),
        ];
        for index in 0..crate::prune::KEEP_RECENT_MESSAGES {
            messages.push(Message::user_text(format!("later {index}")));
        }
        messages
    }

    struct NoopTool;

    #[async_trait]
    impl crate::tools::Tool for NoopTool {
        fn name(&self) -> &str {
            "noop"
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {} })
        }

        async fn run(
            &self,
            _input: serde_json::Value,
        ) -> std::result::Result<crate::tools::ToolOutcome, String> {
            Ok(crate::tools::ToolOutcome::text("noop"))
        }
    }

    struct TraceBodyTool;

    #[async_trait]
    impl crate::tools::Tool for TraceBodyTool {
        fn name(&self) -> &str {
            "trace_tool"
        }

        fn description(&self) -> &str {
            "test tool with a private result body"
        }

        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {} })
        }

        async fn run(
            &self,
            _input: serde_json::Value,
        ) -> std::result::Result<crate::tools::ToolOutcome, String> {
            Ok(crate::tools::ToolOutcome::text(
                "private-tool-result-must-not-be-traced",
            ))
        }
    }

    #[tokio::test]
    async fn model_capabilities_gate_effort_and_tool_definitions() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(CapabilityProvider { seen: seen.clone() });
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(NoopTool));

        let mut agent = Agent::new(provider, tools);
        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("hello", &mut sink).await.unwrap();

        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(None, 0)],
            "unsupported capabilities must not reach the provider"
        );
    }

    #[tokio::test]
    async fn successful_turn_commits_wire_history() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: None,
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("hello", &mut sink).await.unwrap();
        assert_eq!(agent.messages.len(), 2);
    }

    #[tokio::test]
    async fn task_trace_covers_tool_rounds_without_recording_prompt_or_result_content() {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["trace_tool", "invented_tool_named_after_a_secret"],
        });
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(TraceBodyTool));
        let mut agent = Agent::new(provider, tools).with_ledger(ledger.clone());
        let mut sink = |_event: StreamEvent<'_>| {};

        agent.set_next_run_id("run-host");
        agent
            .send("private-prompt-must-not-be-traced", &mut sink)
            .await
            .unwrap();

        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks().len(), 1);
        let task = &ledger.tasks()[0];
        assert_eq!(task.run_id.as_deref(), Some("run-host"));
        assert_eq!(task.kind, "turn");
        assert_eq!(task.status, "completed");
        assert!(task.finished_at.is_some());
        assert_eq!(
            task.requests.len(),
            2,
            "both provider rounds are correlated"
        );
        assert!(task.requests.iter().all(|request| {
            request.kind == "agent"
                && request.provider_id == "fake"
                && request.requested_model == "fake-model"
                && request.usage_available
                && !request.failed
        }));
        assert_eq!(task.tools.len(), 2);
        assert_eq!(task.tools[0].name, "trace_tool");
        assert!(!task.tools[0].is_error);
        // A call to a tool that does not exist keeps its outcome, not its name.
        assert_eq!(task.tools[1].name, crate::usage::UNKNOWN_TOOL_NAME);
        assert!(task.tools[1].is_error);
        assert!(task.requests[1].source_estimates.tool_output_tokens > 0);

        let serialized = serde_json::to_string(task).unwrap();
        assert!(!serialized.contains("private-prompt-must-not-be-traced"));
        assert!(!serialized.contains("private-tool-result-must-not-be-traced"));
        assert!(!serialized.contains("invented_tool_named_after_a_secret"));
    }

    fn request_with_system(system: String) -> TurnRequest {
        TurnRequest {
            model: "m".into(),
            system: Some(SystemPrompt {
                cacheable: system,
                volatile: String::new(),
            }),
            messages: Vec::new(),
            tools: Vec::new(),
            allow_tool_use: true,
            max_tokens: 16,
            effort: None,
            thinking: false,
            provider_session: None,
            interaction: None,
            cancel: None,
        }
    }

    #[test]
    fn project_docs_headings_do_not_flip_estimates_back_to_system() {
        let docs = format!(
            "# Build\n\n```sh\n# install first\ncargo build\n```\n\n# Style\n\n{}\n",
            "Keep functions small. ".repeat(200)
        );
        let composed = crate::prompt::compose_system_with_docs(
            "Base rules.",
            "",
            &docs,
            &crate::skills::SkillSet::default(),
        );
        let estimates = request_source_estimates(&request_with_system(composed));
        let docs_tokens = crate::context_budget::chars_to_tok(docs.chars().count() as u64);
        assert!(
            estimates.project_context_tokens >= docs_tokens,
            "{estimates:?} vs {docs_tokens}"
        );
        assert!(
            estimates.system_tokens < docs_tokens / 4,
            "project text counted as system: {estimates:?}"
        );

        // The harness's own headings still move the boundary, in order.
        let custom = crate::prompt::compose_system_with_docs(
            "Base rules.",
            "Use tabs.",
            "",
            &crate::skills::SkillSet::default(),
        );
        let estimates = request_source_estimates(&request_with_system(custom));
        assert!(estimates.project_context_tokens > 0);
        assert!(estimates.system_tokens > 0);
    }

    #[tokio::test]
    async fn task_trace_marks_provider_failures_and_failed_turns() {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: Some(0),
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new()).with_ledger(ledger.clone());
        let mut sink = |_event: StreamEvent<'_>| {};

        assert!(agent.send("hello", &mut sink).await.is_err());

        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks().len(), 1);
        let task = &ledger.tasks()[0];
        assert_eq!(task.status, "failed");
        assert!(task.finished_at.is_some());
        assert_eq!(task.requests.len(), 1);
        assert!(task.requests[0].failed);
        assert!(!task.requests[0].usage_available);
    }

    #[tokio::test]
    async fn steer_and_inject_are_claimed_at_the_next_provider_step() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider { seen: seen.clone() });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        let inbox = InputInbox::from_pending([
            ThreadInput {
                id: "followup-1".into(),
                target: ThreadInputTarget::Followup,
                text: "after this turn".into(),
                created_at: 1,
                attachments: Vec::new(),
            },
            ThreadInput {
                id: "steer-1".into(),
                target: ThreadInputTarget::Steer,
                text: "change direction".into(),
                created_at: 2,
                attachments: Vec::new(),
            },
            ThreadInput {
                id: "inject-1".into(),
                target: ThreadInputTarget::Inject,
                text: "the build finished".into(),
                created_at: 3,
                attachments: Vec::new(),
            },
        ]);
        let mut sink = |_event: StreamEvent<'_>| {};

        agent
            .send_cancellable_with_inbox("hello", &mut sink, None, Some(&inbox))
            .await
            .unwrap();

        let requests = seen.lock().unwrap();
        let request = &requests[0];
        let text = request
            .iter()
            .map(|message| message.content[0]["text"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(text[0], "hello");
        assert!(text[1].starts_with("Steering instruction:\nchange direction"));
        assert!(text[2].starts_with("Runtime context update:\nthe build finished"));
        assert_eq!(inbox.snapshot().len(), 1);
        assert_eq!(inbox.snapshot()[0].id, "followup-1");
    }

    #[tokio::test]
    async fn compaction_replaces_history_and_clears_stale_usage() {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: None,
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new()).with_ledger(ledger.clone());
        agent.messages = (0..4)
            .map(|index| Message::user_text(format!("old message {index}")))
            .collect();
        agent.last_usage = Some(Usage {
            input_tokens: 12_345,
            ..Usage::default()
        });

        let outcome = agent.compact_context().await.unwrap();

        assert_eq!(summary_of(&outcome), Some("hi"));
        assert_eq!(agent.messages.len(), 2);
        assert!(agent.last_usage.is_none());

        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks().len(), 1);
        let task = &ledger.tasks()[0];
        assert_eq!(task.kind, "compaction");
        assert_eq!(task.status, "completed");
        assert!(task.finished_at.is_some());
        assert_eq!(task.requests.len(), 1);
        assert_eq!(task.requests[0].kind, "compaction");
        assert!(task.requests[0].usage_available);
    }

    /// The summarizer must never read the untrimmed bodies: whatever survives the
    /// prune is what it summarizes from, so a checkpoint is written against the
    /// same text a resumed turn would see.
    #[tokio::test]
    async fn an_over_long_tool_result_is_shortened_before_the_summarizer_reads_it() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider { seen: seen.clone() });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.model = "small-window-model".into();
        agent.messages = history_with_a_huge_tool_result("call-1");
        // A measured prompt far past anything pruning could rescue, so the
        // summarizer runs and we can inspect what it was handed.
        agent.last_usage = Some(Usage {
            input_tokens: 200_000,
            ..Usage::default()
        });

        let outcome = agent.compact_context().await.unwrap();
        assert_eq!(summary_of(&outcome), Some("checkpoint"));

        let sent = seen.lock().unwrap();
        let body = sent[0][1].content[0]["content"].as_str().unwrap();
        assert!(body.contains(crate::prune::PRUNE_MARKER), "not pruned");
        assert!(body.chars().count() <= crate::prune::PRUNE_THRESHOLD_CHARS);
    }

    #[tokio::test]
    async fn pruning_alone_ends_compaction_without_a_model_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let provider: Arc<dyn Provider> = Arc::new(RefusingProvider {
            calls: calls.clone(),
        });
        let mut agent = Agent::new(provider, ToolRegistry::new()).with_ledger(ledger.clone());
        agent.model = "small-window-model".into();
        agent.messages = history_with_a_huge_tool_result("call-1");
        // Over the 80% mark of a 16k window, but only just: dropping ~45k
        // characters of tool output is far more than enough to come back under.
        agent.last_usage = Some(Usage {
            input_tokens: 13_000,
            ..Usage::default()
        });

        let outcome = agent.compact_context().await.unwrap();

        match outcome {
            CompactionOutcome::Pruned {
                results_pruned,
                tokens_saved_estimate,
            } => {
                assert_eq!(results_pruned, 1);
                assert!(tokens_saved_estimate > 0);
            }
            other => panic!("expected a prune, got {other:?}"),
        }
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "the whole point is that no model call was spent"
        );
        // The conversation survives, shortened, rather than being replaced.
        assert_eq!(agent.messages.len(), 6);
        assert!(agent.last_usage.is_none());
        assert!(agent.provider_session.is_none());

        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.tasks().len(), 1);
        assert_eq!(ledger.tasks()[0].kind, "compaction");
        assert_eq!(ledger.tasks()[0].status, "completed");
        assert!(ledger.tasks()[0].finished_at.is_some());
        assert!(ledger.tasks()[0].requests.is_empty());
    }

    /// Idempotence is what bounds the loop: the second attempt finds nothing to
    /// prune, so it falls through and spends the model call.
    #[tokio::test]
    async fn a_second_compaction_summarizes_because_pruning_is_already_done() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider { seen: seen.clone() });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.model = "small-window-model".into();
        agent.messages = history_with_a_huge_tool_result("call-1");
        agent.last_usage = Some(Usage {
            input_tokens: 13_000,
            ..Usage::default()
        });

        let first = agent.compact_context().await.unwrap();
        assert!(matches!(first, CompactionOutcome::Pruned { .. }));
        assert!(seen.lock().unwrap().is_empty());

        agent.last_usage = Some(Usage {
            input_tokens: 13_000,
            ..Usage::default()
        });
        let second = agent.compact_context().await.unwrap();
        assert_eq!(summary_of(&second), Some("checkpoint"));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(agent.messages.len(), 2);
    }

    #[tokio::test]
    async fn a_pruned_sensitive_result_still_reaches_the_provider_redacted() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider { seen: seen.clone() });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.model = "small-window-model".into();
        agent.messages = history_with_a_huge_tool_result("secret-call");
        agent.sensitive_tool_ids = vec!["secret-call".to_string()];
        agent.last_usage = Some(Usage {
            input_tokens: 200_000,
            ..Usage::default()
        });

        agent.compact_context().await.unwrap();

        let sent = seen.lock().unwrap();
        let body = sent[0][1].content[0]["content"].as_str().unwrap();
        assert_eq!(
            body, REDACTED_SENSITIVE_RESULT,
            "redaction must be the last transformation before the wire"
        );
        assert!(!body.contains(crate::prune::PRUNE_MARKER));
    }

    /// A prune that cannot relieve the pressure must not be mistaken for one that
    /// did — otherwise the context stays over budget and nothing summarizes it.
    #[tokio::test]
    async fn a_prune_that_does_not_relieve_pressure_still_summarizes() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider { seen: seen.clone() });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.model = "small-window-model".into();
        agent.messages = history_with_a_huge_tool_result("call-1");
        agent.last_usage = Some(Usage {
            input_tokens: 500_000,
            ..Usage::default()
        });

        let outcome = agent.compact_context().await.unwrap();
        assert_eq!(summary_of(&outcome), Some("checkpoint"));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// Nothing to prune is the ordinary case, and it must behave exactly as it
    /// did before the pruner existed.
    #[tokio::test]
    async fn a_history_with_no_long_results_summarizes_as_before() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn Provider> = Arc::new(RefusingProvider {
            calls: calls.clone(),
        });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.model = "small-window-model".into();
        agent.messages = (0..6)
            .map(|index| Message::user_text(format!("short {index}")))
            .collect();
        agent.last_usage = Some(Usage {
            input_tokens: 13_000,
            ..Usage::default()
        });

        // Reaches the summarizer, which refuses — proving the prune path was not
        // taken for a history it could not shrink.
        assert!(agent.compact_context().await.is_err());
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn provider_error_commits_staged_history_marked_interrupted() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: Some(0),
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        agent.messages.push(Message::user_text("prior"));
        let prior_len = agent.messages.len();
        let mut sink = |_ev: StreamEvent<'_>| {};
        let err = agent.send("new", &mut sink).await.unwrap_err();
        assert!(matches!(err, HarnessError::Other(_)));
        // The new user message and the interruption note are committed after
        // the prior history, which is untouched.
        assert_eq!(agent.messages.len(), prior_len + 2);
        assert_eq!(agent.messages[0].role, "user");
        assert!(
            serde_json::to_string(&agent.messages[prior_len + 1].content)
                .unwrap()
                .contains("interrupted")
        );
    }

    /// A tool that sleeps for `delay_ms` and reports its own name, so a batch
    /// can be arranged to finish in the reverse of the order it was called in.
    struct SlowTool {
        name: &'static str,
        delay_ms: u64,
        /// Records completion order across the whole batch.
        finished: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl crate::tools::Tool for SlowTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {} })
        }
        async fn run(
            &self,
            _input: serde_json::Value,
        ) -> std::result::Result<crate::tools::ToolOutcome, String> {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            if let Ok(mut f) = self.finished.lock() {
                f.push(self.name);
            }
            Ok(crate::tools::ToolOutcome::text(self.name.to_string()))
        }
    }

    /// Emits a `tool_use` turn on the first call and `end_turn` afterwards, so
    /// the agent runs exactly one batch of tools.
    struct ToolCallingProvider {
        calls: AtomicUsize,
        tools: Vec<&'static str>,
    }

    #[async_trait]
    impl Provider for ToolCallingProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn default_model(&self) -> &str {
            "fake-model"
        }
        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }
        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if n > 0 {
                return Ok(Completion {
                    content: vec![json!({ "type": "text", "text": "done" })],
                    stop_reason: Some("end_turn".into()),
                    usage: Usage::default(),
                    usage_available: true,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                });
            }
            let content = self
                .tools
                .iter()
                .map(|name| {
                    json!({ "type": "tool_use", "id": format!("call_{name}"), "name": name, "input": {} })
                })
                .collect();
            Ok(Completion {
                content,
                stop_reason: Some("tool_use".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    struct AskingProvider {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Provider for AskingProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn default_model(&self) -> &str {
            "fake-model"
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let call = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if call == 0 {
                Ok(Completion {
                    content: vec![json!({
                        "type": "tool_use",
                        "id": "ask-1",
                        "name": "ask_user",
                        "input": {
                            "question": "Which layout should I use?",
                            "choices": ["Compact", "Spacious"]
                        }
                    })],
                    stop_reason: Some("tool_use".into()),
                    usage: Usage::default(),
                    usage_available: true,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                })
            } else {
                Ok(Completion {
                    content: vec![json!({ "type": "text", "text": "continued" })],
                    stop_reason: Some("end_turn".into()),
                    usage: Usage::default(),
                    usage_available: true,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                })
            }
        }
    }

    struct PeekingProvider(AtomicUsize);

    #[async_trait]
    impl Provider for PeekingProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn default_model(&self) -> &str {
            "fake-model"
        }

        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }

        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let first = self.0.fetch_add(1, AtomicOrdering::SeqCst) == 0;
            let content = if first {
                vec![
                    json!({ "type": "tool_use", "id": "a", "name": "peek_page", "input": {} }),
                    json!({ "type": "tool_use", "id": "b", "name": "peek_env", "input": {} }),
                ]
            } else {
                vec![json!({ "type": "text", "text": "done" })]
            };
            Ok(Completion {
                content,
                stop_reason: Some(if first { "tool_use" } else { "end_turn" }.into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    struct Peek(&'static str, Option<&'static str>);

    #[async_trait]
    impl crate::tools::Tool for Peek {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "read something private"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object" })
        }
        fn risk(&self) -> ToolRisk {
            ToolRisk::Sensitive
        }
        fn prepare(
            &self,
            input: serde_json::Value,
        ) -> std::result::Result<PreparedToolCall, String> {
            Ok(PreparedToolCall::plain(self.0, ToolRisk::Sensitive, input))
        }
        async fn run(
            &self,
            _: serde_json::Value,
        ) -> std::result::Result<crate::tools::ToolOutcome, String> {
            let outcome = crate::tools::ToolOutcome::text("PASSWORD=hunter2");
            Ok(match self.1 {
                Some(summary) => outcome.with_summary(summary),
                None => outcome,
            })
        }
    }

    #[tokio::test]
    async fn a_sensitive_row_says_what_the_tool_did_but_never_what_it_read() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Peek("peek_page", Some("Read the page"))));
        tools.register(Arc::new(Peek("peek_env", None)));
        let policy = Arc::new(Mutex::new(ApprovalPolicy::new(
            crate::tools::approval::ApprovalMode::Bypass,
        )));
        let mut agent =
            Agent::new(Arc::new(PeekingProvider(AtomicUsize::new(0))), tools).with_policy(policy);
        let mut rows = Vec::new();
        agent
            .send("look", &mut |event| {
                if let StreamEvent::ToolCallResult { name, summary, .. } = event {
                    rows.push(format!("{name}: {summary}"));
                }
            })
            .await
            .unwrap();
        assert_eq!(
            rows,
            [
                "peek_page: Read the page",
                "peek_env: sensitive content (hidden)"
            ]
        );
    }

    struct RecordingQuestioner {
        seen: Arc<Mutex<Vec<crate::tools::QuestionRequest>>>,
    }

    #[async_trait]
    impl Questioner for RecordingQuestioner {
        async fn answer(
            &self,
            request: &crate::tools::QuestionRequest,
        ) -> std::result::Result<String, String> {
            self.seen.lock().unwrap().push(request.clone());
            Ok("Compact".into())
        }
    }

    #[tokio::test]
    async fn ask_user_emits_a_question_and_resumes_the_same_turn() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(AskingProvider {
            calls: AtomicUsize::new(0),
        });
        let mut tools = ToolRegistry::new();
        crate::tools::register_question_tool(&mut tools);
        let mut agent = Agent::new(provider, tools)
            .with_questioner(Arc::new(RecordingQuestioner { seen: seen.clone() }));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let events_for_sink = events.clone();
        let mut sink = move |event: StreamEvent<'_>| {
            if let Ok(mut events) = events_for_sink.lock() {
                match event {
                    StreamEvent::QuestionNeeded { prompt, .. } => {
                        events.push(format!("question:{prompt}"));
                    }
                    StreamEvent::ToolCallResult { summary, .. } => {
                        events.push(format!("result:{summary}"));
                    }
                    _ => {}
                }
            }
        };

        agent.send("choose a layout", &mut sink).await.unwrap();

        let questions = seen.lock().unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].prompt, "Which layout should I use?");
        assert_eq!(questions[0].choices, ["Compact", "Spacious"]);
        drop(questions);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["question:Which layout should I use?", "result:Compact",]
        );
        assert_eq!(agent.messages.len(), 4);
        assert_eq!(agent.messages[2].role, "user");
        assert_eq!(agent.messages[2].content[0]["content"], "Compact");
    }

    struct ContextCaptureTool {
        seen: Arc<Mutex<Vec<Message>>>,
    }

    #[async_trait]
    impl crate::tools::Tool for ContextCaptureTool {
        fn name(&self) -> &str {
            "capture_context"
        }
        fn description(&self) -> &str {
            "test context projection"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {} })
        }
        fn update_context(&self, messages: &[Message]) {
            if let Ok(mut seen) = self.seen.lock() {
                *seen = messages.to_vec();
            }
        }
        fn uses_context(&self) -> bool {
            true
        }
        async fn run(
            &self,
            _input: serde_json::Value,
        ) -> std::result::Result<crate::tools::ToolOutcome, String> {
            Ok(crate::tools::ToolOutcome::text("captured"))
        }
    }

    #[tokio::test]
    async fn a_round_without_a_contextual_tool_does_not_build_the_context() {
        // Building it clones and redacts the whole conversation. Doing that
        // because a contextual tool is *registered*, rather than because one is
        // about to run, spends a transcript-sized copy on every file read in
        // sessions that never delegate.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ContextCaptureTool { seen: seen.clone() }));
        tools.register(Arc::new(NoopTool));

        // The model calls the plain tool; the contextual one is registered but
        // not invoked.
        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["noop"],
        });
        let mut agent = Agent::new(provider, tools);

        let mut sink = |_ev: StreamEvent<'_>| {};
        agent
            .send("do something ordinary", &mut sink)
            .await
            .unwrap();

        assert!(
            seen.lock().unwrap().is_empty(),
            "no contextual tool ran, so no context should have been built"
        );
    }

    #[tokio::test]
    async fn contextual_tools_receive_current_staged_history_with_secrets_redacted() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ContextCaptureTool { seen: seen.clone() }));
        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["capture_context"],
        });
        let mut agent = Agent::new(provider, tools);
        agent.messages = vec![
            Message::assistant(vec![json!({
                "type": "tool_use",
                "id": "sensitive-1",
                "name": "read_file",
                "input": { "path": ".env" }
            })]),
            Message::user_blocks(vec![tool_result(
                "sensitive-1",
                "API_KEY=top-secret",
                false,
            )]),
        ];
        agent.sensitive_tool_ids.push("sensitive-1".into());

        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("current user prompt", &mut sink).await.unwrap();

        let json = serde_json::to_string(&*seen.lock().unwrap()).unwrap();
        assert!(json.contains("current user prompt"));
        assert!(json.contains("capture_context"));
        assert!(json.contains(REDACTED_SENSITIVE_RESULT));
        assert!(!json.contains("top-secret"));
    }

    #[test]
    fn regression_sensitive_arguments_are_redacted_from_shared_history() {
        let messages = vec![
            Message::assistant(vec![json!({
                "type": "tool_use", "id": "secret-edit", "name": "edit_file",
                "input": { "path": ".env", "old_string": "TOKEN=old-secret", "new_string": "TOKEN=new-secret" }
            })]),
            Message::user_blocks(vec![tool_result("secret-edit", "edited .env", false)]),
            Message::assistant(vec![json!({"type":"text","text":"Checking the result."})]),
        ];
        let redacted = redact_sensitive_staged(messages.clone(), &["secret-edit".into()]);
        let transcript = crate::advisor::render_transcript(&redacted, 100_000);
        assert!(!transcript.contains("old-secret"), "{transcript}");
        assert!(!transcript.contains("new-secret"), "{transcript}");
        assert_eq!(redacted[0].content[0]["id"], "secret-edit");
        assert_eq!(
            messages[0].content[0]["input"]["new_string"],
            "TOKEN=new-secret"
        );
    }

    #[test]
    fn regression_reopened_sensitive_history_redacts_arguments_without_live_ids() {
        let messages = vec![
            Message::assistant(vec![json!({
                "type":"tool_use", "id":"old-edit", "name":"edit_file",
                "input":{"path":".env","old_string":"TOKEN=old-secret","new_string":"TOKEN=new-secret"}
            })]),
            Message::user_blocks(vec![tool_result(
                "old-edit",
                REDACTED_SENSITIVE_RESULT,
                false,
            )]),
        ];
        let redacted = redact_sensitive_staged(messages, &[]);
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(!serialized.contains("old-secret"));
        assert!(!serialized.contains("new-secret"));
        assert_eq!(redacted[0].content[0]["id"], "old-edit");
    }

    /// The invariant that makes concurrency safe: tools may finish in any
    /// order, but `tool_result` blocks must come back in the order the model
    /// asked for them.
    #[tokio::test]
    async fn parallel_tool_results_keep_call_order() {
        let finished = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        // Called slow → medium → fast; they finish in exactly the reverse.
        for (name, delay) in [("slow", 60u64), ("medium", 30), ("fast", 1)] {
            tools.register(Arc::new(SlowTool {
                name,
                delay_ms: delay,
                finished: finished.clone(),
            }));
        }

        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["slow", "medium", "fast"],
        });
        let mut agent = Agent::new(provider, tools);
        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("go", &mut sink).await.unwrap();

        assert_eq!(
            finished.lock().unwrap().clone(),
            vec!["fast", "medium", "slow"],
            "tools must actually have run concurrently and finished out of order"
        );

        // user, assistant(tool_use), user(tool_result x3), assistant(end_turn)
        let results = &agent.messages[2];
        assert_eq!(results.role, "user");
        let ids: Vec<&str> = results
            .content
            .iter()
            .map(|b| b["tool_use_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["call_slow", "call_medium", "call_fast"]);
        let bodies: Vec<&str> = results
            .content
            .iter()
            .map(|b| b["content"].as_str().unwrap())
            .collect();
        assert_eq!(bodies, vec!["slow", "medium", "fast"]);
    }

    /// Wall-clock proof, not just ordering: three 80 ms tools overlap.
    #[tokio::test]
    async fn independent_tools_overlap_instead_of_serializing() {
        let finished = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        for name in ["a", "b", "c"] {
            tools.register(Arc::new(SlowTool {
                name,
                delay_ms: 80,
                finished: finished.clone(),
            }));
        }
        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["a", "b", "c"],
        });
        let mut agent = Agent::new(provider, tools);
        let mut sink = |_ev: StreamEvent<'_>| {};

        let started = std::time::Instant::now();
        agent.send("go", &mut sink).await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(finished.lock().unwrap().len(), 3);
        // Serial would be ~240 ms. Generous bound so a loaded CI box does not
        // flake, but still far below the serial floor.
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "tools serialized: {elapsed:?}"
        );
    }

    /// Gated tools must not join the concurrent batch — one approval card at a
    /// time, and no two writes racing for the same path.
    #[tokio::test]
    async fn gated_tools_run_sequentially_after_the_concurrent_batch() {
        use crate::tools::approval::AllowApprover;
        use crate::tools::prepared::PreparedToolCall;

        struct GatedTool {
            name: &'static str,
            order: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl crate::tools::Tool for GatedTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "gated test tool"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({ "type": "object", "properties": {} })
            }
            fn risk(&self) -> ToolRisk {
                ToolRisk::Write
            }
            fn prepare(
                &self,
                input: serde_json::Value,
            ) -> std::result::Result<PreparedToolCall, String> {
                Ok(PreparedToolCall::plain(self.name, ToolRisk::Write, input))
            }
            async fn run(
                &self,
                _input: serde_json::Value,
            ) -> std::result::Result<crate::tools::ToolOutcome, String> {
                if let Ok(mut o) = self.order.lock() {
                    o.push(format!("enter:{}", self.name));
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                if let Ok(mut o) = self.order.lock() {
                    o.push(format!("exit:{}", self.name));
                }
                Ok(crate::tools::ToolOutcome::text(self.name.to_string()))
            }
        }

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        for name in ["w1", "w2"] {
            tools.register(Arc::new(GatedTool {
                name,
                order: order.clone(),
            }));
        }
        let provider: Arc<dyn Provider> = Arc::new(ToolCallingProvider {
            calls: AtomicUsize::new(0),
            tools: vec!["w1", "w2"],
        });
        let mut agent = Agent::new(provider, tools).with_approver(Arc::new(AllowApprover));
        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("go", &mut sink).await.unwrap();

        assert_eq!(
            order.lock().unwrap().clone(),
            vec!["enter:w1", "exit:w1", "enter:w2", "exit:w2"],
            "gated writes must not overlap"
        );
    }

    /// Two edits in one model batch are prepared against the same snapshot.
    /// After the first write commits, the second has to be built again or the
    /// pre-image check treats our own write as an external change.
    #[tokio::test]
    async fn same_file_edits_in_one_batch_are_reprepared_after_the_first_write() {
        let dir = crate::fsutil::ScratchDir::new("zest-agent-edit-batch-");
        std::fs::write(dir.join("notes.txt"), "alpha\nbeta\n").unwrap();

        let mut tools = ToolRegistry::new();
        crate::tools::register_write_tools(&mut tools, &dir).unwrap();
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider {
            calls: AtomicUsize::new(0),
            first_round: vec![
                (
                    "edit_file".into(),
                    json!({
                        "path": "notes.txt",
                        "old_string": "alpha",
                        "new_string": "ALPHA"
                    }),
                ),
                (
                    "edit_file".into(),
                    json!({
                        "path": "notes.txt",
                        "old_string": "beta",
                        "new_string": "BETA"
                    }),
                ),
            ],
        });
        let mut agent = Agent::new(provider, tools).with_policy(Arc::new(Mutex::new(
            ApprovalPolicy::new(crate::tools::approval::ApprovalMode::Bypass),
        )));
        let mut sink = |_ev: StreamEvent<'_>| {};
        agent.send("edit both lines", &mut sink).await.unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
            "ALPHA\nBETA\n"
        );
        let results = &agent.messages[2];
        assert_eq!(results.role, "user");
        for block in &results.content {
            assert_ne!(
                block.get("is_error").and_then(|value| value.as_bool()),
                Some(true),
                "{}",
                block
            );
            let body = block["content"].as_str().unwrap_or_default();
            assert!(
                !body.contains("changed after approval"),
                "same-turn edit was rejected as stale: {body}"
            );
        }
    }

    /// Emits a scripted tool batch on the first call and `end_turn` afterwards.
    struct ScriptedToolProvider {
        calls: AtomicUsize,
        first_round: Vec<(String, serde_json::Value)>,
    }

    #[async_trait]
    impl Provider for ScriptedToolProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn default_model(&self) -> &str {
            "fake-model"
        }
        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }
        async fn stream_turn(
            &self,
            _req: &TurnRequest,
            _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if n > 0 {
                return Ok(Completion {
                    content: vec![json!({ "type": "text", "text": "done" })],
                    stop_reason: Some("end_turn".into()),
                    usage: Usage::default(),
                    usage_available: true,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                });
            }
            let content = self
                .first_round
                .iter()
                .enumerate()
                .map(|(index, (name, input))| {
                    json!({
                        "type": "tool_use",
                        "id": format!("call_{index}_{name}"),
                        "name": name,
                        "input": input,
                    })
                })
                .collect();
            Ok(Completion {
                content,
                stop_reason: Some("tool_use".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            })
        }
    }

    #[tokio::test]
    async fn cancel_token_aborts_before_provider_call() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            fail_after: None,
            stop: "end_turn",
        });
        let mut agent = Agent::new(provider, ToolRegistry::new());
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut sink = |_ev: StreamEvent<'_>| {};
        let err = agent
            .send_cancellable("hello", &mut sink, Some(&cancel))
            .await
            .unwrap_err();
        assert!(matches!(err, HarnessError::Cancelled));
        // The provider was never called; the prompt is kept, marked interrupted.
        assert_eq!(agent.messages.len(), 2);
        assert!(serde_json::to_string(&agent.messages[1].content)
            .unwrap()
            .contains("stopped it"));
    }

    /// A warning nobody can trust is worse than no warning: if a healthy turn
    /// trips it, people learn to ignore the one that matters.
    #[test]
    fn a_more_specific_served_name_is_not_a_substitution() {
        // Providers routinely answer an alias with a dated build.
        assert!(models_agree("claude-opus-5", "claude-opus-5-20260514"));
        assert!(models_agree("deepseek-v4-flash", "deepseek-v4-flash"));
        assert!(models_agree("deepseek-v4-flash", "deepseek-flash"));
        assert!(models_agree("deepseek-flash", "deepseek-v4-flash"));
        // V4.1 Flash is requested as `deepseek-flash`; a gateway may name it.
        assert!(models_agree("deepseek-flash", "deepseek-v4.1-flash"));
        assert!(models_agree("gpt-5.6-sol", "gpt-5.6-sol-high"));
        // Order does not matter — some endpoints answer with the shorter name.
        assert!(models_agree("claude-opus-5-20260514", "claude-opus-5"));
        // Case and stray whitespace are not a model identity change either.
        assert!(models_agree("Claude-Opus-5", " claude-opus-5 "));
    }

    #[test]
    fn a_different_family_is_reported() {
        assert!(!models_agree("claude-opus-5", "deepseek-v4-flash"));
        assert!(!models_agree("deepseek-v4-pro", "deepseek-v4-flash"));
        assert!(!models_agree("gpt-5.6-sol", "claude-opus-5"));
    }

    #[test]
    fn silence_is_never_reported_as_a_substitution() {
        // An endpoint that names no model has not disagreed with anything.
        assert!(models_agree("claude-opus-5", ""));
        assert!(models_agree("", "claude-opus-5"));
    }

    #[test]
    fn turn_usage_accumulates_rounds_and_provider_cache_fields() {
        let mut summary = TurnUsageSummary::default();
        summary.record(
            &Usage {
                input_tokens: 11,
                output_tokens: 7,
                cache_creation_input_tokens: 13,
                cache_read_input_tokens: 17,
            },
            true,
        );
        summary.record(
            &Usage {
                input_tokens: 19,
                output_tokens: 23,
                cache_creation_input_tokens: 29,
                cache_read_input_tokens: 31,
            },
            true,
        );
        assert_eq!(summary.rounds, 2);
        assert_eq!(summary.usage.input_tokens, 30);
        assert_eq!(summary.usage.output_tokens, 30);
        assert_eq!(summary.usage.cache_creation_input_tokens, 42);
        assert_eq!(summary.usage.cache_read_input_tokens, 48);
        assert!(summary.usage_available);
    }

    mod auto_reviews {
        use super::*;
        use crate::tools::approval::ApprovalMode;
        use crate::tools::{Tool, ToolOutcome};
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// A chat model that calls `tool` once, then finishes; asked to review,
        /// it answers `verdict`, or fails when the verdict is `None`.
        struct Chat {
            reviews: bool,
            tool: &'static str,
            verdict: Option<&'static str>,
            rounds: AtomicUsize,
            reviewed: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl Provider for Chat {
            fn id(&self) -> &str {
                "deepseek"
            }
            fn default_model(&self) -> &str {
                "deepseek-chat"
            }
            fn auth_status(&self) -> AuthStatus {
                AuthStatus::Ready { account: None }
            }
            fn reviews_auto_approvals(&self) -> bool {
                self.reviews
            }
            async fn stream_turn(
                &self,
                request: &TurnRequest,
                _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
            ) -> Result<Completion> {
                let reply = |content: serde_json::Value, stop: &str| Completion {
                    content: vec![content],
                    stop_reason: Some(stop.into()),
                    usage: Usage::default(),
                    usage_available: true,
                    limits: None,
                    served_model: None,
                    provider_session: None,
                };
                if request
                    .system
                    .as_ref()
                    .is_some_and(|s| s.text() == crate::auto_review::SYSTEM)
                {
                    let asked = request.messages[0].content[0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    self.reviewed.lock().unwrap().push(asked.to_string());
                    return match self.verdict {
                        Some(verdict) => {
                            Ok(reply(json!({"type": "text", "text": verdict}), "end_turn"))
                        }
                        None => Err(crate::error::HarnessError::Other(
                            "review endpoint down".into(),
                        )),
                    };
                }
                Ok(match self.rounds.fetch_add(1, Ordering::SeqCst) {
                    0 => reply(
                        json!({"type":"tool_use","id":"c0","name":self.tool,"input":{}}),
                        "tool_use",
                    ),
                    _ => reply(json!({"type": "text", "text": "done"}), "end_turn"),
                })
            }
        }

        struct Act(&'static str, ToolRisk, Arc<AtomicUsize>);

        #[async_trait]
        impl Tool for Act {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "test"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({ "type": "object" })
            }
            fn risk(&self) -> ToolRisk {
                self.1
            }
            async fn run(
                &self,
                _input: serde_json::Value,
            ) -> std::result::Result<ToolOutcome, String> {
                self.2.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutcome::text("ran"))
            }
        }

        /// Counts the cards it is shown and refuses each.
        struct Cards(AtomicUsize);

        #[async_trait]
        impl Approver for Cards {
            async fn decide(&self, _request: &ApprovalRequest) -> ApprovalDecision {
                self.0.fetch_add(1, Ordering::SeqCst);
                ApprovalDecision::Deny
            }
        }

        struct Run {
            ran: usize,
            cards: usize,
            reviewed: Vec<String>,
        }

        async fn run(
            reviews: bool,
            mode: ApprovalMode,
            tool: &'static str,
            verdict: Option<&'static str>,
        ) -> Run {
            let chat = Arc::new(Chat {
                reviews,
                tool,
                verdict,
                rounds: AtomicUsize::new(0),
                reviewed: Mutex::new(Vec::new()),
            });
            let ran = Arc::new(AtomicUsize::new(0));
            let cards = Arc::new(Cards(AtomicUsize::new(0)));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(Act("restart_dns", ToolRisk::Exec, ran.clone())));
            tools.register(Arc::new(Act("read_env", ToolRisk::Sensitive, ran.clone())));
            let mut agent = Agent::new(chat.clone(), tools)
                .with_approver(cards.clone())
                .with_policy(Arc::new(Mutex::new(ApprovalPolicy::new(mode))));
            agent
                .send("Find out why the internet is slow", &mut |_| {})
                .await
                .unwrap();
            Run {
                ran: ran.load(Ordering::SeqCst),
                cards: cards.0.load(Ordering::SeqCst),
                reviewed: {
                    let reviewed = chat.reviewed.lock().unwrap().clone();
                    reviewed
                },
            }
        }

        #[tokio::test]
        async fn auto_runs_a_command_its_reviewer_allows_without_a_card() {
            let done = run(true, ApprovalMode::Auto, "restart_dns", Some("ALLOW")).await;
            assert_eq!((done.ran, done.cards), (1, 0));
            assert_eq!(done.reviewed.len(), 1);
            assert!(
                done.reviewed[0].contains("Find out why the internet is slow"),
                "{}",
                done.reviewed[0]
            );
            assert!(
                done.reviewed[0].contains("tool: restart_dns"),
                "{}",
                done.reviewed[0]
            );
        }

        #[tokio::test]
        async fn anything_but_allow_or_a_failed_review_shows_the_card() {
            for verdict in [
                Some("ASK: changes a system service"),
                Some("allow it"),
                None,
            ] {
                let done = run(true, ApprovalMode::Auto, "restart_dns", verdict).await;
                assert_eq!(
                    (done.ran, done.cards, done.reviewed.len()),
                    (0, 1, 1),
                    "{verdict:?}"
                );
            }
        }

        #[tokio::test]
        async fn only_auto_on_an_opted_in_provider_reviews_and_secrets_always_ask() {
            for (reviews, mode, tool) in [
                (false, ApprovalMode::Auto, "restart_dns"),
                (true, ApprovalMode::Manual, "restart_dns"),
                (true, ApprovalMode::AcceptEdits, "restart_dns"),
                (true, ApprovalMode::Auto, "read_env"),
            ] {
                let done = run(reviews, mode, tool, Some("ALLOW")).await;
                assert_eq!(
                    (done.ran, done.cards, done.reviewed.len()),
                    (0, 1, 0),
                    "{reviews} {mode:?} {tool}"
                );
            }
        }
    }

    mod advisor_reviews {
        use super::*;
        use crate::advisor::Advisor;
        use crate::tools::approval::{AllowApprover, ApprovalMode};
        use crate::tools::{Tool, ToolOutcome};
        use std::collections::VecDeque;
        use std::time::Duration;

        /// Replays fixed completions in order, then answers "done".
        struct Replay {
            id: &'static str,
            rounds: Mutex<VecDeque<Completion>>,
            requests: Mutex<Vec<TurnRequest>>,
        }

        impl Replay {
            fn new(id: &'static str, rounds: Vec<Completion>) -> Arc<Self> {
                Arc::new(Self {
                    id,
                    rounds: Mutex::new(rounds.into()),
                    requests: Mutex::new(Vec::new()),
                })
            }

            fn requests(&self) -> Vec<TurnRequest> {
                self.requests.lock().unwrap().clone()
            }
        }

        #[async_trait]
        impl Provider for Replay {
            fn id(&self) -> &str {
                self.id
            }
            fn default_model(&self) -> &str {
                "replay-model"
            }
            fn auth_status(&self) -> AuthStatus {
                AuthStatus::Ready { account: None }
            }
            async fn stream_turn(
                &self,
                request: &TurnRequest,
                _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
            ) -> Result<Completion> {
                self.requests.lock().unwrap().push(request.clone());
                Ok(self
                    .rounds
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| text("done")))
            }
        }

        fn text(body: &str) -> Completion {
            Completion {
                content: vec![json!({ "type": "text", "text": body })],
                stop_reason: Some("end_turn".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            }
        }

        fn calls(names: &[&str]) -> Completion {
            Completion {
                content: names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| {
                        json!({"type":"tool_use","id":format!("c{index}"),"name":name,"input":{}})
                    })
                    .collect(),
                stop_reason: Some("tool_use".into()),
                usage: Usage::default(),
                usage_available: true,
                limits: None,
                served_model: None,
                provider_session: None,
            }
        }

        /// A write that succeeds once approved.
        struct WriteNote;

        #[async_trait]
        impl Tool for WriteNote {
            fn name(&self) -> &str {
                "write_note"
            }
            fn description(&self) -> &str {
                "test"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({ "type": "object" })
            }
            fn risk(&self) -> ToolRisk {
                ToolRisk::Write
            }
            async fn run(
                &self,
                _input: serde_json::Value,
            ) -> std::result::Result<ToolOutcome, String> {
                Ok(ToolOutcome::text("written"))
            }
        }

        /// A command that runs and exits non-zero.
        struct FailingCommand;

        #[async_trait]
        impl Tool for FailingCommand {
            fn name(&self) -> &str {
                "failing_command"
            }
            fn description(&self) -> &str {
                "test"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({ "type": "object" })
            }
            async fn run(
                &self,
                _input: serde_json::Value,
            ) -> std::result::Result<ToolOutcome, String> {
                Ok(ToolOutcome::text("$ make\nexit 2").with_failed(true))
            }
        }

        fn advisor(
            provider: Arc<Replay>,
            chat_provider_id: &str,
            auto_review: bool,
        ) -> Arc<ConsultAdvisor> {
            Arc::new(ConsultAdvisor::new(
                Advisor {
                    provider_id: provider.id.to_string(),
                    model: "replay-model".into(),
                    effort: None,
                    provider,
                    max_uses: 3,
                    max_tokens: 4_096,
                    timeout: Duration::from_secs(5),
                    auto_review,
                },
                chat_provider_id,
                None,
            ))
        }

        fn agent(chat: Arc<Replay>, advisor: Arc<ConsultAdvisor>, mode: ApprovalMode) -> Agent {
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(WriteNote));
            tools.register(Arc::new(FailingCommand));
            tools.register(advisor.clone());
            Agent::new(chat, tools)
                .with_approver(Arc::new(AllowApprover))
                .with_policy(Arc::new(Mutex::new(ApprovalPolicy::new(mode))))
                .with_advisor(advisor)
        }

        fn last_text(request: &TurnRequest) -> String {
            request.messages.last().unwrap().content[0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }

        #[test]
        fn regression_advisor_grants_are_bound_to_destination_and_workspace() {
            let root_a = tempfile::tempdir().unwrap();
            let root_b = tempfile::tempdir().unwrap();
            let target = |root: &std::path::Path, endpoint: &str| {
                let config = crate::Config::parse(&format!(
                    "[providers.chat]\nkind = \"openai_compatible\"\nbase_url = \"http://localhost:9\"\nmodel = \"chat-model\"\n\n[providers.strong]\nkind = \"openai_compatible\"\nbase_url = \"{endpoint}\"\nmodel = \"strong-model\"\n\n[advisor]\nprovider = \"strong\"\n"
                )).unwrap();
                let runtime = crate::runtime::RuntimeBuilder::new(root)
                    .with_config(config)
                    .with_provider("chat")
                    .enable_external_agents(false)
                    .register_exec_tools(false)
                    .build()
                    .unwrap();
                runtime.agent.advisor.unwrap().approval_target()
            };
            let first = target(
                root_a.path(),
                "https://trusted.example/v1?key=private-token",
            );
            let same = target(
                root_a.path(),
                "https://trusted.example/v1?key=private-token",
            );
            let moved = target(
                root_b.path(),
                "https://trusted.example/v1?key=private-token",
            );
            let changed = target(root_a.path(), "https://other.example/v1?key=private-token");
            let changed_secret =
                target(root_a.path(), "https://trusted.example/v1?key=other-token");
            std::fs::write(root_a.path().join("zest.toml"), "# Project config scope").unwrap();
            let changed_scope = target(
                root_a.path(),
                "https://trusted.example/v1?key=private-token",
            );
            assert_eq!(first, same);
            let mut policy = ApprovalPolicy::new(ApprovalMode::Manual);
            policy.trust(crate::advisor::ADVISOR_TOOL, &first);
            for target in [moved, changed, changed_secret, changed_scope] {
                assert_eq!(
                    policy.decide(crate::advisor::ADVISOR_TOOL, &target, ToolRisk::Exec, false),
                    PolicyOutcome::Ask
                );
                assert!(!target.contains("private-token") && !target.contains("other-token"));
            }
        }

        #[tokio::test]
        async fn regression_advisor_budget_resets_after_a_cancelled_request() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["consult_advisor", "consult_advisor", "consult_advisor"]),
                    calls(&["consult_advisor"]),
                    text("Done."),
                ],
            );
            let strong = Replay::new("chat", vec![text("Advice.")]);
            let mut agent = agent(
                chat,
                advisor(strong.clone(), "chat", false),
                ApprovalMode::Manual,
            );
            let cancel = CancelToken::new();
            let mut sink = |event: StreamEvent<'_>| {
                if matches!(
                    event,
                    StreamEvent::ToolCallResult {
                        name: "consult_advisor",
                        ..
                    }
                ) {
                    cancel.cancel();
                }
            };
            assert!(matches!(
                agent
                    .send_cancellable("First request", &mut sink, Some(&cancel))
                    .await,
                Err(HarnessError::Cancelled)
            ));
            assert!(
                serde_json::to_string(&agent.messages.last().unwrap().content)
                    .unwrap()
                    .contains("interrupted")
            );
            agent
                .send("A different request", &mut |_| {})
                .await
                .unwrap();
            assert_eq!(
                strong.requests().len(),
                4,
                "the new request has its own allowance"
            );
        }

        #[tokio::test]
        async fn a_turn_that_changed_files_is_reviewed_once_before_it_ends() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["write_note"]),
                    text("Done."),
                    text("Ran the tests."),
                ],
            );
            let strong = Replay::new("chat", vec![text("Run the tests before finishing.")]);
            let mut agent = agent(
                chat.clone(),
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Manual,
            );
            let mut rows = Vec::new();
            let mut sink = |event: StreamEvent<'_>| {
                if let StreamEvent::ToolCallResult { name, summary, .. } = event {
                    rows.push((name.to_string(), summary.to_string()));
                }
            };
            agent
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();

            let requests = chat.requests();
            assert_eq!(requests.len(), 3, "one extra round to act on the advice");
            let note = last_text(&requests[2]);
            assert!(note.starts_with("[Zest: before you finish"), "{note}");
            assert!(note.contains("Run the tests before finishing."), "{note}");
            assert!(rows.contains(&(
                "consult_advisor".to_string(),
                "Run the tests before finishing.".to_string()
            )));
            let asked = strong.requests();
            assert_eq!(
                asked.len(),
                1,
                "reviewed once, not again after the extra round"
            );
            assert!(last_text(&asked[0]).contains("Zest, the harness running the agent"));
        }

        #[tokio::test]
        async fn an_approving_review_lets_the_turn_end() {
            let chat = Replay::new("chat", vec![calls(&["write_note"]), text("Done.")]);
            let strong = Replay::new("chat", vec![text("APPROVE")]);
            let mut agent = agent(
                chat.clone(),
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Manual,
            );
            let mut sink = |_event: StreamEvent<'_>| {};
            agent
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();
            assert_eq!(chat.requests().len(), 2);
            assert_eq!(strong.requests().len(), 1);
        }

        #[tokio::test]
        async fn a_second_provider_is_only_consulted_once_it_is_allowed() {
            let chat = Replay::new("chat", vec![calls(&["write_note"]), text("Done.")]);
            let strong = Replay::new("strong", vec![text("Run the tests.")]);
            let mut asking = agent(
                chat.clone(),
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Manual,
            );
            let mut sink = |_event: StreamEvent<'_>| {};
            asking
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();
            assert!(
                strong.requests().is_empty(),
                "no card can be shown, so no consultation"
            );
            assert_eq!(chat.requests().len(), 2);

            let chat = Replay::new("chat", vec![calls(&["write_note"]), text("Done.")]);
            let mut bypass = agent(
                chat,
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Bypass,
            );
            bypass
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();
            assert_eq!(strong.requests().len(), 1);

            let chat = Replay::new("chat", vec![calls(&["write_note"]), text("Done.")]);
            let granted = agent(
                chat,
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Manual,
            );
            granted.policy().lock().unwrap().trust(
                crate::advisor::ADVISOR_TOOL,
                &granted.advisor.as_ref().unwrap().approval_target(),
            );
            let mut granted = granted;
            granted
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();
            assert_eq!(strong.requests().len(), 2, "allowed for the session");
        }

        #[tokio::test]
        async fn two_failures_in_a_row_bring_in_the_advisor_after_the_results() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["failing_command", "failing_command"]),
                    text("Fixed the path."),
                ],
            );
            let strong = Replay::new("chat", vec![text("The build runs from the wrong folder.")]);
            let mut agent = agent(
                chat.clone(),
                advisor(strong.clone(), "chat", true),
                ApprovalMode::Manual,
            );
            let mut sink = |_event: StreamEvent<'_>| {};
            agent
                .send_cancellable("Build it", &mut sink, None)
                .await
                .unwrap();

            let requests = chat.requests();
            assert_eq!(requests.len(), 2);
            let messages = &requests[1].messages;
            let results = &messages[messages.len() - 2];
            assert!(
                results
                    .content
                    .iter()
                    .all(|block| block["type"] == "tool_result"),
                "the results message stays pure: {results:?}"
            );
            let note = last_text(&requests[1]);
            assert!(note.starts_with("[Zest: after repeated failures"), "{note}");
            assert!(note.contains("wrong folder"), "{note}");
            assert_eq!(strong.requests().len(), 1);
        }

        #[tokio::test]
        async fn automatic_reviews_can_be_turned_off() {
            let chat = Replay::new("chat", vec![calls(&["write_note"]), text("Done.")]);
            let strong = Replay::new("chat", vec![text("Run the tests.")]);
            let mut agent = agent(
                chat.clone(),
                advisor(strong.clone(), "chat", false),
                ApprovalMode::Manual,
            );
            let mut sink = |_event: StreamEvent<'_>| {};
            agent
                .send_cancellable("Write the note", &mut sink, None)
                .await
                .unwrap();
            assert!(strong.requests().is_empty());
            assert_eq!(chat.requests().len(), 2);
        }

        struct FakeBash;
        #[async_trait::async_trait]
        impl Tool for FakeBash {
            fn name(&self) -> &str {
                "bash"
            }
            fn description(&self) -> &str {
                "run command"
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}, "cwd": {"type": "string"}}})
            }
            fn risk(&self) -> ToolRisk {
                ToolRisk::Exec
            }
            fn prepare(
                &self,
                input: serde_json::Value,
            ) -> std::result::Result<PreparedToolCall, String> {
                Ok(PreparedToolCall::plain("bash", ToolRisk::Exec, input).auto_eligible(true))
            }
            async fn run(&self, _: serde_json::Value) -> std::result::Result<ToolOutcome, String> {
                Ok(ToolOutcome::text("exit 0"))
            }
        }

        struct CodeWriter(&'static str);
        #[async_trait::async_trait]
        impl Tool for CodeWriter {
            fn name(&self) -> &str {
                "write_code"
            }
            fn description(&self) -> &str {
                "write file"
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn risk(&self) -> ToolRisk {
                ToolRisk::Write
            }
            fn prepare(
                &self,
                input: serde_json::Value,
            ) -> std::result::Result<PreparedToolCall, String> {
                Ok(PreparedToolCall::plain_with_preview(
                    "write_code",
                    ToolRisk::Write,
                    input,
                    crate::tools::approval::ApprovalPreview {
                        path: self.0.into(),
                        summary: format!("write {}", self.0),
                        diff: String::new(),
                    },
                ))
            }
            async fn run(&self, _: serde_json::Value) -> std::result::Result<ToolOutcome, String> {
                Ok(ToolOutcome::text("wrote file"))
            }
        }

        #[tokio::test]
        async fn unverified_code_write_triggers_one_verification_nudge_when_bash_is_registered() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["write_code"]),
                    text("Edited src/lib.rs."),
                    calls(&["bash"]),
                    text("Verified with cargo test."),
                ],
            );
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(CodeWriter("src/lib.rs")));
            tools.register(Arc::new(FakeBash));
            let mut agent = Agent::new(chat.clone(), tools)
                .with_approver(Arc::new(AllowApprover))
                .with_policy(Arc::new(Mutex::new(ApprovalPolicy::new(
                    ApprovalMode::Auto,
                ))));
            agent.send("Fix bug", &mut |_| {}).await.unwrap();
            let reqs = chat.requests();
            assert_eq!(reqs.len(), 4);
            assert!(last_text(&reqs[2]).contains("[Zest harness check:"));
        }

        #[tokio::test]
        async fn prose_only_edit_does_not_trigger_verification_nudge() {
            let chat = Replay::new(
                "chat",
                vec![calls(&["write_code"]), text("Updated README.md.")],
            );
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(CodeWriter("README.md")));
            tools.register(Arc::new(FakeBash));
            let mut agent = Agent::new(chat.clone(), tools)
                .with_approver(Arc::new(AllowApprover))
                .with_policy(Arc::new(Mutex::new(ApprovalPolicy::new(
                    ApprovalMode::Auto,
                ))));
            agent.send("Update docs", &mut |_| {}).await.unwrap();
            assert_eq!(chat.requests().len(), 2);
        }

        #[tokio::test]
        async fn unfinished_todos_nudge_once_and_goal_loops_until_goal_met() {
            let todo_store: crate::tools::todo::TodoStore = Arc::default();
            {
                let mut guard = todo_store.lock().unwrap();
                guard.push(crate::tools::todo::TodoItem {
                    id: "1".into(),
                    content: "Pass unit tests".into(),
                    status: crate::tools::todo::TodoStatus::InProgress,
                });
            }
            let chat = Replay::new(
                "chat",
                vec![
                    text("Step 1 done."),
                    Completion {
                        content: vec![serde_json::json!({
                            "type": "tool_use",
                            "id": "todo-1",
                            "name": "todo_write",
                            "input": { "todos": [{ "id": "1", "content": "Pass unit tests", "status": "completed" }] }
                        })],
                        stop_reason: Some("tool_use".into()),
                        usage: Usage::default(),
                        usage_available: false,
                        limits: None,
                        served_model: None,
                        provider_session: None,
                    },
                    text("Almost done."),
                    text("All unit tests pass. [GOAL_MET]"),
                ],
            );
            let mut tools = ToolRegistry::new();
            crate::tools::register_todo_tool(&mut tools, todo_store.clone());
            let mut agent = Agent::new(chat.clone(), tools)
                .with_todo_store(todo_store)
                .with_goal(Some("All unit tests pass".into()));
            agent.send("Finish task", &mut |_| {}).await.unwrap();
            assert!(agent.goal_satisfied());
            let reqs = chat.requests();
            assert_eq!(reqs.len(), 4);
            assert!(last_text(&reqs[1]).contains("Unfinished items remain in `todo_write`"));
            assert!(last_text(&reqs[3]).contains("[Zest goal check:"));
        }

        fn code_agent(chat: Arc<Replay>, approver: Arc<dyn Approver>, mode: ApprovalMode) -> Agent {
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(CodeWriter("src/lib.rs")));
            tools.register(Arc::new(FakeBash));
            Agent::new(chat, tools)
                .with_approver(approver)
                .with_policy(Arc::new(Mutex::new(ApprovalPolicy::new(mode))))
        }

        /// Each round in the usage trace says why it was made and how it ended,
        /// so the cost of a harness note can be read from the trace.
        #[tokio::test]
        async fn usage_trace_labels_harness_rounds_and_records_stop_reasons() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["write_code"]),
                    text("Edited src/lib.rs."),
                    calls(&["bash"]),
                    text("Checked."),
                ],
            );
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            let mut agent = code_agent(chat.clone(), Arc::new(AllowApprover), ApprovalMode::Auto)
                .with_ledger(ledger.clone());
            agent.send("Fix bug", &mut |_| {}).await.unwrap();
            let ledger = ledger.lock().unwrap();
            let requests = &ledger.tasks()[0].requests;
            let triggers: Vec<_> = requests
                .iter()
                .map(|request| request.trigger.as_deref())
                .collect();
            assert_eq!(
                triggers,
                [
                    Some("step"),
                    Some("step"),
                    Some("harness_check"),
                    Some("step")
                ]
            );
            let stops: Vec<_> = requests
                .iter()
                .map(|request| request.stop_reason.as_deref())
                .collect();
            assert_eq!(
                stops,
                [
                    Some("tool_use"),
                    Some("end_turn"),
                    Some("tool_use"),
                    Some("end_turn")
                ]
            );
        }

        /// The Opus 5 line checks its own work; a reminder only buys a round.
        #[tokio::test]
        async fn opus_5_line_gets_no_verification_nudge() {
            let chat = Replay::new(
                "chat",
                vec![calls(&["write_code"]), text("Edited src/lib.rs.")],
            );
            let mut agent = code_agent(chat.clone(), Arc::new(AllowApprover), ApprovalMode::Auto);
            agent.model = "claude-opus-5-5".into();
            agent.send("Fix bug", &mut |_| {}).await.unwrap();
            assert_eq!(chat.requests().len(), 2);
        }

        /// Without a `/goal`, the checklist is the model's own business.
        #[tokio::test]
        async fn unfinished_todos_without_a_goal_do_not_hold_the_turn() {
            let todo_store: crate::tools::todo::TodoStore = Arc::default();
            todo_store
                .lock()
                .unwrap()
                .push(crate::tools::todo::TodoItem {
                    id: "1".into(),
                    content: "Pass unit tests".into(),
                    status: crate::tools::todo::TodoStatus::InProgress,
                });
            let chat = Replay::new("chat", vec![text("Step 1 done.")]);
            let mut tools = ToolRegistry::new();
            crate::tools::register_todo_tool(&mut tools, todo_store.clone());
            let mut agent = Agent::new(chat.clone(), tools).with_todo_store(todo_store);
            agent.send("Finish task", &mut |_| {}).await.unwrap();
            assert_eq!(chat.requests().len(), 1);
        }

        /// One harness check per turn: a `/goal` round does not re-arm it.
        #[tokio::test]
        async fn goal_round_does_not_rearm_the_harness_check() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["write_code"]),
                    text("Edited."),
                    text("Still editing."),
                    text("Done. [GOAL_MET]"),
                ],
            );
            let mut agent = code_agent(chat.clone(), Arc::new(AllowApprover), ApprovalMode::Auto)
                .with_goal(Some("The bug is fixed".into()));
            agent.send("Fix bug", &mut |_| {}).await.unwrap();
            assert!(agent.goal_satisfied());
            let reqs = chat.requests();
            assert_eq!(reqs.len(), 4);
            assert!(last_text(&reqs[2]).contains("[Zest harness check:"));
            assert!(last_text(&reqs[3]).contains("[Zest goal check:"));
        }

        /// Allows writes and refuses everything else, with nobody to ask.
        struct UnattendedWritesOnly;

        #[async_trait]
        impl Approver for UnattendedWritesOnly {
            async fn decide(&self, request: &ApprovalRequest) -> ApprovalDecision {
                if request.risk == ToolRisk::Write {
                    ApprovalDecision::AllowOnce
                } else {
                    ApprovalDecision::Deny
                }
            }
            fn attended(&self) -> bool {
                false
            }
        }

        /// A refusal in an unattended run says so instead of blaming a user,
        /// and still counts as a denied check, so no reminder follows it.
        #[tokio::test]
        async fn unattended_denial_names_the_run_and_suppresses_the_check_nudge() {
            let chat = Replay::new(
                "chat",
                vec![
                    calls(&["write_code"]),
                    calls(&["bash"]),
                    text("Could not run the checks."),
                ],
            );
            let mut agent = code_agent(
                chat.clone(),
                Arc::new(UnattendedWritesOnly),
                ApprovalMode::Manual,
            );
            agent.send("Fix bug", &mut |_| {}).await.unwrap();
            let reqs = chat.requests();
            assert_eq!(reqs.len(), 3);
            let wire = serde_json::to_string(&reqs[2].messages).unwrap();
            assert!(wire.contains("this run is unattended"), "{wire}");
            assert!(!wire.contains("user denied permission"), "{wire}");
        }
    }
}
