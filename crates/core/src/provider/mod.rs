//! Provider abstraction.
//!
//! A provider is one authenticated backend: Anthropic on a Claude login, Codex on
//! a ChatGPT login, or an explicitly configured OpenAI-compatible endpoint. The
//! agent loop must not know which backend it is talking to.
//!
//! Crucially, *how* a provider is reached is an implementation detail behind this
//! trait. Anthropic is reached natively; another backend may be reached through a
//! gateway that re-exposes it as the Messages API. The agent loop cannot tell the
//! difference, which lets a gateway be swapped for a native client later without
//! anything above noticing.

pub mod anthropic;
pub mod claude_aliases;
pub mod claude_cli_version;
pub mod claude_code;
pub(crate) mod claude_control;
pub mod claude_stream;
pub mod codex_app_server;
pub mod codex_models;
pub mod codex_oauth;
pub mod codex_rig;
pub mod driver;
pub mod openai_compatible;
pub mod registry;
pub mod rig_convert;
pub mod session;
pub mod stream_contract;
pub mod turn_spec;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::anthropic::types::{Message, ToolDef, Usage, DEFAULT_MODEL};
use crate::auth::AuthStatus;
use crate::config::ProviderConfig;
use crate::error::Result;
use crate::tools::approval::{ApprovalDecision, ApprovalPolicy};

#[cfg(test)]
static CODEX_SESSION_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct CodexSessionEnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl CodexSessionEnvGuard {
    fn capture() -> Self {
        let lock = CODEX_SESSION_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::env::var_os(crate::codex_oauth::SESSION_ENV);
        Self {
            _lock: lock,
            previous,
        }
    }

    pub(crate) fn set(value: &str) -> Self {
        let guard = Self::capture();
        std::env::set_var(crate::codex_oauth::SESSION_ENV, value);
        guard
    }

    pub(crate) fn unset() -> Self {
        let guard = Self::capture();
        std::env::remove_var(crate::codex_oauth::SESSION_ENV);
        guard
    }
}

#[cfg(test)]
impl Drop for CodexSessionEnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(crate::codex_oauth::SESSION_ENV, value),
            None => std::env::remove_var(crate::codex_oauth::SESSION_ENV),
        }
    }
}

/// Build a picker/validation catalogue from config without loading credentials.
///
/// This used to be a second exhaustive match over [`ProviderConfig`], and it had
/// drifted from the one in `registry::build`. Both now go through the same
/// driver, so a picker that offers a model the provider rejects is no longer
/// expressible.
pub fn descriptor_from_config(provider_id: &str, config: &ProviderConfig) -> ProviderDescriptor {
    driver::driver_for(config).descriptor(provider_id, config)
}

/// Fallback catalogue when a picker id is *not* present in `zest.toml`.
///
/// The one place a provider id legitimately decides anything: there is no
/// config entry, so there is no kind to ask. Everything else goes through
/// [`driver::driver_for`].
pub fn descriptor_for_picker_id(provider_id: &str) -> ProviderDescriptor {
    let (default_model, builtin) = match provider_id {
        "codex" | "codex-chatgpt" => (
            crate::config::DEFAULT_CODEX_MODEL.to_string(),
            CODEX_KNOWN_MODELS,
        ),
        "anthropic" => (DEFAULT_MODEL.to_string(), ANTHROPIC_KNOWN_MODELS),
        "claude" => (DEFAULT_MODEL.to_string(), &[][..]),
        "antigravity" => ("gemini-4-argon".to_string(), &[][..]),
        _ => (DEFAULT_MODEL.to_string(), &[][..]),
    };
    ProviderDescriptor {
        id: provider_id.to_string(),
        default_model: default_model.clone(),
        models: catalogue(&default_model, &[], builtin, EffortPolicy::Standard(&[])),
    }
}

/// Efforts every provider understands today.
pub const STANDARD_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// One selectable model and the efforts it accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    /// When non-empty, only these efforts are valid for this model.
    pub efforts: Vec<String>,
    /// Conservative context window used by the desktop meter. Providers can
    /// still report a measured input count; this is only the model catalogue's
    /// capacity hint.
    #[serde(default)]
    pub context_window: u64,
    /// Whether the model catalogue expects standard function/tool definitions.
    #[serde(default = "default_true")]
    pub supports_tools: bool,
    /// Whether the catalogue explicitly opts into image input.
    #[serde(default)]
    pub supports_vision: bool,
    /// For an alias whose meaning the provider decides, such as Claude Code's
    /// `opus`: the model it last ran as, once a turn has shown it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolves_to: Option<String>,
    /// Set when the vendor CLI that runs this model is known to be too old for
    /// it. The model stays selectable: the version check can be wrong, and the
    /// API's own refusal still reaches the user if it is right.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_cli: Option<CliRequirement>,
}

/// A newer vendor CLI a model needs than the one installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliRequirement {
    /// The CLI's display name, such as "Claude Code".
    pub cli: String,
    /// The oldest version that runs the model.
    pub minimum: String,
    /// The version installed now.
    pub installed: String,
    /// The command that updates the CLI, such as `claude update`.
    pub update: String,
}

fn default_true() -> bool {
    true
}

/// Window used when no family is recognised and the published table has no row.
pub const FALLBACK_CONTEXT_WINDOW: u64 = 128_000;

const CLAUDE_WINDOW: u64 = 1_000_000;
const CLAUDE_HAIKU_WINDOW: u64 = 200_000;
const GEMINI_WINDOW: u64 = 1_048_576;
const GPT_LONG_WINDOW: u64 = 1_050_000;
const GPT_STANDARD_WINDOW: u64 = 272_000;
const GROK_WINDOW: u64 = 256_000;
const OPEN_WEIGHT_LONG_WINDOW: u64 = 1_000_000;

/// Models that check their own work without a reminder, so Zest sends them no
/// pre-finish "run a check" note. Anthropic's migration guidance for the Opus 5
/// line reports that added verification steps raise cost with no accuracy
/// gain. Every other model keeps the note until it is measured.
pub fn verifies_unprompted(model: &str) -> bool {
    model.to_ascii_lowercase().contains("claude-opus-5")
}

/// Models that take Anthropic's server-side refusal fallback,
/// `fallbacks: "default"`. Anthropic recommends it for every caller of the
/// Opus 5 line; other models are left as they were.
pub fn takes_server_fallback(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("claude-opus-5")
}

/// How long a CLI provider gets to answer its `initialize` handshake.
///
/// `timeout_secs` is a limit on silence during a turn, 900 s by default, and
/// it also covered start-up: a CLI that hung while starting held the chat for
/// fifteen minutes before anything said so. Starting takes seconds; a minute
/// leaves room for a cold start through an npm shim.
pub(crate) const CLI_STARTUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A CLI that did not finish its handshake in time, said so in plain words.
pub(crate) fn cli_startup_error(
    cli: &str,
    limit: std::time::Duration,
    error: crate::error::HarnessError,
) -> crate::error::HarnessError {
    match error {
        crate::error::HarnessError::StreamIdleTimeout => crate::error::HarnessError::Stream {
            kind: format!("{}startup_timeout", crate::error::PROVIDER_MESSAGE_PREFIX),
            message: format!(
                "{cli} did not finish starting within {} seconds.",
                limit.as_secs()
            ),
        },
        other => other,
    }
}

/// The JSON-RPC `error` for a request a CLI sent that Zest does not handle.
///
/// A wrong-shaped `result` (Codex got `{"decision":"decline"}` for anything
/// unknown) leaves the CLI to fail on parsing it or to wait. "Method not found"
/// is the answer JSON-RPC defines.
pub(crate) fn method_not_found(method: &str) -> Value {
    serde_json::json!({
        "code": -32601,
        "message": format!("Zest does not handle `{method}`."),
    })
}

/// Conservative built-in capacities for the models Zest knows without model
/// discovery. Explicit provider catalogues remain authoritative for model ids;
/// these values only keep the UI honest when no capacity was configured.
///
/// Recognised families use published API windows. An
/// unrecognised id stays at [`FALLBACK_CONTEXT_WINDOW`] unless the LiteLLM
/// cache, loaded at rate refresh, has a larger `max_input_tokens`.
pub fn context_window_for_model(model: &str) -> u64 {
    let heuristic = heuristic_context_window(model);
    if heuristic > FALLBACK_CONTEXT_WINDOW {
        return heuristic;
    }
    crate::rates::published_context_window(model)
        .filter(|window| *window > heuristic)
        .unwrap_or(heuristic)
}

fn heuristic_context_window(model: &str) -> u64 {
    let model = model.to_ascii_lowercase();
    let model = model.as_str();

    if model.contains("haiku-5-5") {
        return CLAUDE_WINDOW;
    }
    if model.contains("haiku") {
        return CLAUDE_HAIKU_WINDOW;
    }
    if model.contains("claude") || matches!(model, "sonnet" | "opus" | "fable" | "mythos") {
        return CLAUDE_WINDOW;
    }
    if model.contains("gemini") {
        return GEMINI_WINDOW;
    }
    if model.contains("grok") {
        // Hosts serving Grok have offered 256K (Cursor did); the xAI API is
        // 500K. Overflowing the host is worse than compacting a little early on
        // a direct Grok endpoint.
        return GROK_WINDOW;
    }
    if model.contains("gpt-6")
        || model.contains("gpt-5.6")
        || model.contains("gpt-5.5")
        || (model.contains("gpt-5.4") && !model.contains("mini") && !model.contains("nano"))
    {
        return GPT_LONG_WINDOW;
    }
    if model.contains("gpt-5.4-mini")
        || model.contains("gpt-5.4-nano")
        || model.contains("gpt-5.3")
        || model.contains("gpt-5.2")
        || model.contains("gpt-5.1")
        || model.contains("gpt-5-mini")
        || model.contains("codex")
    {
        return GPT_STANDARD_WINDOW;
    }
    if model.contains("kimi") || model.contains("glm") || model.contains("deepseek") {
        return OPEN_WEIGHT_LONG_WINDOW;
    }
    FALLBACK_CONTEXT_WINDOW
}

fn model_spec(id: String, efforts: Vec<String>) -> ModelSpec {
    let supports_vision = model_supports_vision(&id);
    ModelSpec {
        context_window: context_window_for_model(&id),
        id,
        efforts,
        supports_tools: true,
        supports_vision,
        resolves_to: None,
        needs_cli: None,
    }
}

pub(super) fn model_supports_vision(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(lower.as_str());
    bare.starts_with("claude-")
        || matches!(bare, "opus" | "sonnet" | "haiku" | "fable" | "mythos")
        || bare.starts_with("gpt-5")
        || bare.starts_with("gpt-6")
        || bare.starts_with("gpt-4o")
        || bare.starts_with("gemini-")
        // DeepSeek V4 Pro takes no images; the retired V4 Flash names are
        // served by V4.1 Flash, which does.
        || bare == "deepseek-flash"
        || bare.starts_with("deepseek-v4-flash")
        || bare.starts_with("deepseek-v4.1-flash")
        || bare.starts_with("grok-4")
}

/// Static catalogue a provider exposes for pickers and session validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub default_model: String,
    pub models: Vec<ModelSpec>,
}

/// How to move a saved chat onto another provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadProviderHandoff {
    /// Already on the target.
    Stay,
    /// Both sides use Zest's loop: keep this thread, rewrite at the wire.
    InPlace,
    /// A CLI owns one side: copy the transcript into a new thread.
    Copy,
}

/// Decide whether this chat can keep its id when the parent provider changes.
///
/// A missing current config is treated as copy: we cannot tell if that owner
/// was a CLI session, and guessing in-place would strand their cursor.
pub fn thread_provider_handoff(
    current_owner: Option<&str>,
    target: &str,
    current: Option<&ProviderConfig>,
    target_config: &ProviderConfig,
) -> ThreadProviderHandoff {
    if current_owner == Some(target) {
        return ThreadProviderHandoff::Stay;
    }
    match current {
        Some(current) if !current.owns_agent_loop() && !target_config.owns_agent_loop() => {
            ThreadProviderHandoff::InPlace
        }
        _ => ThreadProviderHandoff::Copy,
    }
}

/// Longest CLI-written reason quoted in a turn error.
const MAX_CLI_REASON_CHARS: usize = 400;

/// A failure a CLI provider described itself, worded for the chat.
///
/// The CLI wrote the reason ("thread not found", "Authentication required", a
/// model it cannot serve), so it is tagged as provider text rather than
/// becoming "The provider could not complete the request. Try again." Clipped,
/// because Codex answers an unknown method by listing every method it knows.
pub(crate) fn cli_failure(kind: &str, message: &str) -> crate::error::HarnessError {
    let message = message.trim();
    let message = if message.chars().count() <= MAX_CLI_REASON_CHARS {
        message.to_string()
    } else {
        let clipped: String = message.chars().take(MAX_CLI_REASON_CHARS - 1).collect();
        format!("{clipped}…")
    };
    crate::error::HarnessError::Stream {
        kind: format!("{}{kind}", crate::error::PROVIDER_MESSAGE_PREFIX),
        message,
    }
}

/// Normalize UI / env effort aliases to the wire form.
pub fn normalize_effort(effort: &str) -> String {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" => {
            effort.trim().to_ascii_lowercase()
        }
        "extra" | "extra high" | "extra_high" => "xhigh".into(),
        "med" => "medium".into(),
        _ => "high".into(),
    }
}

/// Built-in catalogue for the native Anthropic API, default first.
///
/// Only models that take adaptive thinking and `output_config.effort`, because
/// every Zest turn sends both. Claude Haiku 4.5 takes neither and would reject
/// its first request, so it is reachable only by naming it in `zest.toml`.
pub const ANTHROPIC_KNOWN_MODELS: &[&str] = &[
    DEFAULT_MODEL,
    "claude-fable-5-2",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-mythos-5-2",
    "claude-fable-5-1",
    "claude-opus-5",
    "claude-sonnet-5",
];

/// Built-in Codex catalogue used when `zest.toml` omits `models` for provider `codex`.
///
/// Mirrors what `codex app-server` lists in `model/list` without hidden models,
/// newest first. The ChatGPT sign-in has no such list, so this is its whole
/// catalogue; the Codex CLI's own answer replaces it once the CLI has replied.
/// GPT-5.6 Sol and Terra are hidden there and upgrade to GPT-6.2 Sol and
/// GPT-6.1 Terra (see `codex_models::fallback`).
pub const CODEX_KNOWN_MODELS: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.1-terra",
    "gpt-6.1-sol",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-luna",
];

/// Whether a provider exposes a reasoning-effort selector, and which levels.
///
/// This replaces a pair of near-identical builders whose only difference was
/// whether they hard-coded an empty effort list. Naming the policy makes the
/// asymmetry a decision rather than a choice of function.
#[derive(Debug, Clone, Copy)]
pub enum EffortPolicy<'a> {
    /// The wire protocol carries no effort field, so advertising a selector
    /// would look authoritative while changing nothing.
    Unsupported,
    /// [`STANDARD_EFFORTS`], narrowed by a non-empty per-provider allow-list.
    Standard(&'a [String]),
}

impl EffortPolicy<'_> {
    fn levels(self, model_id: &str) -> Vec<String> {
        match self {
            Self::Unsupported => Vec::new(),
            Self::Standard([]) => default_efforts_for_model(model_id),
            Self::Standard(allowed) => allowed.to_vec(),
        }
    }
}

/// Standard reasoning levels, including `none` or `ultra` only for models that publish them.
pub(super) fn default_efforts_for_model(model_id: &str) -> Vec<String> {
    let lower = model_id.to_ascii_lowercase();
    let mut levels = Vec::with_capacity(STANDARD_EFFORTS.len() + 2);
    if matches!(lower.as_str(), "gpt-6-sol" | "gpt-6-luna") {
        levels.push("none".to_string());
    }
    levels.extend(STANDARD_EFFORTS.iter().map(|level| (*level).to_string()));
    if matches!(
        lower.as_str(),
        "gpt-6.3-astra"
            | "gpt-6.2-sol"
            | "gpt-6.2-astra"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-sol"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
    ) {
        levels.push("ultra".to_string());
    }
    levels
}

/// The one catalogue builder.
///
/// `models` is the entry's allow-list. When it is empty the provider's own
/// `builtin` ids are used, and when *that* is empty too, only `default_model` is
/// accepted. `default_model` is always present and always first, because a
/// configured default the catalogue rejects is a startup failure.
///
/// `builtin` is passed in rather than looked up. It used to be selected by
/// matching `provider_id == "codex"`, so a `codex_cli` entry under any other
/// name silently lost its catalogue, and an unrelated provider *named* `codex`
/// silently gained one. Capability belongs to the kind, not to the id.
pub fn catalogue(
    default_model: &str,
    models: &[String],
    builtin: &[&str],
    efforts: EffortPolicy<'_>,
) -> Vec<ModelSpec> {
    let mut ids: Vec<String> = if !models.is_empty() {
        models.to_vec()
    } else if !builtin.is_empty() {
        builtin.iter().map(|id| (*id).to_string()).collect()
    } else {
        vec![default_model.to_string()]
    };
    if !ids.iter().any(|id| id == default_model) {
        ids.insert(0, default_model.to_string());
    }
    ids.into_iter()
        .map(|id| {
            let levels = efforts.levels(&id);
            model_spec(id, levels)
        })
        .collect()
}

fn validate_against(
    models: &[ModelSpec],
    provider_id: &str,
    model: &str,
    effort: &str,
) -> std::result::Result<(), String> {
    let spec = models.iter().find(|m| m.id == model).ok_or_else(|| {
        let known: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        format!(
            "model `{model}` is not supported by provider `{provider_id}` (known: {})",
            known.join(", ")
        )
    })?;
    if !spec.efforts.is_empty() && !spec.efforts.iter().any(|e| e == effort) {
        return Err(format!(
            "effort `{effort}` is not supported for model `{model}` on provider `{provider_id}` (known: {})",
            spec.efforts.join(", ")
        ));
    }
    Ok(())
}

/// The system prompt, split at the only place a cache breakpoint can sit.
///
/// `cacheable` is fixed for the whole session and is the largest stable block
/// of any request. `volatile` describes the machine the session runs on —
/// working directory, git branch, top-level tree — which differs between
/// sessions in the same project. Kept in one string the two are indivisible,
/// so switching a branch and reopening a thread throws away the entire system
/// prompt to re-report one line of it.
///
/// Splitting them cannot make the volatile half free: it still precedes every
/// message, so a change there costs the conversation prefix. What it buys is
/// the part worth protecting — the base prompt, project docs, and skills all
/// survive, and those dwarf the environment block.
///
/// Providers with no notion of a breakpoint render the two in order via
/// [`Self::text`] and see exactly what they saw before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemPrompt {
    pub cacheable: String,
    /// Rendered after `cacheable`, past any breakpoint. Often empty.
    pub volatile: String,
}

impl SystemPrompt {
    /// A prompt that is stable all the way through, which is the common case
    /// for everything except a project-aware session.
    pub fn new(cacheable: impl Into<String>) -> Self {
        Self {
            cacheable: cacheable.into(),
            volatile: String::new(),
        }
    }

    pub fn with_volatile(mut self, volatile: impl Into<String>) -> Self {
        self.volatile = volatile.into();
        self
    }

    /// Both halves as one string, in the order the model reads them.
    pub fn text(&self) -> String {
        if self.volatile.is_empty() {
            return self.cacheable.clone();
        }
        format!("{}\n\n{}", self.cacheable, self.volatile)
    }

    /// Characters in [`Self::text`], without building it.
    ///
    /// The context meter needs the length on every refresh and nothing else;
    /// rendering tens of kilobytes of prompt to count them and dropping the
    /// copy a line later is a cost with no reader.
    pub fn char_len(&self) -> usize {
        let separator = if self.volatile.is_empty() { 0 } else { 2 };
        self.cacheable.chars().count() + separator + self.volatile.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.cacheable.is_empty() && self.volatile.is_empty()
    }
}

impl From<String> for SystemPrompt {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for SystemPrompt {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

/// One model turn, described without reference to any provider's wire format.
///
/// `effort` and `thinking` are *requests*, not commands. A provider maps them
/// onto its own controls or ignores them — which is why the agent loop no longer
/// carries a flag for whether the backend understands Anthropic's extensions.
#[derive(Clone)]
pub struct TurnRequest {
    pub model: String,
    pub system: Option<SystemPrompt>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    /// Whether the model may actually call anything in `tools`.
    ///
    /// Maintenance turns — compaction, summarisation — want the tool list on
    /// the wire so their prompt prefix still matches a normal turn and hits the
    /// same cache, while never invoking a tool. Sending an empty list instead
    /// would change the prompt from its first byte and cost a second full-price
    /// copy of the prefix. Providers that run their own tool loop ignore this.
    pub allow_tool_use: bool,
    /// Budgets reasoning *and* response text together on providers that think.
    pub max_tokens: u32,
    pub effort: Option<String>,
    pub thinking: bool,
    /// Provider-owned continuation cursor. Only providers that explicitly
    /// support a durable session may persist one; it never contains auth.
    pub provider_session: Option<ProviderSessionRef>,
    /// Host for provider-originated approvals/questions. A missing host means
    /// the provider must fail closed for interactive requests.
    pub interaction: Option<Arc<dyn ProviderInteractionHost>>,
    /// When set, the provider races the HTTP/SSE work against this token and
    /// aborts the body on cancel (drop).
    pub cancel: Option<crate::cancel::CancelToken>,
}

impl TurnRequest {
    /// The approval mode the chat is in, as the turn's approval host reports it.
    /// `None` for a hostless turn (delegated workers, maintenance), which keeps a
    /// provider's own configured mode.
    pub fn approval_mode(&self) -> Option<crate::tools::approval::ApprovalMode> {
        let policy = self.interaction.as_ref()?.approval_policy()?;
        let mode = policy.lock().ok()?.mode();
        Some(mode)
    }
}

/// Non-secret provider session reference persisted with a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderSessionRef {
    /// One-shot fork requests. Completions return a normal child cursor.
    CodexAppServerFork {
        thread_id: String,
    },
    ClaudeCodeFork {
        session_id: String,
        model: String,
    },
    CodexAppServer {
        thread_id: String,
    },
    /// A Claude Code session, plus the model it was opened under.
    ///
    /// The model is part of the reference rather than checked elsewhere because
    /// a session holds a history *and* the model that produced it. Resuming one
    /// under a different model would answer from a conversation that model
    /// never had, and the CLI would do it without complaining.
    ClaudeCode {
        session_id: String,
        model: String,
    },
}

impl ProviderSessionRef {
    /// Never resume the parent's mutable session for a side conversation.
    pub fn for_side_conversation(&self) -> Option<Self> {
        match self {
            Self::CodexAppServer { thread_id } => Some(Self::CodexAppServerFork {
                thread_id: thread_id.clone(),
            }),
            Self::ClaudeCode { session_id, model } => Some(Self::ClaudeCodeFork {
                session_id: session_id.clone(),
                model: model.clone(),
            }),
            _ => None,
        }
    }
}

/// `kind` tags of saved session references whose provider Zest no longer has.
/// Cursor (`cursor_acp`) was removed; chats saved on it must still open.
const RETIRED_SESSION_KINDS: &[&str] = &["cursor_acp"];

/// Read a saved [`ProviderSessionRef`], dropping one whose provider was removed.
///
/// Failing on a retired kind would set the whole chat aside as corrupt, yet no
/// provider can resume that session anyway. It reads as no session, so the next
/// turn starts a fresh one. Any other shape still fails: a damaged reference
/// for a provider Zest has is not silently forgotten.
pub(crate) fn deserialize_saved_session<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<ProviderSessionRef>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let Some(value) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let kind = value.get("kind").and_then(Value::as_str);
    if kind.is_some_and(|kind| RETIRED_SESSION_KINDS.contains(&kind)) {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(D::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCommandRequest {
    pub approval_id: String,
    pub command: String,
    pub cwd: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFileChangeRequest {
    pub approval_id: String,
    pub path: Option<String>,
    pub diff: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuestionRequest {
    pub id: String,
    pub prompt: String,
    pub choices: Vec<String>,
    pub multiple: bool,
}

/// Narrow interaction seam shared by native CLI providers and the desktop.
/// Implementations must return `false`/`None` when the request cannot be
/// represented safely; providers must never guess an approval.
#[async_trait]
pub trait ProviderInteractionHost: Send + Sync {
    /// Shared session policy, when the front-end has one. Claude Code consults
    /// this before drawing a card so "Allow for session" and Auto actually stick.
    fn approval_policy(&self) -> Option<Arc<std::sync::Mutex<ApprovalPolicy>>> {
        None
    }

    async fn prepare_command_approval(&self, _approval_id: &str) {}

    async fn approve_command(&self, _request: ProviderCommandRequest) -> bool {
        false
    }

    async fn decide_command(&self, request: ProviderCommandRequest) -> ApprovalDecision {
        if self.approve_command(request).await {
            ApprovalDecision::AllowOnce
        } else {
            ApprovalDecision::Deny
        }
    }

    async fn prepare_file_change_approval(&self, _approval_id: &str) {}

    async fn approve_file_change(&self, _request: ProviderFileChangeRequest) -> bool {
        false
    }

    async fn decide_file_change(&self, request: ProviderFileChangeRequest) -> ApprovalDecision {
        if self.approve_file_change(request).await {
            ApprovalDecision::AllowOnce
        } else {
            ApprovalDecision::Deny
        }
    }

    async fn prepare_question(&self, _question_id: &str) {}

    async fn answer_question(&self, _request: ProviderQuestionRequest) -> Option<Vec<String>> {
        None
    }
}

/// Whether a provider can continue a durable stream after the process that
/// started it has gone away. Existing providers default to unsupported until
/// their wire protocol exposes a real, non-secret resume mechanism.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeSupport {
    #[default]
    Unsupported,
    ProviderManaged,
}

/// Provider-owned, non-secret cursor for a durable stream.
///
/// Providers must never place credentials or bearer material in this record.
/// It is persisted with the run so a future resume implementation can identify
/// the provider-side stream without changing the thread transcript format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeHandle {
    pub provider_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl ResumeHandle {
    pub fn new(provider_run_id: impl Into<String>) -> Self {
        Self {
            provider_run_id: provider_run_id.into(),
            cursor: None,
        }
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }
}

/// Incremental output, for rendering. Everything here is also present in the
/// final `Completion` — a front-end that ignores these still gets a correct turn.
#[derive(Debug)]
pub enum StreamEvent<'a> {
    Text(&'a str),
    Thinking(&'a str),
    /// Activity owned by a provider's internal agent loop.
    ///
    /// This is intentionally distinct from `ToolCallStart`/`ToolCallResult`:
    /// those variants are Zest tool lifecycle events and cause the Agent to
    /// coordinate local tool execution. Provider-owned activity is display
    /// metadata only; the provider remains responsible for running it.
    ProviderActivity {
        id: &'a str,
        title: &'a str,
        status: &'a str,
    },
    ToolCallStart {
        name: &'a str,
        id: &'a str,
    },
    /// UI-only metadata becomes available after the complete tool input is
    /// prepared, before approval or execution begins.
    ToolCallUpdate {
        name: &'a str,
        id: &'a str,
        metadata: crate::tools::ToolMetadata,
    },
    /// Emitted after a local tool finishes. `summary` is a short preview of the body.
    /// `metadata` is a typed UI/persist side-channel (never model wire content).
    ToolCallResult {
        name: &'a str,
        id: &'a str,
        summary: &'a str,
        is_error: bool,
        path: Option<&'a str>,
        diff: Option<&'a str>,
        metadata: Option<crate::tools::ToolMetadata>,
    },
    /// A provider-independent interactive question requested by the model.
    /// The agent waits for the front-end answer before emitting the matching
    /// tool result and continuing the turn.
    QuestionNeeded {
        question_id: String,
        tool_call_id: String,
        prompt: String,
        choices: Vec<String>,
        multiple: bool,
        placeholder: Option<String>,
    },
    /// The endpoint served a different model than the one asked for.
    ///
    /// Emitted at most once per turn and **only on disagreement** — silence
    /// means the request was honoured. Worth surfacing because nothing else can
    /// tell you: a gateway may route anywhere, and a model's own account of
    /// which model it is amounts to a guess.
    ModelSubstituted {
        requested: String,
        served: String,
    },
    /// Provider checkpoint for a future durable-resume implementation. This is
    /// persistence metadata, not user-visible chat content.
    ResumeHandle(ResumeHandle),
    /// A gated tool is waiting on the user (write/exec). Owned strings so the
    /// preview can outlive the tool-call stack frame.
    ApprovalNeeded {
        approval_id: String,
        tool_name: String,
        tool_call_id: String,
        risk: crate::tools::approval::ToolRisk,
        path: String,
        summary: String,
        diff: String,
    },
}

/// Throughput headroom as reported by the provider.
///
/// This answers "can I send right now", **not** "how much of my plan is left".
/// Those are different numbers and merging them produces a confident lie — see
/// `memory/decisions.md`. Account quota is provider-specific and must remain
/// separate from these short-window counters. Some adapters may attach an
/// independently reported account window, but a missing value must never be
/// filled with local usage.
///
/// `None` on a provider means it reports nothing, which is itself information the
/// ledger has to represent rather than silently treat as zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub requests_limit: Option<u64>,
    pub requests_remaining: Option<u64>,
    pub requests_reset: Option<String>,
    /// Generic token window fields used by OpenAI-compatible APIs. Anthropic
    /// exposes separate input/output fields below instead.
    #[serde(default)]
    pub tokens_limit: Option<u64>,
    #[serde(default)]
    pub tokens_remaining: Option<u64>,
    pub input_tokens_remaining: Option<u64>,
    pub output_tokens_remaining: Option<u64>,
    /// RFC 3339, stored raw. Nothing parses dates yet, so no date dependency.
    pub tokens_reset: Option<String>,
    pub retry_after_secs: Option<u64>,
    /// Optional account-window data emitted by a CLI provider, such as
    /// Claude Code's `rate_limit_event`. These are separate from API
    /// throughput counters above because they use a different wire shape.
    #[serde(default)]
    pub quota_window: Option<String>,
    #[serde(default)]
    pub quota_status: Option<String>,
    #[serde(default)]
    pub quota_used_percent: Option<f64>,
    #[serde(default)]
    pub quota_reset_at: Option<u64>,
    #[serde(default)]
    pub quota_overage_status: Option<String>,
    #[serde(default)]
    pub quota_overage_reset_at: Option<u64>,
    #[serde(default)]
    pub quota_is_using_overage: Option<bool>,
}

impl RateLimitSnapshot {
    /// True when the provider reported nothing at all.
    pub fn is_empty(&self) -> bool {
        self.requests_limit.is_none()
            && self.requests_remaining.is_none()
            && self.requests_reset.is_none()
            && self.tokens_limit.is_none()
            && self.tokens_remaining.is_none()
            && self.input_tokens_remaining.is_none()
            && self.output_tokens_remaining.is_none()
            && self.tokens_reset.is_none()
            && self.retry_after_secs.is_none()
            && self.quota_window.is_none()
            && self.quota_status.is_none()
            && self.quota_used_percent.is_none()
            && self.quota_reset_at.is_none()
            && self.quota_overage_status.is_none()
            && self.quota_overage_reset_at.is_none()
            && self.quota_is_using_overage.is_none()
    }
}

/// Stop reason for a response whose stream failed after visible text arrived.
///
/// The provider keeps the text the user already saw instead of failing the
/// turn, and the agent asks the model to carry on from where it stopped.
pub const STREAM_INTERRUPTED: &str = "stream_interrupted";

#[derive(Debug)]
pub struct Completion {
    /// The assistant turn's content blocks, in index order. Push this back into
    /// the message history verbatim.
    pub content: Vec<Value>,
    pub stop_reason: Option<String>,
    pub usage: Usage,
    /// Whether the endpoint actually reported token usage for this turn.
    pub usage_available: bool,
    pub limits: Option<RateLimitSnapshot>,
    /// The model the endpoint says actually served this turn.
    ///
    /// Distinct from the model that was *requested*, and the only trustworthy
    /// statement of which one ran: asking the model itself yields a guess, and a
    /// gateway is free to route a request anywhere. `None` means the endpoint
    /// did not say, which is not the same as agreeing.
    pub served_model: Option<String>,
    /// Updated provider-owned session reference. Persist only after the
    /// surrounding turn reaches a successful terminal state.
    pub provider_session: Option<ProviderSessionRef>,
}

/// Send the smallest possible real turn, to find out whether this provider can
/// actually serve one.
///
/// Presence of a credentials file is not the same as a working session: a
/// gateway can hold an account it has put into cooldown, or a key can be
/// revoked, and neither shows up on disk. The only honest way to say "signed
/// in" is to have been served.
///
/// Costs a few tokens, so this belongs on an explicit action — after a sign-in,
/// not on every render.
pub async fn probe(provider: &dyn Provider, model: &str) -> Result<()> {
    let request = TurnRequest {
        model: model.to_string(),
        system: None,
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        allow_tool_use: false,
        max_tokens: 1,
        effort: None,
        // Thinking would ignore max_tokens: 1 and make the cheapest possible
        // probe an expensive one.
        thinking: false,
        provider_session: None,
        interaction: None,
        cancel: None,
    };
    let mut sink = |_: StreamEvent<'_>| {};
    match provider.stream_turn(&request, &mut sink).await {
        Ok(_) => Ok(()),
        // `max_tokens` is the expected way for this to end: the turn was
        // served, which is the entire question being asked.
        Err(crate::error::HarnessError::StoppedEarly(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Providers with a mutable live connection need a separate transport for
    /// side conversations. Stateless adapters can share their client.
    fn side_conversation_provider(&self) -> Option<Arc<dyn Provider>> {
        None
    }

    /// Stable identifier used by configuration and the usage ledger.
    fn id(&self) -> &str;

    fn default_model(&self) -> &str;

    /// Models this provider accepts, with per-model effort allow-lists.
    ///
    /// Default: only [`Self::default_model`] with [`STANDARD_EFFORTS`].
    fn models(&self) -> Vec<ModelSpec> {
        catalogue(self.default_model(), &[], &[], EffortPolicy::Standard(&[]))
    }

    /// Picker / validation view of this provider.
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: self.id().to_string(),
            default_model: self.default_model().to_string(),
            models: self.models(),
        }
    }

    /// Reject unknown model / effort pairs before a turn spends quota.
    fn validate_selection(&self, model: &str, effort: &str) -> std::result::Result<(), String> {
        validate_against(&self.models(), self.id(), model, effort)
    }

    /// The model this provider offers in place of one it no longer lists.
    ///
    /// Consulted only for a *remembered* choice, so a model dropped from the
    /// catalogue moves to its successor instead of to the provider default,
    /// which may be a different family. Default: none.
    fn successor_model(&self, _model: &str) -> Option<String> {
        None
    }

    /// Whether this provider can be used right now. Rendered by the launch
    /// picker and checked before starting a parent conversation here.
    fn auth_status(&self) -> AuthStatus;

    /// Whether Auto has this provider's own model review a command or browser
    /// action before asking the person, as Claude's Auto does. For endpoints
    /// with no reviewer of their own, such as DeepSeek; see [`crate::auto_review`].
    fn reviews_auto_approvals(&self) -> bool {
        false
    }

    /// Whether this provider owns the model/tool loop itself, as Claude Code
    /// does through its authenticated CLI runtime. Such a provider receives
    /// the parent conversation but must not be given Zest's local tool loop or
    /// the explicit external-delegation tool.
    fn owns_agent_loop(&self) -> bool {
        false
    }

    /// Whether this provider keeps a process running between turns that its next turn uses,
    /// as the Codex app-server and Claude Code do. A front-end that builds a runtime for every turn keeps
    /// such a provider in a [`registry::ProviderPool`], or each turn starts the process again.
    fn keeps_warm_process(&self) -> bool {
        false
    }

    /// Gets ready for the turn `next` describes (its messages are left out) before it is sent,
    /// so it does not wait: the Codex app-server starts and opens the chat's thread, and Claude
    /// Code starts and resumes the chat's session. Only a
    /// provider that [keeps a process](Self::keeps_warm_process) does anything.
    async fn warm_up(&self, _next: &TurnRequest) -> Result<()> {
        Ok(())
    }

    /// Whether the endpoint honours Anthropic prompt caching (`cache_control`).
    ///
    /// Defaults to false, which is the honest answer for anything that is not
    /// Anthropic's own API. A gateway fronting a GPT or Gemini backend has no
    /// equivalent, and sending the field there is at best ignored and at worst
    /// a 400.
    fn supports_prompt_cache(&self) -> bool {
        false
    }

    /// Whether this provider can resume a stream after a process restart.
    fn resume_support(&self) -> ResumeSupport {
        ResumeSupport::Unsupported
    }

    /// Continue a provider-owned stream from a durable handle.
    ///
    /// The default keeps current providers safe and explicit: a provider must
    /// opt in only after its protocol can prove that the handle is sufficient.
    async fn resume_turn(
        &self,
        _req: &TurnRequest,
        _handle: &ResumeHandle,
        _on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion> {
        Err(crate::error::HarnessError::Other(format!(
            "provider `{}` does not support durable stream resume",
            self.id()
        )))
    }

    /// The callback must be `Send`: provider futures are `Send` so that delegated
    /// sub-agents can run concurrently on the tokio runtime.
    async fn stream_turn(
        &self,
        req: &TurnRequest,
        on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
    ) -> Result<Completion>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_opus_5_line_skips_the_verification_reminder_and_takes_fallbacks() {
        for model in ["claude-opus-5-5", "claude-opus-5", "CLAUDE-OPUS-5-5"] {
            assert!(verifies_unprompted(model), "{model}");
            assert!(takes_server_fallback(model), "{model}");
        }
        for model in [
            "claude-sonnet-5-5",
            "claude-opus-4-8",
            "gpt-5.6-sol",
            "chat",
        ] {
            assert!(!verifies_unprompted(model), "{model}");
            assert!(!takes_server_fallback(model), "{model}");
        }
    }

    #[test]
    fn empty_models_list_accepts_only_default() {
        let cat = catalogue("gpt-5.6-sol", &[], &[], EffortPolicy::Standard(&[]));
        assert_eq!(cat.len(), 1);
        assert_eq!(cat[0].id, "gpt-5.6-sol");
        assert!(cat[0].efforts.contains(&"high".into()));
    }

    #[test]
    fn models_list_includes_default_if_missing() {
        let models = vec!["gpt-5.4".into()];
        let cat = catalogue(
            "gpt-5.6-sol",
            &models,
            &[],
            EffortPolicy::Standard(&["low".to_string()]),
        );
        assert_eq!(cat[0].id, "gpt-5.6-sol");
        assert_eq!(cat[1].id, "gpt-5.4");
        assert_eq!(cat[0].efforts, vec!["low".to_string()]);
    }

    #[test]
    fn codex_builtin_catalogue_includes_luna() {
        let cat = catalogue(
            "gpt-6.3-astra",
            &[],
            CODEX_KNOWN_MODELS,
            EffortPolicy::Standard(&[]),
        );
        assert!(cat.iter().any(|m| m.id == "gpt-6-luna"));
        assert!(cat.iter().any(|m| m.id == "gpt-5.6-luna"));
    }

    #[test]
    fn other_gateway_empty_models_stays_default_only() {
        let cat = catalogue("gpt-5.6-sol", &[], &[], EffortPolicy::Standard(&[]));
        assert_eq!(cat.len(), 1);
        assert_eq!(cat[0].id, "gpt-5.6-sol");
    }

    #[test]
    fn zest_loop_chats_stay_on_the_same_thread() {
        let config = crate::config::Config::parse(
            r#"
[providers.codex]
kind = "codex_oauth"
model = "gpt-5.6-luna"

[providers.deepseek]
kind = "openai_compatible"
base_url = "https://api.deepseek.com"
model = "deepseek-v4-flash"
"#,
        )
        .unwrap();
        let codex = config.providers.get("codex").unwrap();
        let deepseek = config.providers.get("deepseek").unwrap();
        assert!(!codex.owns_agent_loop());
        assert!(!deepseek.owns_agent_loop());
        assert_eq!(
            thread_provider_handoff(Some("codex"), "deepseek", Some(codex), deepseek),
            ThreadProviderHandoff::InPlace
        );
        assert_eq!(
            thread_provider_handoff(Some("codex"), "codex", Some(codex), codex),
            ThreadProviderHandoff::Stay
        );
    }

    #[test]
    fn a_cli_chat_is_copied_instead_of_reassigned() {
        let config = crate::config::Config::parse(
            r#"
[providers.codex]
kind = "codex_cli"
model = "gpt-5.6-sol"

[providers.deepseek]
kind = "openai_compatible"
base_url = "https://api.deepseek.com"
model = "deepseek-v4-flash"
"#,
        )
        .unwrap();
        let cli = config.providers.get("codex").unwrap();
        let deepseek = config.providers.get("deepseek").unwrap();
        assert!(cli.owns_agent_loop());
        assert_eq!(
            thread_provider_handoff(Some("codex"), "deepseek", Some(cli), deepseek),
            ThreadProviderHandoff::Copy
        );
        assert_eq!(
            thread_provider_handoff(Some("deepseek"), "codex", Some(deepseek), cli),
            ThreadProviderHandoff::Copy
        );
        assert_eq!(
            thread_provider_handoff(Some("codex"), "deepseek", None, deepseek),
            ThreadProviderHandoff::Copy
        );
    }

    #[test]
    fn openai_compatible_catalogue_does_not_advertise_effort_controls() {
        let cat = catalogue(
            "deepseek-v4-flash",
            &["deepseek-v4-flash".into(), "deepseek-v4-pro".into()],
            &[],
            EffortPolicy::Unsupported,
        );
        assert_eq!(cat.len(), 2);
        assert!(cat.iter().all(|model| model.efforts.is_empty()));
    }

    /// The picker and the live provider must agree about what is selectable, for
    /// **every** kind.
    ///
    /// Two independent matches over the same config had drifted:
    /// `descriptor_from_config` built the catalogue from the configured model
    /// alone, while `AnthropicProvider::native(..).with_default_model(..)`
    /// *prepended* it to a catalogue that already held `DEFAULT_MODEL`. A user
    /// with `model = "claude-haiku-5"` saw one model in the picker and could
    /// select two at runtime.
    ///
    /// The first version of this test checked `anthropic` only, and a second
    /// instance of the same bug walked straight through it: `claude_code` kept a
    /// private `BUILTIN_MODELS` fallback the driver could not see, so an entry
    /// with no `models` list offered `[sonnet]` and accepted
    /// `[sonnet, opus, haiku]`. Found by running a real config through both
    /// paths, not by this test — hence the table.
    #[test]
    fn the_picker_catalogue_matches_the_live_provider_catalogue() {
        std::env::set_var("ZEST_TEST_DRIFT_KEY", "present");
        // One entry per kind, each exercising the *omitted* optional fields,
        // because that is where a hidden default hides.
        let cases = [
            (
                "house",
                "[providers.house]\nkind = \"anthropic\"\napi_key_env = \"ZEST_TEST_DRIFT_KEY\"\nmodel = \"claude-haiku-5\"\n",
            ),
            ("house", "[providers.house]\nkind = \"claude_code\"\n"),
            (
                "house",
                "[providers.house]\nkind = \"claude_code\"\nmodel = \"opus\"\nmodels = [\"opus\", \"haiku\"]\n",
            ),
            ("house", "[providers.house]\nkind = \"codex_cli\"\n"),
            (
                "house",
                "[providers.house]\nkind = \"codex_cli\"\nmodel = \"gpt-5.6-luna\"\nefforts = [\"low\"]\n",
            ),
            ("house", "[providers.house]\nkind = \"codex_oauth\"\n"),
            (
                "house",
                "[providers.house]\nkind = \"openai_compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"local\"\n",
            ),
        ];

        let _session_env = crate::provider::CodexSessionEnvGuard::set(
            r#"{"access_token":"t","refresh_token":"r","account_id":"acct","expires_at":9999999999}"#,
        );
        for (id, toml) in cases {
            let config = crate::config::Config::parse(toml).expect("valid");
            let entry = &config.providers[id];
            let (registry, skipped) =
                crate::provider::registry::ProviderRegistry::from_config(&config);
            assert!(skipped.is_empty(), "{toml}\n{skipped:?}");
            let live = registry.get(id).expect("built").descriptor();
            let picker = descriptor_from_config(id, entry);

            assert_eq!(
                picker.default_model, live.default_model,
                "default model disagrees for:\n{toml}"
            );
            let picker_ids: Vec<&str> = picker.models.iter().map(|m| m.id.as_str()).collect();
            let live_ids: Vec<&str> = live.models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(
                picker_ids, live_ids,
                "the picker must offer exactly what the provider accepts:\n{toml}"
            );
            let picker_efforts: Vec<&[String]> =
                picker.models.iter().map(|m| m.efforts.as_slice()).collect();
            let live_efforts: Vec<&[String]> =
                live.models.iter().map(|m| m.efforts.as_slice()).collect();
            assert_eq!(
                picker_efforts, live_efforts,
                "effort levels disagree for:\n{toml}"
            );
        }
        std::env::remove_var("ZEST_TEST_DRIFT_KEY");
    }

    #[test]
    fn durable_resume_defaults_to_unsupported_and_handles_are_serializable() {
        assert_eq!(ResumeSupport::default(), ResumeSupport::Unsupported);

        let handle = ResumeHandle::new("provider-run-1").with_cursor("event-9");
        let encoded = serde_json::to_value(&handle).unwrap();
        assert_eq!(encoded["providerRunId"], "provider-run-1");
        assert_eq!(encoded["cursor"], "event-9");
        assert_eq!(
            serde_json::from_value::<ResumeHandle>(encoded).unwrap(),
            handle
        );
    }

    #[test]
    fn the_anthropic_picker_offers_the_current_claude_line_up() {
        let ids: Vec<String> = descriptor_for_picker_id("anthropic")
            .models
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, ANTHROPIC_KNOWN_MODELS);
        assert_eq!(ids[0], DEFAULT_MODEL, "the default leads the list");
        for id in ["claude-sonnet-5-5", "claude-haiku-5-5"] {
            let spec = descriptor_for_picker_id("anthropic")
                .models
                .into_iter()
                .find(|model| model.id == id)
                .expect(id);
            assert_eq!(spec.context_window, 1_000_000);
            assert_eq!(spec.efforts, ["low", "medium", "high", "xhigh", "max"]);
        }
        assert!(!ids.iter().any(|id| id == "claude-haiku-4-5"));
    }

    #[test]
    fn context_windows_follow_published_family_capacities() {
        for (id, window) in [
            ("claude-opus-5-thinking", CLAUDE_WINDOW),
            ("claude-sonnet-5", CLAUDE_WINDOW),
            ("opus", CLAUDE_WINDOW),
            ("sonnet", CLAUDE_WINDOW),
            ("haiku", CLAUDE_HAIKU_WINDOW),
            ("claude-haiku-5", CLAUDE_HAIKU_WINDOW),
            ("claude-haiku-5-5", CLAUDE_WINDOW),
            ("claude-haiku-5-5-thinking", CLAUDE_WINDOW),
            ("claude-sonnet-5-5", CLAUDE_WINDOW),
            ("claude-fable-5-1", CLAUDE_WINDOW),
            ("gemini-3.1-pro", GEMINI_WINDOW),
            ("gemini-3.8-flash", GEMINI_WINDOW),
            ("grok-4.6", GROK_WINDOW),
            ("grok-4.6-fast", GROK_WINDOW),
            ("gpt-5.6-sol", GPT_LONG_WINDOW),
            ("gpt-6.1-sol", GPT_LONG_WINDOW),
            ("gpt-6-astra", GPT_LONG_WINDOW),
            ("gpt-5.6-luna-fast", GPT_LONG_WINDOW),
            ("gpt-5.5", GPT_LONG_WINDOW),
            ("gpt-5.4", GPT_LONG_WINDOW),
            ("gpt-5.4-fast", GPT_LONG_WINDOW),
            ("gpt-5.4-mini", GPT_STANDARD_WINDOW),
            ("gpt-5.4-nano", GPT_STANDARD_WINDOW),
            ("gpt-5.3-codex", GPT_STANDARD_WINDOW),
            ("gpt-5.2", GPT_STANDARD_WINDOW),
            ("gpt-5.1", GPT_STANDARD_WINDOW),
            ("gpt-5-mini", GPT_STANDARD_WINDOW),
            ("kimi-k3", OPEN_WEIGHT_LONG_WINDOW),
            ("glm-5.2", OPEN_WEIGHT_LONG_WINDOW),
            ("deepseek-v4-flash", OPEN_WEIGHT_LONG_WINDOW),
            ("auto", FALLBACK_CONTEXT_WINDOW),
            ("local", FALLBACK_CONTEXT_WINDOW),
        ] {
            assert_eq!(context_window_for_model(id), window, "{id}");
        }
    }

    #[test]
    fn the_codex_catalogue_carries_the_long_windows() {
        let cat = catalogue(
            "gpt-6.1-sol",
            &[],
            CODEX_KNOWN_MODELS,
            EffortPolicy::Standard(&[]),
        );
        let window = |id: &str| {
            cat.iter()
                .find(|model| model.id == id)
                .map(|model| model.context_window)
                .expect(id)
        };
        assert_eq!(window("gpt-6.1-sol"), GPT_LONG_WINDOW);
        assert_eq!(window("gpt-6.2-astra"), GPT_LONG_WINDOW);
        assert_eq!(window("gpt-6-astra"), GPT_LONG_WINDOW);
        assert_eq!(window("gpt-6.1-terra"), GPT_LONG_WINDOW);
        assert_eq!(window("gpt-6.3-astra"), GPT_LONG_WINDOW);
        assert_eq!(window("gpt-5.6-luna"), GPT_LONG_WINDOW);
    }

    #[test]
    fn current_gpt_choices_validate_on_both_codex_transports() {
        for kind in ["codex_cli", "codex_oauth"] {
            let config =
                crate::config::Config::parse(&format!("[providers.openai]\nkind = \"{kind}\"\n"))
                    .unwrap();
            let descriptor = descriptor_from_config("openai", &config.providers["openai"]);
            assert_eq!(descriptor.default_model, "gpt-6.3-astra");
            for id in [
                "gpt-6.3-astra",
                "gpt-6.2-sol",
                "gpt-6.2-astra",
                "gpt-6.1-terra",
                "gpt-6.1-sol",
                "gpt-6-astra",
            ] {
                assert_eq!(
                    validate_against(&descriptor.models, "openai", id, "high"),
                    Ok(())
                );
                assert_eq!(
                    validate_against(&descriptor.models, "openai", id, "ultra"),
                    Ok(())
                );
                assert!(validate_against(&descriptor.models, "openai", id, "none").is_err());
                let spec = descriptor
                    .models
                    .iter()
                    .find(|model| model.id == id)
                    .unwrap();
                assert!(spec.supports_tools && spec.supports_vision);
                assert_eq!(spec.context_window, 1_050_000);
            }
            assert_eq!(
                validate_against(&descriptor.models, "openai", "gpt-6-luna", "none"),
                Ok(())
            );
            assert!(validate_against(&descriptor.models, "openai", "gpt-5.4", "high").is_err());
            assert!(validate_against(&descriptor.models, "openai", "gpt-5.5", "high").is_err());
            // Hidden in the Codex CLI's list, with an upgrade to a current model.
            for hidden in ["gpt-5.6-sol", "gpt-5.6-terra"] {
                assert!(
                    validate_against(&descriptor.models, "openai", hidden, "high").is_err(),
                    "{hidden}"
                );
            }
        }
    }

    #[test]
    fn claude_gpt5_gpt6_and_gemini_models_report_vision_support() {
        for vision_model in [
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-fable-5-2",
            "claude-haiku-5-5",
            "gpt-5.6-sol",
            "gpt-6.1-sol",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gemini-4-argon",
            "deepseek-flash",
            "deepseek-v4.1-flash",
            "grok-4.7",
        ] {
            assert!(model_supports_vision(vision_model), "{vision_model}");
        }
        assert!(!model_supports_vision("deepseek-reasoner"));
        assert!(model_supports_vision("deepseek-v4-flash"));
        assert!(
            !model_supports_vision("deepseek-v4-pro"),
            "DeepSeek lists V4 Pro as taking no images"
        );
    }
}
