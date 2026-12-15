//! `zest.toml` — which providers exist, which one starts a chat, and which
//! external workers Zest may invoke through ACP or a headless CLI.
//!
//! Two principles shape this file:
//!
//! 1. **A missing config is not an error.** With no `zest.toml`, Zest falls back
//!    to a single Anthropic provider from the environment, which is exactly how
//!    it behaved before config existed.
//! 2. **An unusable provider is skipped, not fatal.** The whole premise is that
//!    some providers are available and some are not. One missing key must not
//!    stop the others from loading — it becomes a warning the picker can show.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{HarnessError, Result};

pub const CONFIG_FILE: &str = "zest.toml";
/// Explicit, not the CLI's `sonnet` alias, which runs an older Sonnet.
pub const DEFAULT_CLAUDE_CODE_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_CODEX_MODEL: &str = "gpt-6.2-sol";

/// Safe starter config embedded in every build. It contains provider metadata,
/// never a credential, so a fresh install can bootstrap user-global config
/// without asking the user to copy files out of the source checkout.
pub const DEFAULT_USER_CONFIG: &str = include_str!("../../../zest.toml.example");

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Optional external coding agents invoked through a non-interactive CLI
    /// or Agent Client Protocol (ACP) stdio session. These are deliberately
    /// separate from providers: they are workers, not the identity of the
    /// parent conversation.
    #[serde(default)]
    pub agents: BTreeMap<String, ExternalAgentConfig>,
    /// MCP servers Zest itself connects to, keyed by id.
    ///
    /// Deliberately not the same thing as `allow_mcp` on a CLI provider or
    /// worker: those servers belong to that CLI's configuration, and Zest
    /// neither sees nor approves the calls. These are Zest's own, and they
    /// exist because a native provider — an Anthropic key, or an
    /// OpenAI-compatible endpoint such as DeepSeek — has no CLI harness to
    /// borrow MCP servers from.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Provider used when a front-end does not choose one explicitly.
    ///
    /// This is intentionally separate from external workers: ACP agents are
    /// selected by the model through `delegate_external`, not by a provider
    /// provider-routing policy.
    #[serde(default)]
    pub default: Option<Target>,
    /// Read-only compatibility for configurations written before ACP became
    /// the only delegation path. The old routing rules are parsed so an
    /// existing config does not prevent Zest from starting, but they are never
    /// executed; `default` is migrated through `default_target` below.
    #[serde(default, rename = "routing")]
    legacy_routing: Option<LegacyRouting>,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub usage: UsageConfig,
    /// A stronger model the working model may consult mid-turn. Absent means
    /// no advisor: nothing is registered and nothing leaves for a second
    /// provider.
    #[serde(default)]
    pub advisor: Option<AdvisorConfig>,
    /// Set by [`Config::parse`] when it had to rewrite a legacy document.
    /// Never read from or written to TOML — the file on disk is left alone.
    #[serde(skip)]
    migrations: Vec<String>,
    /// Providers a migration could not map onto a surviving kind.
    #[serde(skip)]
    unsupported: Vec<(String, String)>,
}

/// Local usage records. Nothing configured here is ever sent anywhere.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageConfig {
    /// Keep content-free per-task traces in the local `usage.json` for 30 days,
    /// for `zest usage --tasks`. Off unless asked for: Zest records diagnostics
    /// only when they are needed. Turning it off drops stored traces on the
    /// next write. Spend totals per provider are recorded either way.
    #[serde(default)]
    pub task_traces: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRouting {
    #[serde(default)]
    default: Option<Target>,
    #[serde(default)]
    delegation: bool,
    /// The old rules are intentionally opaque. They are accepted only so an
    /// installed user config can be opened and replaced from the UI without a
    /// hard startup failure.
    #[serde(default)]
    rules: Vec<toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    #[serde(default)]
    pub bash: BashConfig,
    /// Bytes a tool result may occupy in the model's context before the full text
    /// is stored under `.zest/spill` and the model gets a bounded preview plus a
    /// locator it can read or grep.
    ///
    /// `0` keeps every result inline however large — the old behavior, where the
    /// bytes past a tool's own cap were simply gone.
    #[serde(default = "default_max_result_bytes")]
    pub max_result_bytes: usize,
    /// Offer MCP tools through `mcp_discover_tools` and `mcp_call_tool`
    /// instead of sending every server's schemas with each request. Smaller
    /// requests, one extra round when a tool is first needed. Off by default.
    #[serde(default)]
    pub mcp_discovery: bool,
    /// Provider rounds one turn may take before the model is asked to wrap up
    /// without tools. `0` means no limit.
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
}

fn default_max_steps() -> u32 {
    crate::agent::DEFAULT_MAX_STEPS
}

/// Hand-written rather than derived: a derived `usize` default is `0`, which this
/// field reads as "disabled" — the one value that must not be what an absent
/// `[tools]` section means.
impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            bash: BashConfig::default(),
            max_result_bytes: default_max_result_bytes(),
            mcp_discovery: false,
            max_steps: default_max_steps(),
        }
    }
}

/// 32 KiB — roughly 8k tokens, already a heavy result, and just above `bash`'s
/// own 30 KiB output cap so the one tool whose truncation markers are pinned by
/// tests is never also carrying a spill notice.
fn default_max_result_bytes() -> usize {
    32 * 1024
}

/// `[tools.bash]`. Absent means the defaults below, which is a working setup —
/// the tool ships on with only read-only commands running unattended.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BashConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Extra command prefixes that may run without approval, each given as its
    /// own token list (`[["just", "lint"]]`). Still subject to the shell
    /// metacharacter rule — an entry here cannot opt out of that.
    #[serde(default)]
    pub extra_allowlist: Vec<Vec<String>>,
    /// Substrings that force approval even for an otherwise allowlisted
    /// command. Checked first, so this always wins.
    #[serde(default)]
    pub denylist: Vec<String>,
    #[serde(default = "default_bash_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            extra_allowlist: Vec::new(),
            denylist: Vec::new(),
            timeout_ms: default_bash_timeout_ms(),
        }
    }
}

impl BashConfig {
    pub fn settings(&self) -> crate::tools::bash::BashSettings {
        crate::tools::bash::BashSettings {
            extra_allowlist: self.extra_allowlist.clone(),
            denylist: self.denylist.clone(),
            timeout_ms: self.timeout_ms,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_bash_timeout_ms() -> u64 {
    crate::tools::bash::DEFAULT_TIMEOUT_MS
}

/// How to reach one provider.
///
/// `kind` discriminates, and it is the only thing that does: transport,
/// credentials, and capabilities are all decided from this variant and never
/// inferred from a provider id. Three of the six kinds spawn a vendor runtime
/// that owns its own agent loop; `codex_oauth` uses Zest's loop. See
/// `Provider::owns_agent_loop`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderConfig {
    Anthropic {
        /// Environment variable holding the key. The key itself is never
        /// written in config — this file is meant to be committed. A desktop
        /// setup may instead use `credential` below.
        #[serde(default = "default_anthropic_key_env")]
        api_key_env: String,
        #[serde(default)]
        model: Option<String>,
        /// OS credential-manager account for a key entered through the desktop.
        /// When present, it takes precedence over `api_key_env`.
        #[serde(default)]
        credential: Option<String>,
    },
    /// Claude Code owns the authenticated subscription session and its
    /// built-in coding tools. Unlike an external agent, this provider is the
    /// identity of the parent conversation.
    ClaudeCode {
        /// Executable name or absolute path. No shell is involved.
        #[serde(default = "default_claude_code_command")]
        command: String,
        /// Optional CLI-owned model alias or model id. Omitted uses Sonnet 5.5.
        #[serde(default)]
        model: Option<String>,
        /// Optional allow-list for the Claude Code model picker.
        #[serde(default)]
        models: Vec<String>,
        /// Let Claude Code load MCP servers from its own configuration.
        #[serde(default)]
        allow_mcp: bool,
        /// Permission mode passed to Claude Code's non-interactive runtime.
        #[serde(default)]
        permission_mode: ClaudeCodePermissionMode,
        /// Tools to deny on top of Zest's own scope, by built-in tool name.
        ///
        /// An escape hatch, not the policy: the scope Claude Code runs in is
        /// already narrowed to what makes sense inside Zest. This exists for a
        /// project that wants one more thing off, such as `Bash`.
        #[serde(default)]
        disallowed_tools: Vec<String>,
        /// How long Claude Code may print nothing before the turn is stopped,
        /// capped at the same bound as delegated workers. A turn that keeps
        /// reporting progress has no overall limit, as with Codex and Cursor.
        #[serde(default = "default_external_timeout_secs")]
        timeout_secs: u64,
    },
    /// Native Codex app-server. Authentication and account state belong to
    /// the Codex CLI (`codex login`), never to zest.toml.
    CodexCli {
        /// Executable name or absolute path. Spawned directly, without a shell.
        #[serde(default = "default_codex_command")]
        command: String,
        /// Default model sent to `thread/start` / `turn/start`.
        #[serde(default = "default_codex_model")]
        model: String,
        /// Optional allow-list for the model picker. Empty uses the built-in
        /// conservative catalogue until a successful `model/list` is cached.
        #[serde(default)]
        models: Vec<String>,
        /// Optional effort allow-list for every listed model. When empty, the
        /// standard set (`low`…`max`) is used. Carried over from the migrated
        /// `gateway` kind, which was the only place this could be expressed.
        #[serde(default)]
        efforts: Vec<String>,
        /// MCP is opt-in because the app-server can execute server-owned work
        /// outside Zest's approval boundary.
        #[serde(default)]
        allow_mcp: bool,
        #[serde(default = "default_external_timeout_secs")]
        timeout_secs: u64,
    },
    /// ChatGPT subscription via Zest-owned OAuth. Available even when the
    /// Codex CLI is installed; the two kinds use different ids. Tokens live
    /// in the credential manager, not here.
    #[serde(rename = "codex_oauth")]
    CodexOAuth {
        #[serde(default = "default_codex_model")]
        model: String,
        #[serde(default)]
        models: Vec<String>,
        #[serde(default)]
        efforts: Vec<String>,
        /// OS credential-manager account. Defaults to the provider id.
        #[serde(default)]
        credential: Option<String>,
    },
    /// Cursor CLI over ACP. Cursor owns the authenticated subscription
    /// (`cursor-agent login`) and its own tool loop; zest.toml holds no key.
    #[serde(rename = "cursor_acp")]
    CursorAcp {
        /// Executable name or absolute path. No shell is involved.
        #[serde(default = "default_cursor_command")]
        command: String,
        /// Model passed to `--model`. Short names are resolved by Cursor into
        /// its own parameterized ids.
        #[serde(default)]
        model: Option<String>,
        /// Optional allow-list for the model picker.
        #[serde(default)]
        models: Vec<String>,
        /// Cursor reads `.cursor/mcp.json` itself. This records the choice; it
        /// cannot enforce it, because the CLI has no flag that narrows them.
        #[serde(default)]
        allow_mcp: bool,
        /// Session mode. This is the only thing that stops Cursor editing:
        /// it never asks permission for a file change, only for shell commands
        /// outside its own allowlist.
        #[serde(default)]
        mode: CursorMode,
        #[serde(default = "default_external_timeout_secs")]
        timeout_secs: u64,
    },
    OpenaiCompatible {
        /// API root, for example `https://api.openai.com/v1` or
        /// `https://api.deepseek.com`. The client appends `/chat/completions`.
        base_url: String,
        /// The model used when the default provider does not choose one
        /// explicitly.
        model: String,
        /// Optional allow-list. Empty means only `model` is accepted.
        #[serde(default)]
        models: Vec<String>,
        /// Reserved for future provider-specific effort support. The v1
        /// OpenAI-compatible adapter ignores this field and does not expose an
        /// effort selector until a wire mapping is implemented.
        #[serde(default)]
        efforts: Vec<String>,
        /// OS credential-manager account name. Defaults to the provider id.
        #[serde(default)]
        credential: Option<String>,
        /// Headless/CI fallback. Never written by Zest's setup UI.
        #[serde(default)]
        api_key_env: Option<String>,
    },
}

/// Which Cursor session mode a chat runs in.
///
/// Not a convenience: Cursor never sends `session/request_permission` for a
/// file edit, so `Plan` and `Ask` are the only mechanism that prevents one.
/// `Agent` is full access, and on the real checkout that means unreviewed edits.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CursorMode {
    /// Full tool access, including edits Zest is never asked about.
    #[default]
    Agent,
    /// Read-only planning.
    Plan,
    /// Q&A. Cursor still runs allowlisted shell commands in this mode.
    Ask,
}

impl CursorMode {
    /// The `modeId` accepted by `session/set_mode`.
    pub fn wire_value(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Plan => "plan",
            Self::Ask => "ask",
        }
    }
}

/// Who decides whether a Claude Code tool call may run.
///
/// The values track the CLI's own `--permission-mode`, which as of 2.1.220
/// documents `acceptEdits, auto, bypassPermissions, manual, dontAsk, plan`.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeCodePermissionMode {
    /// Claude Code's classifier approves routine work and refers the rest to
    /// Zest's approval card.
    ///
    /// The default. Measured against CLI 2.1.220: a `Write` inside the project
    /// reaches the approval card, and an ordinary `Read` or a read-only shell
    /// command does not. See `claude auto-mode defaults` for the rule set the
    /// classifier applies.
    #[default]
    Auto,
    /// Claude Code's stricter classifier, which refers more to the card.
    ///
    /// Not "ask about everything": reads and read-only shell commands inside the
    /// project are allowed here too, the same as under `Auto`.
    Manual,
    /// Allow file edits while retaining Claude Code's command safeguards.
    AcceptEdits,
    /// Keep the parent session read-only and plan-oriented.
    Plan,
    /// Run tools without asking, and without telling Zest.
    DontAsk,
    /// Disable Claude Code permission prompts. Use only in a throwaway tree.
    BypassPermissions,
    /// Accepted for configs written before `auto` existed.
    ///
    /// `default` is not among the CLI's documented choices. It is still taken
    /// today, but it stands for the behaviour `auto` now names, so the provider
    /// resolves it there rather than passing on an undocumented value.
    Default,
}

impl ClaudeCodePermissionMode {
    pub fn cli_value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::BypassPermissions => "bypassPermissions",
            Self::Default => "auto",
        }
    }

    /// The `permission_mode` value in `zest.toml`, matching what serde reads.
    ///
    /// The desktop's config writer used to invert the `snake_case` derive by
    /// hand, so adding a variant here silently required a matching edit there.
    pub fn config_value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::AcceptEdits => "accept_edits",
            Self::Plan => "plan",
            Self::DontAsk => "dont_ask",
            Self::BypassPermissions => "bypass_permissions",
            Self::Default => "default",
        }
    }
}

/// An external coding agent Zest may invoke as an explicit delegated worker.
///
/// `command` and `args` are passed directly to the operating system process
/// API; Zest never constructs a shell command. Put `{prompt}` in `args` when a
/// CLI needs the prompt at a particular position. Without it, headless mode
/// appends the prompt as the final argument. `{model}` is expanded when a model
/// is configured, and is left alone otherwise so a missing model fails clearly
/// in the child CLI rather than silently selecting a different one.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalAgentConfig {
    /// `headless` consumes newline-delimited JSON from stdout. `acp` speaks
    /// JSON-RPC over stdio and lets Zest proxy the worker workspace boundary.
    #[serde(default)]
    pub mode: ExternalAgentMode,
    /// Executable name or absolute path. No shell is involved.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Let the child CLI use MCP servers from its own configuration. This is
    /// opt-in because Zest cannot inspect or approve individual MCP calls.
    #[serde(default)]
    pub allow_mcp: bool,
    /// Optional label/model shown in the delegation result and available as
    /// the `{model}` argument placeholder.
    #[serde(default)]
    pub model: Option<String>,
    /// Isolated Git worktree by default. `current` is an explicit escape hatch
    /// for read-only/non-Git projects and is never selected implicitly.
    #[serde(default)]
    pub workspace: ExternalWorkspace,
    /// Child process limit. Capped by the runner to avoid a config typo making
    /// a turn wait indefinitely.
    #[serde(default = "default_external_timeout_secs")]
    pub timeout_secs: u64,
    /// A delegated feature-card worker or reviewer that prints nothing for
    /// this long is stopped, even if `timeout_secs` has not run out.
    /// Defaults to 900 seconds; capped like `timeout_secs`.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentMode {
    #[default]
    Headless,
    Acp,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExternalWorkspace {
    #[default]
    Isolated,
    Current,
}

fn default_external_timeout_secs() -> u64 {
    900
}

/// One MCP server Zest starts and calls itself.
///
/// A local server is a long-lived stdio process: `command` and `args` go
/// straight to the operating system process API, with no shell and no
/// placeholder expansion. A remote server is a Streamable HTTP URL. Exactly
/// one of those two shapes is valid.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Executable name or absolute path. Empty when `url` is set.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Streamable HTTP endpoint, for example `https://example.com/mcp`.
    #[serde(default)]
    pub url: Option<String>,
    /// Extra HTTP headers. Keys are header names; values are environment
    /// variable names whose current values are sent. Never write the secret
    /// into `zest.toml`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// HTTP header names to references in Zest's credential manager. The
    /// referenced values are never serialized into `zest.toml`.
    #[serde(default)]
    pub header_credentials: BTreeMap<String, String>,
    /// Secret-looking host environment variables this server may keep, by
    /// name.
    ///
    /// Names only, never values. Zest scrubs anything that looks like a
    /// credential from the child environment; a server that genuinely needs a
    /// token names the variable here, and the value stays in the machine's own
    /// environment where `zest.toml` can still be committed.
    #[serde(default)]
    pub env_vars: Vec<String>,
    /// Configured servers stay in the file when switched off, so turning one
    /// off is not the same as losing how it was set up.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Per-request limit. Clamped by the client, so a config typo cannot make
    /// a turn wait indefinitely.
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
}

impl McpServerConfig {
    pub fn http_url(&self) -> Option<&str> {
        self.url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }

    pub fn is_http(&self) -> bool {
        self.http_url().is_some()
    }

    /// Problems that would fail a connect, in the same words the write path uses.
    pub fn validate(&self, id: &str) -> std::result::Result<(), String> {
        let command = self.command.trim();
        let url = self.http_url();
        match (command.is_empty(), url) {
            (true, None) => {
                return Err(format!("MCP server `{id}` needs a command or a url"));
            }
            (false, Some(_)) => {
                return Err(format!(
                    "MCP server `{id}` cannot have both a command and a url"
                ));
            }
            (true, Some(url)) => validate_mcp_url(id, url)?,
            (false, None) => {}
        }
        if (!self.headers.is_empty() || !self.header_credentials.is_empty()) && url.is_none() {
            return Err(format!(
                "MCP server `{id}` headers are only used with a url"
            ));
        }
        let mut header_names = HashSet::new();
        for (name, env_name) in &self.headers {
            validate_mcp_header_name(id, name)?;
            validate_mcp_env_name(id, env_name)?;
            if !header_names.insert(name.to_ascii_lowercase()) {
                return Err(format!(
                    "MCP server `{id}` declares the HTTP header `{name}` more than once"
                ));
            }
        }
        for (name, account) in &self.header_credentials {
            validate_mcp_header_name(id, name)?;
            validate_mcp_credential_account(id, account)?;
            if !header_names.insert(name.to_ascii_lowercase()) {
                return Err(format!(
                    "MCP server `{id}` declares the HTTP header `{name}` more than once"
                ));
            }
        }
        for name in &self.env_vars {
            if name.contains('=') {
                return Err(format!(
                    "`{name}` looks like a value. List environment variable names only — the value stays in your environment."
                ));
            }
        }
        if self.timeout_secs == 0 || self.timeout_secs > 600 {
            return Err("MCP timeout must be between 1 and 600 seconds".into());
        }
        Ok(())
    }
}

fn validate_mcp_url(id: &str, url: &str) -> std::result::Result<(), String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| format!("MCP server `{id}` url is not a valid URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!("MCP server `{id}` url must be http or https"));
    }
    if parsed.host_str().is_none() {
        return Err(format!("MCP server `{id}` url is missing a host"));
    }
    Ok(())
}

fn validate_mcp_header_name(id: &str, name: &str) -> std::result::Result<(), String> {
    if name.is_empty()
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(format!(
            "MCP server `{id}` has an invalid HTTP header name `{name}`"
        ));
    }
    Ok(())
}

fn validate_mcp_env_name(id: &str, name: &str) -> std::result::Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('=')
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!(
            "MCP server `{id}` header `{trimmed}` must name an environment variable, not a value"
        ));
    }
    Ok(())
}

fn validate_mcp_credential_account(id: &str, account: &str) -> std::result::Result<(), String> {
    if account.trim().is_empty() || account.contains(['\r', '\n']) {
        return Err(format!(
            "MCP server `{id}` has an invalid saved credential reference"
        ));
    }
    Ok(())
}

fn default_mcp_timeout_secs() -> u64 {
    120
}

impl ProviderConfig {
    pub fn key_env(&self) -> Option<&str> {
        match self {
            ProviderConfig::Anthropic { api_key_env, .. } => Some(api_key_env),
            ProviderConfig::ClaudeCode { .. }
            | ProviderConfig::CodexCli { .. }
            | ProviderConfig::CodexOAuth { .. }
            | ProviderConfig::CursorAcp { .. } => None,
            ProviderConfig::OpenaiCompatible { api_key_env, .. } => api_key_env.as_deref(),
        }
    }

    /// The serde `kind` tag for this entry. Capability comes from this, never
    /// from the provider id.
    pub fn kind_tag(&self) -> &'static str {
        match self {
            ProviderConfig::Anthropic { .. } => "anthropic",
            ProviderConfig::ClaudeCode { .. } => "claude_code",
            ProviderConfig::CodexCli { .. } => "codex_cli",
            ProviderConfig::CodexOAuth { .. } => "codex_oauth",
            ProviderConfig::CursorAcp { .. } => "cursor_acp",
            ProviderConfig::OpenaiCompatible { .. } => "openai_compatible",
        }
    }

    /// Whether this kind runs its own agent loop. ChatGPT sign-in and API
    /// keys use Zest's loop; vendor CLIs do not.
    pub fn owns_agent_loop(&self) -> bool {
        matches!(
            self,
            Self::CodexCli { .. } | Self::ClaudeCode { .. } | Self::CursorAcp { .. }
        )
    }
}

/// `[advisor]`: the model `consult_advisor` asks. See `docs/plans/advisor.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisorConfig {
    /// A provider id from `[providers]`. Must be one whose agent loop Zest
    /// drives; a CLI provider runs its own tools and cannot simply answer.
    pub provider: String,
    /// The provider's default model when omitted.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Consultations allowed per user request.
    #[serde(default = "default_advisor_max_uses")]
    pub max_uses: u32,
    /// Reply budget per consultation, reasoning included on providers that think.
    #[serde(default = "default_advisor_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_advisor_timeout_secs")]
    pub timeout_secs: u64,
    /// Let Zest consult on its own: before a turn that changed files finishes,
    /// and after two failed tool calls in a row. Only when that needs no new
    /// approval; it counts against `max_uses`. Off unless set: it was built for
    /// models that never ask on their own (`docs/plans/advisor.md`), and each
    /// consultation sends the whole conversation again.
    #[serde(default)]
    pub auto_review: bool,
}

impl AdvisorConfig {
    /// Validate the complete selection without loading credentials or calling
    /// a provider. Settings and lint use the same catalogue as the runtime.
    pub(crate) fn validate_selection(
        &self,
        provider: &ProviderConfig,
    ) -> std::result::Result<(), String> {
        if provider.owns_agent_loop() {
            return Err(format!("[advisor] provider `{}` runs its own agent loop and cannot advise; choose an API provider", self.provider));
        }
        let descriptor = crate::provider::descriptor_from_config(&self.provider, provider);
        let model = self.model.as_deref().unwrap_or(&descriptor.default_model);
        let spec = descriptor
            .models
            .iter()
            .find(|spec| spec.id == model)
            .ok_or_else(|| {
                format!(
                    "[advisor] model `{model}` is not offered by provider `{}`",
                    self.provider
                )
            })?;
        let effort = crate::provider::normalize_effort(self.effort.as_deref().unwrap_or("high"));
        if !spec.efforts.is_empty() && !spec.efforts.contains(&effort) {
            return Err(format!(
                "[advisor] effort `{effort}` is not offered for model `{model}` on provider `{}`",
                self.provider
            ));
        }
        Ok(())
    }

    /// Limits checked both by `Config::lint` and before the tool is registered,
    /// so a bad value is reported once and never reaches a request.
    pub fn validate_limits(&self) -> std::result::Result<(), String> {
        if self.max_uses == 0 || self.max_uses > 20 {
            return Err("[advisor] max_uses must be between 1 and 20".into());
        }
        if !(1_024..=64_000).contains(&self.max_tokens) {
            return Err("[advisor] max_tokens must be between 1024 and 64000".into());
        }
        if self.timeout_secs == 0 || self.timeout_secs > 600 {
            return Err("[advisor] timeout_secs must be between 1 and 600".into());
        }
        Ok(())
    }
}

fn default_advisor_max_uses() -> u32 {
    3
}

fn default_advisor_max_tokens() -> u32 {
    4_096
}

fn default_advisor_timeout_secs() -> u64 {
    120
}

fn default_anthropic_key_env() -> String {
    "ANTHROPIC_API_KEY".to_string()
}

fn default_claude_code_command() -> String {
    "claude".to_string()
}

fn default_codex_command() -> String {
    "codex".to_string()
}

fn default_cursor_command() -> String {
    "cursor-agent".to_string()
}

fn default_codex_model() -> String {
    DEFAULT_CODEX_MODEL.to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Provider id from `[providers.<id>]`.
    pub provider: String,
    /// Omitted means the provider's own default.
    #[serde(default)]
    pub model: Option<String>,
    /// Omitted means `high`.
    #[serde(default)]
    pub effort: Option<String>,
}

/// Load `.env` from the project (searching upward), then the user-global files
/// under `~/.zest`.
///
/// The user files are the point: a key like `DEEPSEEK_API_KEY` belongs to the
/// machine for the same reason the provider list does. With only the upward
/// search, opening a folder outside the Zest checkout finds no `.env` at all
/// and a correctly-configured provider fails for want of a credential.
///
/// Two filenames are accepted because Linux installs commonly write
/// `~/.zest/env` while dotenv's default is `~/.zest/.env`. dotenv semantics are
/// first-wins and never clobber a variable already in the environment, so a
/// project `.env` still overrides the user files, a dotted user file overrides
/// the undotted one for the same key, and a real environment variable
/// overrides all of them.
pub fn load_env() {
    let _ = dotenvy::dotenv();
    if let Some(home) = dirs::home_dir() {
        load_user_env_files(&home.join(".zest"));
    }
}

fn load_user_env_files(zest_dir: &Path) {
    let _ = dotenvy::from_path(zest_dir.join(".env"));
    let _ = dotenvy::from_path(zest_dir.join("env"));
}

/// User-global config: `~/.zest/zest.toml`.
///
/// Which accounts you are signed into is a property of the machine, not of a
/// repository. Without this, opening any folder that happens not to contain a
/// `zest.toml` would drop you back to the bare Anthropic-from-env fallback and
/// fail with "provider `codex` could not be loaded" — even though nothing about
/// your Codex login changed by opening a different directory.
pub fn user_config_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".zest").join(CONFIG_FILE))
}

/// Create the machine-level config on first launch, preserving anything the
/// user already has. A project config still takes precedence when one exists.
pub fn ensure_user_config() -> Result<Option<PathBuf>> {
    // Fail during development/build verification if the committed starter
    // config ever becomes invalid, instead of writing a broken first-run file.
    Config::parse(DEFAULT_USER_CONFIG)?;

    let Some(path) = user_config_path() else {
        return Ok(None);
    };
    if ensure_config_file(&path, DEFAULT_USER_CONFIG)? {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn ensure_config_file(path: &Path, contents: &str) -> Result<bool> {
    if path.is_file() {
        return Ok(false);
    }
    let parent = path.parent().ok_or_else(|| {
        HarnessError::Other(format!("config path has no parent: {}", path.display()))
    })?;
    std::fs::create_dir_all(parent)
        .map_err(|e| HarnessError::Other(format!("cannot create {}: {e}", parent.display())))?;

    // create_new is deliberate: two Zest processes racing on first launch
    // cannot replace a config that appeared between the existence check and
    // this open.
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(HarnessError::Other(format!(
                "cannot create {}: {e}",
                path.display()
            )))
        }
    };

    if let Err(e) = (|| -> std::io::Result<()> {
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        file.sync_all()
    })() {
        let _ = std::fs::remove_file(path);
        return Err(HarnessError::Other(format!(
            "cannot write {}: {e}",
            path.display()
        )));
    }
    Ok(true)
}

impl Config {
    /// Look for `zest.toml` in `dir`, then `~/.zest/zest.toml`. Absent is not an
    /// error — see module note.
    ///
    /// Project config **replaces** user config rather than merging into it.
    /// Merging two provider tables would make it genuinely hard to answer
    /// "which account is this about to spend", and that question has to stay
    /// easy.
    pub fn find(dir: impl AsRef<Path>) -> Result<Self> {
        let path = dir.as_ref().join(CONFIG_FILE);
        if path.is_file() {
            return Self::load_from(path);
        }
        if let Some(user) = user_config_path().filter(|p| p.is_file()) {
            return Self::load_from(user);
        }
        Ok(Self::env_fallback())
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .map_err(|e| HarnessError::Other(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&raw)
    }

    /// Return the names of provider environment variables that must not be
    /// inherited by an external worker. This intentionally exposes names only;
    /// credential values remain in the parent process or credential manager.
    pub fn provider_key_env_names(&self) -> Vec<String> {
        let mut names = self
            .providers
            .values()
            .filter_map(ProviderConfig::key_env)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        names.sort_unstable_by_key(|name| name.to_ascii_lowercase());
        names.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        names
    }

    /// Parse `zest.toml`, migrating a legacy `gateway` provider if that is what
    /// made it unparseable.
    ///
    /// Strict first, deliberately. A two-stage parse for everyone would lose
    /// serde's span information, so an ordinary typo would degrade into a vague
    /// message for the sake of a legacy path. If the migrated document still
    /// fails, the *original* error is what the user sees — the rewrite is not a
    /// suspect worth naming when the real problem is elsewhere.
    pub fn parse(raw: &str) -> Result<Self> {
        let strict = match toml::from_str::<Self>(raw) {
            Ok(config) => return Ok(config),
            Err(strict) => strict,
        };

        let invalid = || HarnessError::Other(format!("{CONFIG_FILE} is invalid: {strict}"));
        let Some((migrated, report)) = crate::config_migrate::migrate(raw) else {
            return Err(invalid());
        };
        let mut config: Self = toml::from_str(&migrated).map_err(|_| invalid())?;
        config.migrations = report.migrations;
        config.unsupported = report.unsupported;
        Ok(config)
    }

    /// Notices for providers this load rewrote in memory. Empty for a config
    /// that parsed strictly, which is every config Zest writes today.
    pub fn migrations(&self) -> &[String] {
        &self.migrations
    }

    /// Providers dropped by a migration, as `(id, reason)`. The registry turns
    /// these into `Skipped` entries so the picker can explain the absence.
    pub fn unsupported(&self) -> &[(String, String)] {
        &self.unsupported
    }

    /// The zero-config shape: one Anthropic provider keyed off the environment.
    pub fn env_fallback() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(
            "anthropic".to_string(),
            ProviderConfig::Anthropic {
                api_key_env: default_anthropic_key_env(),
                model: None,
                credential: None,
            },
        );
        Config {
            providers,
            agents: BTreeMap::new(),
            mcp: BTreeMap::new(),
            default: Some(Target {
                provider: "anthropic".to_string(),
                model: None,
                effort: None,
            }),
            legacy_routing: None,
            tools: ToolsConfig::default(),
            usage: UsageConfig::default(),
            advisor: None,
            migrations: Vec::new(),
            unsupported: Vec::new(),
        }
    }

    /// Which provider a new session uses when the front-end did not choose one.
    ///
    /// Falls back to a legacy `[routing].default` for existing installations,
    /// then to the only configured provider. A single-provider config needs no
    /// default section at all.
    pub fn default_target(&self) -> Option<Target> {
        if let Some(target) = &self.default {
            return Some(target.clone());
        }
        if let Some(target) = self
            .legacy_routing
            .as_ref()
            .and_then(|routing| routing.default.as_ref())
        {
            return Some(target.clone());
        }
        if self.providers.len() == 1 {
            return self.providers.keys().next().map(|id| Target {
                provider: id.clone(),
                model: None,
                effort: None,
            });
        }
        None
    }

    /// Config problems worth showing the user that are not parse errors —
    /// dangling references that would otherwise fail much later, at dispatch.
    pub fn lint(&self) -> Vec<String> {
        // Migration notices come first: they explain a document the user did not
        // write, and every other issue below may be a consequence of one.
        let mut issues = self.migrations.clone();

        if let Some(target) = self.default.as_ref().or_else(|| {
            self.legacy_routing
                .as_ref()
                .and_then(|r| r.default.as_ref())
        }) {
            if !self.providers.contains_key(&target.provider) {
                issues.push(format!(
                    "default provider points at unknown provider `{}`",
                    target.provider
                ));
            }
        }
        if let Some(legacy) = &self.legacy_routing {
            if legacy.delegation || !legacy.rules.is_empty() {
                issues.push(
                    "legacy [routing] delegation is ignored; configure ACP workers under [agents.*]"
                        .into(),
                );
            }
        }
        // A cap this small leaves no room for a preview after the locator notice
        // is paid for, so every oversized result would come back as notice-only —
        // or stay inline, if even the notice does not fit.
        if self.tools.max_result_bytes > 0 && self.tools.max_result_bytes < 4_096 {
            issues.push(format!(
                "[tools] max_result_bytes = {} is too small to leave room for a preview; use 0 to keep results inline or at least 4096",
                self.tools.max_result_bytes
            ));
        }
        for (id, server) in &self.mcp {
            if let Err(error) = server.validate(id) {
                issues.push(error);
            }
        }
        if let Some(advisor) = &self.advisor {
            match self.providers.get(&advisor.provider) {
                None => issues.push(format!(
                    "[advisor] provider points at unknown provider `{}`",
                    advisor.provider
                )),
                Some(provider) => {
                    if let Err(error) = advisor.validate_selection(provider) {
                        issues.push(error);
                    }
                }
            }
            if let Err(error) = advisor.validate_limits() {
                issues.push(error);
            }
        }
        for (id, agent) in &self.agents {
            if agent.command.trim().is_empty() {
                issues.push(format!("external agent `{id}` has an empty command"));
            }
            if agent.timeout_secs == 0 || agent.timeout_secs > 3_600 {
                issues.push(format!(
                    "external agent `{id}` timeout_secs must be between 1 and 3600"
                ));
            }
        }
        for (id, provider) in &self.providers {
            match provider {
                ProviderConfig::ClaudeCode {
                    command,
                    timeout_secs,
                    ..
                } => {
                    if command.trim().is_empty() {
                        issues.push(format!("Claude Code provider {id} has an empty command"));
                    }
                    if *timeout_secs == 0 || *timeout_secs > 3_600 {
                        issues.push(format!(
                            "Claude Code provider {id} timeout_secs must be between 1 and 3600"
                        ));
                    }
                }
                ProviderConfig::CodexCli {
                    command,
                    timeout_secs,
                    ..
                } => {
                    if command.trim().is_empty() {
                        issues.push(format!("Codex CLI provider {id} has an empty command"));
                    }
                    if *timeout_secs == 0 || *timeout_secs > 3_600 {
                        issues.push(format!(
                            "Codex CLI provider {id} timeout_secs must be between 1 and 3600"
                        ));
                    }
                }
                _ => {}
            }
        }
        issues
    }
}

/// Where the config was found, for error messages.
pub fn config_path(dir: impl AsRef<Path>) -> PathBuf {
    dir.as_ref().join(CONFIG_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
[providers.anthropic]
kind = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[providers.codex]
kind = "codex_cli"
model = "gpt-5.3-codex"

[default]
provider = "anthropic"
model = "claude-opus-5"
"#;

    #[test]
    fn parses_providers_and_default() {
        let config = Config::parse(FULL).expect("valid");

        assert_eq!(config.providers.len(), 2);
        assert!(matches!(
            config.providers["anthropic"],
            ProviderConfig::Anthropic { .. }
        ));
        match &config.providers["codex"] {
            ProviderConfig::CodexCli {
                command,
                model,
                models,
                efforts,
                ..
            } => {
                assert_eq!(command, "codex");
                assert_eq!(model, "gpt-5.3-codex");
                assert!(models.is_empty());
                assert!(efforts.is_empty());
            }
            other => panic!("expected the Codex CLI, got {other:?}"),
        }

        let target = config.default_target().expect("default");
        assert_eq!(target.provider, "anthropic");
        assert_eq!(target.model.as_deref(), Some("claude-opus-5"));

        assert_eq!(config.default.as_ref().unwrap().provider, "anthropic");
    }

    #[test]
    fn accepts_legacy_routing_without_executing_it() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"

[routing]
default = { provider = "anthropic" }
delegation = true

[[routing.rules]]
kind = "mechanical"
provider = "anthropic"
"#,
        )
        .expect("legacy config remains readable");

        assert_eq!(config.default_target().unwrap().provider, "anthropic");
        let warnings = config.lint();
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("ACP workers")));
    }

    #[test]
    fn parses_openai_compatible_provider_without_a_secret() {
        let config = Config::parse(
            r#"
[providers.deepseek]
kind = "openai_compatible"
base_url = "https://api.deepseek.com"
model = "deepseek-v4-flash"
models = ["deepseek-v4-flash", "deepseek-v4-pro"]
credential = "deepseek"
"#,
        )
        .expect("valid OpenAI-compatible config");
        match &config.providers["deepseek"] {
            ProviderConfig::OpenaiCompatible {
                base_url,
                model,
                credential,
                ..
            } => {
                assert_eq!(base_url, "https://api.deepseek.com");
                assert_eq!(model, "deepseek-v4-flash");
                assert_eq!(credential.as_deref(), Some("deepseek"));
            }
            other => panic!("expected OpenAI-compatible provider, got {other:?}"),
        }
    }

    #[test]
    fn parses_claude_code_parent_defaults() {
        let config = Config::parse(
            r#"
[providers.claude]
kind = "claude_code"
model = "opus"
permission_mode = "accept_edits"
"#,
        )
        .expect("valid Claude Code provider config");

        match &config.providers["claude"] {
            ProviderConfig::ClaudeCode {
                command,
                model,
                models,
                allow_mcp,
                permission_mode,
                disallowed_tools,
                timeout_secs,
            } => {
                assert_eq!(command, "claude");
                assert_eq!(model.as_deref(), Some("opus"));
                assert!(models.is_empty());
                assert!(!allow_mcp);
                assert_eq!(*permission_mode, ClaudeCodePermissionMode::AcceptEdits);
                assert!(disallowed_tools.is_empty());
                assert_eq!(*timeout_secs, 900);
            }
            other => panic!("expected Claude Code provider, got {other:?}"),
        }
    }

    /// Transport, credentials, and capabilities are decided from `kind` alone.
    /// A provider id is a label — naming one `codex` must not change how it is
    /// reached.
    #[test]
    fn every_kind_parses_to_exactly_its_own_variant() {
        let config = Config::parse(
            r#"
[providers.claude]
kind = "claude_code"

[providers.codex]
kind = "codex_cli"

[providers.anthropic]
kind = "anthropic"

[providers.local]
kind = "openai_compatible"
base_url = "http://127.0.0.1:11434/v1"
model = "local"

[providers.chatgpt]
kind = "codex_oauth"
"#,
        )
        .expect("valid provider-kind config");

        assert!(matches!(
            config.providers["claude"],
            ProviderConfig::ClaudeCode { .. }
        ));
        assert!(matches!(
            config.providers["codex"],
            ProviderConfig::CodexCli { .. }
        ));
        assert!(matches!(
            config.providers["anthropic"],
            ProviderConfig::Anthropic { .. }
        ));
        assert!(matches!(
            config.providers["local"],
            ProviderConfig::OpenaiCompatible { .. }
        ));
        match &config.providers["chatgpt"] {
            ProviderConfig::CodexOAuth {
                model, credential, ..
            } => {
                assert_eq!(model, DEFAULT_CODEX_MODEL);
                assert!(credential.is_none());
            }
            other => panic!("expected ChatGPT Codex, got {other:?}"),
        }
    }

    #[test]
    fn parses_external_headless_and_acp_agents_without_provider_changes() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"

[agents.claude]
mode = "headless"
command = "claude"
allow_mcp = true
args = [
    "--print",
    "--output-format", "stream-json",
    "{prompt}",
]
workspace = "isolated"

[agents.gemini]
mode = "acp"
command = "gemini"
args = ["--acp"]
workspace = "current"
timeout_secs = 120
"#,
        )
        .expect("valid external agent config");

        assert_eq!(config.agents.len(), 2);
        assert_eq!(config.agents["claude"].mode, ExternalAgentMode::Headless);
        assert!(config.agents["claude"].allow_mcp);
        assert_eq!(
            config.agents["claude"].workspace,
            ExternalWorkspace::Isolated
        );
        assert_eq!(config.agents["gemini"].mode, ExternalAgentMode::Acp);
        assert_eq!(config.agents["gemini"].timeout_secs, 120);
    }

    #[test]
    fn collects_configured_provider_key_environment_names_without_values() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"
api_key_env = "CUSTOM_AUTH"

[providers.remote]
kind = "openai_compatible"
base_url = "http://127.0.0.1:8317/v1"
api_key_env = "REMOTE_AUTH"
model = "model"

[providers.local]
kind = "openai_compatible"
base_url = "http://127.0.0.1:11434/v1"
api_key_env = "custom_auth"
model = "local"
"#,
        )
        .expect("valid provider env config");

        assert_eq!(
            config.provider_key_env_names(),
            vec!["CUSTOM_AUTH".to_string(), "REMOTE_AUTH".to_string()]
        );
    }

    #[test]
    fn external_agent_defaults_are_safe() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"

[agents.claude]
command = "claude"
"#,
        )
        .unwrap();
        let agent = &config.agents["claude"];
        assert_eq!(agent.mode, ExternalAgentMode::Headless);
        assert!(!agent.allow_mcp);
        assert_eq!(agent.workspace, ExternalWorkspace::Isolated);
        assert_eq!(agent.timeout_secs, 900);
    }

    #[test]
    fn a_single_provider_needs_no_default_section() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"
"#,
        )
        .expect("valid");

        assert_eq!(config.default_target().unwrap().provider, "anthropic");
    }

    #[test]
    fn two_providers_without_a_default_is_ambiguous() {
        let config = Config::parse(
            r#"
[providers.a]
kind = "anthropic"

[providers.b]
kind = "codex_cli"
"#,
        )
        .expect("valid");

        // Guessing which of two accounts to spend would be the wrong kind of helpful.
        assert!(config.default_target().is_none());
    }

    #[test]
    fn lint_catches_a_default_provider_that_does_not_exist() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"

[default]
provider = "typo"
"#,
        )
        .expect("parses");

        let issues = config.lint();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("typo"));
    }

    #[test]
    fn an_advisor_section_parses_with_defaults_and_lints_clean() {
        let config = Config::parse(
            r#"
[providers.deepseek]
kind = "openai_compatible"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
model = "deepseek-chat"

[providers.anthropic]
kind = "anthropic"

[advisor]
provider = "anthropic"
model = "claude-opus-5-5"
"#,
        )
        .expect("parses");
        let advisor = config.advisor.as_ref().expect("advisor");
        assert_eq!(advisor.provider, "anthropic");
        assert_eq!(advisor.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            (advisor.max_uses, advisor.max_tokens, advisor.timeout_secs),
            (3, 4_096, 120)
        );
        // Zest's own consultations are opt-in: they were built for models
        // that never ask, and re-send the whole conversation each time.
        assert!(!advisor.auto_review);
        assert!(config.lint().is_empty(), "{:?}", config.lint());
        assert!(Config::default().advisor.is_none());
    }

    #[test]
    fn lint_rejects_an_advisor_that_cannot_answer() {
        let config = Config::parse(
            r#"
[providers.claude]
kind = "claude_code"

[advisor]
provider = "claude"
max_uses = 0
"#,
        )
        .expect("parses");
        let issues = config.lint();
        assert!(
            issues.iter().any(|i| i.contains("runs its own agent loop")),
            "{issues:?}"
        );
        assert!(issues.iter().any(|i| i.contains("max_uses")), "{issues:?}");

        let config = Config::parse("[advisor]\nprovider = \"typo\"\n").expect("parses");
        assert!(
            config
                .lint()
                .iter()
                .any(|i| i.contains("unknown provider `typo`")),
            "{:?}",
            config.lint()
        );
        assert!(Config::parse("[advisor]\nprovider = \"a\"\nmodle = \"x\"\n").is_err());
    }

    #[test]
    fn advisor_lint_reports_model_and_effort_issues_for_settings() {
        let mut config = Config::parse(
            "[providers.strong]\nkind = \"codex_oauth\"\nmodel = \"gpt-6-sol\"\n\n[advisor]\nprovider = \"strong\"\nmodel = \"gpt-6-astra\"\neffort = \"none\"\n",
        ).unwrap();
        let issues = config.lint();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].starts_with("[advisor] effort `none` is not offered"));
        config.advisor.as_mut().unwrap().effort = Some("high".into());
        assert!(config.lint().is_empty());
        config.advisor.as_mut().unwrap().model = Some("not-offered".into());
        assert!(config.lint()[0].starts_with("[advisor] model `not-offered` is not offered"));
    }

    #[test]
    fn the_result_cap_defaults_without_a_tools_section() {
        let config =
            Config::parse("[providers.anthropic]\nkind = \"anthropic\"\n").expect("parses");
        assert_eq!(config.tools.max_result_bytes, 32 * 1024);
        // And through the other constructor, which is where a derived `0` default
        // would have slipped in.
        assert_eq!(Config::default().tools.max_result_bytes, 32 * 1024);
        assert!(config.lint().is_empty(), "{:?}", config.lint());
    }

    #[test]
    fn the_result_cap_is_configurable_and_zero_is_left_alone() {
        let config = Config::parse("[tools]\nmax_result_bytes = 0\n").expect("parses");
        assert_eq!(config.tools.max_result_bytes, 0);
        assert!(
            config.lint().is_empty(),
            "0 is an explicit opt-out, not a mistake: {:?}",
            config.lint()
        );

        let config = Config::parse("[tools]\nmax_result_bytes = 65536\n").expect("parses");
        assert_eq!(config.tools.max_result_bytes, 65_536);
        assert!(config.lint().is_empty());
    }

    #[test]
    fn a_tiny_result_cap_is_linted() {
        let config = Config::parse("[tools]\nmax_result_bytes = 64\n").expect("parses");
        let issues = config.lint();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("max_result_bytes"), "{issues:?}");
    }

    #[test]
    fn an_openai_compatible_provider_without_a_model_is_rejected() {
        let err = Config::parse(
            r#"
[providers.remote]
kind = "openai_compatible"
base_url = "http://127.0.0.1:8317/v1"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("model"), "{err}");
    }

    #[test]
    fn codex_cli_may_list_supported_models_and_efforts() {
        let config = Config::parse(
            r#"
[providers.codex]
kind = "codex_cli"
model = "gpt-5.6-sol"
models = ["gpt-5.6-sol", "gpt-5.6-terra"]
efforts = ["low", "high", "max"]
"#,
        )
        .expect("valid");
        match &config.providers["codex"] {
            ProviderConfig::CodexCli {
                models, efforts, ..
            } => {
                assert_eq!(
                    models,
                    &["gpt-5.6-sol".to_string(), "gpt-5.6-terra".to_string()]
                );
                assert_eq!(
                    efforts,
                    &["low".to_string(), "high".to_string(), "max".to_string()]
                );
            }
            other => panic!("expected the Codex CLI, got {other:?}"),
        }
    }

    #[test]
    fn native_codex_defaults_are_explicit() {
        let config = Config::parse(
            r#"
[providers.codex]
kind = "codex_cli"
"#,
        )
        .expect("valid");

        match &config.providers["codex"] {
            ProviderConfig::CodexCli {
                command,
                model,
                allow_mcp,
                timeout_secs,
                ..
            } => {
                assert_eq!(command, "codex");
                assert_eq!(model, DEFAULT_CODEX_MODEL);
                assert!(!allow_mcp);
                assert_eq!(*timeout_secs, 900);
            }
            other => panic!("expected native Codex provider, got {other:?}"),
        }
    }

    /// The whole migration, through the front door.
    ///
    /// The strict parse fails on `kind = "gateway"`, the document is rewritten in
    /// memory, and what comes back is a config the rest of Zest can use — with
    /// notices explaining a shape the user did not write.
    #[test]
    fn a_legacy_gateway_document_loads_through_parse_with_notices() {
        let config = Config::parse(
            r#"
[providers.codex]
kind = "gateway"
base_url = "http://127.0.0.1:8317"
api_key_env = "ZEST_GATEWAY_KEY"
model = "gpt-5.6-sol"
efforts = ["low", "high"]

[providers.claude]
kind = "gateway"
base_url = "http://127.0.0.1:8317"
model = "claude-opus-5"
models = ["claude-opus-5"]

[providers.gemini]
kind = "gateway"
base_url = "http://127.0.0.1:8317"
model = "gemini-3.1-pro"

[default]
provider = "claude"
model = "claude-opus-5"
"#,
        )
        .expect("a legacy gateway document must still load");

        match &config.providers["codex"] {
            ProviderConfig::CodexCli {
                command,
                model,
                efforts,
                ..
            } => {
                assert_eq!(command, "codex");
                assert_eq!(model, "gpt-5.6-sol");
                assert_eq!(efforts, &["low".to_string(), "high".to_string()]);
            }
            other => panic!("expected the Codex CLI, got {other:?}"),
        }
        match &config.providers["claude"] {
            ProviderConfig::ClaudeCode {
                command, models, ..
            } => {
                assert_eq!(command, "claude");
                assert!(models.is_empty(), "API model ids are not CLI aliases");
            }
            other => panic!("expected Claude Code, got {other:?}"),
        }
        assert!(
            !config.providers.contains_key("gemini"),
            "an unmappable entry is dropped rather than guessed at"
        );

        let target = config.default_target().expect("a default survives");
        assert_eq!(target.provider, "claude");
        assert_eq!(
            target.model, None,
            "a pin the migrated provider can no longer offer would be a hard \
             startup error"
        );

        assert_eq!(config.migrations().len(), 2);
        assert_eq!(config.unsupported().len(), 1);
        assert_eq!(config.unsupported()[0].0, "gemini");
        // Every notice reaches a user: the front-ends already print lint output.
        let issues = config.lint();
        assert!(issues.iter().any(|i| i.contains("Codex CLI")), "{issues:?}");
        assert!(
            issues.iter().any(|i| i.contains("Claude Code")),
            "{issues:?}"
        );
    }

    /// A migration must not become a suspect for an unrelated mistake. The
    /// rewrite runs, the result still fails, and the *original* error is what
    /// the user sees.
    #[test]
    fn a_typo_still_reports_the_original_error_after_a_failed_migration() {
        let err = Config::parse(
            r#"
[providers.codex]
kind = "gateway"
base_url = "http://127.0.0.1:8317"
model = "gpt-5.6-sol"

[nonsense]
what = 1
"#,
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("nonsense"),
            "the surviving problem must be named: {err}"
        );
        assert!(
            !err.contains("migrat"),
            "the rewrite is not the story here: {err}"
        );
    }

    /// A config Zest writes today parses strictly, so it must carry no notices.
    #[test]
    fn a_current_document_records_no_migration() {
        let config = Config::parse(FULL).expect("valid");
        assert!(config.migrations().is_empty());
        assert!(config.unsupported().is_empty());
    }

    #[test]
    fn an_unknown_kind_is_rejected_rather_than_ignored() {
        let err = Config::parse(
            r#"
[providers.mystery]
kind = "telepathy"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("telepathy"), "{err}");
    }

    #[test]
    fn a_typo_in_a_field_name_is_rejected() {
        // deny_unknown_fields: a silently ignored `base_urls` would send traffic
        // to the wrong place with no warning.
        let err = Config::parse(
            r#"
[providers.remote]
kind = "openai_compatible"
base_urls = "http://127.0.0.1:8317/v1"
model = "m"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("base_urls"), "{err}");
    }

    #[test]
    fn bash_defaults_to_enabled_with_no_tools_section() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"
"#,
        )
        .expect("valid");
        assert!(config.tools.bash.enabled);
        assert!(config.tools.bash.extra_allowlist.is_empty());
        assert_eq!(
            config.tools.bash.timeout_ms,
            crate::tools::bash::DEFAULT_TIMEOUT_MS
        );
    }

    #[test]
    fn bash_section_parses_allowlist_and_denylist() {
        let config = Config::parse(
            r#"
[providers.anthropic]
kind = "anthropic"

[tools.bash]
enabled = false
extra_allowlist = [["just", "lint"], ["make", "test"]]
denylist = ["cargo publish"]
timeout_ms = 5000
"#,
        )
        .expect("valid");
        let bash = &config.tools.bash;
        assert!(!bash.enabled);
        assert_eq!(bash.extra_allowlist.len(), 2);
        assert_eq!(bash.extra_allowlist[0], vec!["just", "lint"]);
        assert_eq!(bash.denylist, vec!["cargo publish".to_string()]);
        assert_eq!(bash.timeout_ms, 5000);

        // The settings a tool actually receives carry the same values.
        let settings = bash.settings();
        assert_eq!(settings.timeout_ms, 5000);
        assert_eq!(settings.denylist, vec!["cargo publish".to_string()]);
    }

    #[test]
    fn the_repo_config_parses() {
        // The example is embedded into fresh installs; a typo in its committed
        // `[tools.bash]` block would break launch, not just this test.
        let raw = include_str!("../../../zest.toml.example");
        let config = Config::parse(raw).expect("committed zest.toml.example must parse");
        assert!(config.tools.bash.enabled);
        assert!(config.lint().is_empty(), "{:?}", config.lint());
        let github = config
            .mcp
            .get("github")
            .expect("fresh installs include the GitHub MCP starter");
        assert!(!github.enabled);
        assert_eq!(
            github.http_url(),
            Some("https://api.githubcopilot.com/mcp/")
        );
    }

    #[test]
    fn first_run_config_is_valid_and_never_overwrites_user_config() {
        let dir = crate::fsutil::ScratchDir::new("zest-config-bootstrap-");
        let path = dir.join(CONFIG_FILE);

        assert!(ensure_config_file(&path, DEFAULT_USER_CONFIG).unwrap());
        assert_eq!(
            Config::load_from(&path)
                .unwrap()
                .default_target()
                .unwrap()
                .provider,
            "codex"
        );
        assert!(!ensure_config_file(&path, "this must not replace the user's file").unwrap());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("[providers.codex]"));
    }

    #[test]
    fn an_http_mcp_server_parses_without_a_command() {
        let config = Config::parse(
            r#"
[mcp.remote]
url = "https://example.com/mcp"
timeout_secs = 60

[mcp.remote.headers]
Authorization = "MCP_AUTHORIZATION"
"#,
        )
        .expect("url-only MCP config must parse");
        let server = &config.mcp["remote"];
        assert!(server.command.is_empty());
        assert_eq!(server.http_url(), Some("https://example.com/mcp"));
        assert_eq!(
            server.headers.get("Authorization").map(String::as_str),
            Some("MCP_AUTHORIZATION")
        );
        assert!(server.validate("remote").is_ok());
    }

    #[test]
    fn an_http_mcp_server_parses_a_credential_manager_reference() {
        let config = Config::parse(
            r#"
[mcp.remote]
url = "https://example.com/mcp"

[mcp.remote.header_credentials]
Authorization = "mcp-header:opaque-account"
"#,
        )
        .expect("credential references must parse");
        let server = &config.mcp["remote"];
        assert_eq!(
            server
                .header_credentials
                .get("Authorization")
                .map(String::as_str),
            Some("mcp-header:opaque-account")
        );
        assert!(server.validate("remote").is_ok());
    }

    #[test]
    fn an_mcp_server_rejects_duplicate_case_insensitive_header_sources() {
        let config = Config::parse(
            r#"
[mcp.remote]
url = "https://example.com/mcp"

[mcp.remote.headers]
authorization = "MCP_AUTHORIZATION"

[mcp.remote.header_credentials]
Authorization = "mcp-header:opaque-account"
"#,
        )
        .expect("the document is syntactically valid");
        let error = config.mcp["remote"].validate("remote").unwrap_err();
        assert!(error.contains("more than once"), "{error}");
    }

    #[test]
    fn an_mcp_server_cannot_have_both_a_command_and_a_url() {
        let config = Config::parse(
            r#"
[mcp.mixed]
command = "npx"
url = "https://example.com/mcp"
"#,
        )
        .expect("the document is syntactically valid");
        let error = config.mcp["mixed"].validate("mixed").unwrap_err();
        assert!(error.contains("both"), "{error}");
    }

    #[test]
    fn task_traces_are_off_unless_turned_on() {
        assert!(!Config::env_fallback().usage.task_traces);
        assert!(!Config::parse("").unwrap().usage.task_traces);
        let on = Config::parse("[usage]\ntask_traces = true\n").unwrap();
        assert!(on.usage.task_traces);
        assert!(Config::parse("[usage]\nupload = true\n").is_err());
    }

    #[test]
    fn env_fallback_is_a_working_single_provider_config() {
        let config = Config::env_fallback();
        assert_eq!(config.default_target().unwrap().provider, "anthropic");
        assert!(config.lint().is_empty());
    }

    #[test]
    fn user_env_file_without_a_dot_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("ZEST_TEST_USER_ENV_{}", std::process::id());
        std::env::remove_var(&name);
        std::fs::write(dir.path().join("env"), format!("{name}=from-plain\n")).unwrap();
        load_user_env_files(dir.path());
        let got = std::env::var(&name);
        std::env::remove_var(&name);
        assert_eq!(got.ok().as_deref(), Some("from-plain"));
    }

    #[test]
    fn dotted_user_env_wins_over_the_undotted_file_for_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("ZEST_TEST_USER_ENV_DOT_{}", std::process::id());
        std::env::remove_var(&name);
        std::fs::write(dir.path().join(".env"), format!("{name}=from-dot\n")).unwrap();
        std::fs::write(dir.path().join("env"), format!("{name}=from-plain\n")).unwrap();
        load_user_env_files(dir.path());
        let got = std::env::var(&name);
        std::env::remove_var(&name);
        assert_eq!(got.ok().as_deref(), Some("from-dot"));
    }
}
