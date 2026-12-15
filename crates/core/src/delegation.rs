//! Durable coordinator/worker/reviewer delegation records.
//!
//! The coordinator is intentionally a small data model rather than a second
//! provider runtime.  Jobs are project-local, versioned, and written with the
//! same atomic-file conventions as chat lifecycle records.  The desktop owns
//! scheduling; this module owns the invariants that must survive a restart.

use crate::process_job::HideConsoleWindow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{ExternalAgentConfig, ExternalWorkspace};
use crate::error::{HarnessError, Result};
use crate::fsutil;
use crate::orchestration::{
    DispatchRole, DispatchStatus, GateStatus, LifecyclePhase, MessageKind, OrchestrationState,
    WorktreeLineage,
};
use crate::tools::sensitive::is_sensitive_path;
use crate::worker_activity::WorkerLimits;

pub const DELEGATION_FORMAT_VERSION: u32 = 3;
pub const LEGACY_DELEGATION_FORMAT_VERSION: u32 = 1;
pub const V2_DELEGATION_FORMAT_VERSION: u32 = 2;
pub const MAX_FEATURE_TITLE_CHARS: usize = 200;
pub const MAX_FEATURE_OBJECTIVE_CHARS: usize = 16_000;
pub const MAX_FEATURE_LANE_CHARS: usize = 120;
pub const MAX_FEATURE_PATHS: usize = 128;
pub const MAX_FEATURE_PATH_CHARS: usize = 2_000;
pub const MAX_FEATURE_CONTEXT_CHARS: usize = 24_000;
pub const MAX_FEATURE_CARD_JSON_CHARS: usize = 64_000;
pub const MAX_FEATURE_CHECKS: usize = 32;
pub const MAX_FEATURE_CHECK_CHARS: usize = 2_000;
pub const MAX_FEATURE_DEPENDENCIES: usize = 64;
pub const MAX_REVIEW_FINDINGS: usize = 128;
pub const MAX_REVIEW_CHECKS: usize = 64;
pub const MAX_REVIEW_OUTPUT_CHARS: usize = 16_000;
pub const MAX_REVIEW_REPORT_CHARS: usize = 128_000;

static DELEGATION_STATE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static APPLY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn state_lock() -> Result<MutexGuard<'static, ()>> {
    DELEGATION_STATE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| HarnessError::Other("delegation state lock poisoned".into()))
}

fn apply_lock() -> Result<MutexGuard<'static, ()>> {
    APPLY_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| HarnessError::Other("delegation apply lock poisoned".into()))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn clip_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn validate_id(raw: &str, kind: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(HarnessError::Other(format!("{kind} id must not be empty")));
    }
    if raw.len() > 200 {
        return Err(HarnessError::Other(format!("{kind} id is too long")));
    }
    if !raw
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_')
    {
        return Err(HarnessError::Other(format!(
            "{kind} id may only contain ASCII letters, digits, '-' and '_'"
        )));
    }
    Ok(raw.to_string())
}

/// The smallest useful description of a project checkout at dispatch time.
/// The fingerprint is deliberately opaque; no working-tree content is stored
/// in the job record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSnapshot {
    pub head: Option<String>,
    pub fingerprint: String,
    pub captured_at: u64,
}

/// A provider-neutral worker destination. Credentials are resolved by the
/// runtime; they are never represented in a delegation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum DelegationTarget {
    ExternalAgent {
        #[serde(rename = "agentId")]
        agent_id: String,
    },
    Provider {
        #[serde(rename = "providerId")]
        provider_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
}

impl DelegationTarget {
    pub fn identity(&self) -> &str {
        match self {
            Self::ExternalAgent { agent_id } => agent_id,
            Self::Provider { provider_id, .. } => provider_id,
        }
    }

    /// Stable, non-secret identity fingerprint for approval invalidation.
    pub fn fingerprint(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        self.hash_for_fingerprint(&mut hasher);
        format!("target-{}", hasher.finalize().to_hex())
    }

    fn hash_for_fingerprint(&self, state: &mut blake3::Hasher) {
        match self {
            Self::ExternalAgent { agent_id } => {
                state.update(b"external_agent\0");
                state.update(agent_id.as_bytes());
            }
            Self::Provider {
                provider_id,
                model,
                effort,
            } => {
                state.update(b"provider\0");
                state.update(provider_id.as_bytes());
                state.update(b"\0");
                state.update(model.as_deref().unwrap_or_default().as_bytes());
                state.update(b"\0");
                state.update(effort.as_deref().unwrap_or_default().as_bytes());
            }
        }
    }
}

/// Stored as `{"kind":"sameAsWorker"}` or `{"kind":"target","target":{..}}`,
/// the same shape as the coordinator's `ReviewerTargetView`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase", tag = "kind", content = "target")]
pub enum ReviewerTarget {
    #[default]
    SameAsWorker,
    Target(DelegationTarget),
}

impl<'de> Deserialize<'de> for ReviewerTarget {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", tag = "kind", content = "target")]
        enum Stored {
            SameAsWorker,
            Target(DelegationTarget),
        }

        let value = serde_json::Value::deserialize(deserializer)?;
        if let Ok(stored) = Stored::deserialize(&value) {
            return Ok(match stored {
                Stored::SameAsWorker => Self::SameAsWorker,
                Stored::Target(target) => Self::Target(target),
            });
        }
        // Records written before the adjacent tag carried the target flattened
        // beside a second `kind` key: {"kind":"target","kind":"provider",..}.
        // Strict parsing rejected them as a duplicate field, which made the job,
        // and every listing that met it, unreadable. As a JSON value the last
        // `kind` wins, which is the target's own tag, so the target is intact.
        DelegationTarget::deserialize(&value)
            .map(Self::Target)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DelegationOrigin {
    pub coordinator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// The hash `reviewable_diff` records for a worker diff.
pub fn worker_diff_hash(diff: &str) -> String {
    blake3::hash(diff.as_bytes()).to_hex().to_string()
}

/// Proof that a human already approved dispatch for this exact card and target.
///
/// The interactive tool gate writes this after `y`. The coordinator may then
/// enqueue the job without inventing a second approval. A later card edit
/// invalidates the receipt because the fingerprints no longer match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchReceipt {
    pub source: String,
    pub granted_at: u64,
    pub card_fingerprint: String,
    pub worker_fingerprint: String,
    pub reviewer_fingerprint: String,
}

impl DispatchReceipt {
    pub fn for_job(job: &DelegationJob, source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            granted_at: now_millis(),
            card_fingerprint: job.card.fingerprint(),
            worker_fingerprint: job.worker_target().fingerprint(),
            reviewer_fingerprint: job.resolved_reviewer_target().fingerprint(),
        }
    }

    pub fn matches(&self, job: &DelegationJob) -> bool {
        self.card_fingerprint == job.card.fingerprint()
            && self.worker_fingerprint == job.worker_target().fingerprint()
            && self.reviewer_fingerprint == job.resolved_reviewer_target().fingerprint()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetFingerprint {
    pub worker: String,
    pub reviewer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_config_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_credential_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_config_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_credential_fingerprint: Option<String>,
}

/// The exact target state resolved after configuration and credential checks.
///
/// The credential fingerprint never contains a credential value. It is a
/// non-secret availability/reference fingerprint supplied by the desktop
/// resolver, so deleting or changing a configured credential cannot silently
/// reuse an older approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTargetMetadata {
    pub target: DelegationTarget,
    pub config_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_fingerprint: Option<String>,
}

impl ResolvedTargetMetadata {
    pub fn fingerprint(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.target.fingerprint().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.config_fingerprint.as_bytes());
        hasher.update(b"\0");
        if let Some(credential) = &self.credential_fingerprint {
            hasher.update(credential.as_bytes());
        }
        format!("resolved-{}", hasher.finalize().to_hex())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AttemptUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

/// A bounded, explicit implementation request sent to one external worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureCard {
    pub version: u32,
    pub card_id: String,
    pub title: String,
    pub objective: String,
    pub lane: String,
    pub scope: Vec<String>,
    pub context: Vec<String>,
    pub depends_on: Vec<String>,
    pub agent: String,
    /// Normalized v2 worker target. `agent` remains as a source-compatible
    /// bridge for v1 callers and is ignored when this is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_target: Option<DelegationTarget>,
    pub acceptance_checks: Vec<String>,
    pub review_required: bool,
    #[serde(default)]
    pub reviewer_target: ReviewerTarget,
    pub created_at: u64,
}

impl FeatureCard {
    pub fn effective_worker_target(&self) -> DelegationTarget {
        self.worker_target
            .clone()
            .unwrap_or_else(|| DelegationTarget::ExternalAgent {
                agent_id: self.agent.clone(),
            })
    }

    pub fn effective_reviewer_target(&self) -> ReviewerTarget {
        self.reviewer_target.clone()
    }

    /// Stable identity of the bounded request. Used to bind a dispatch receipt
    /// to the card that was actually approved, so a later edit cannot reuse it.
    pub fn fingerprint(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.title.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.objective.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.lane.as_bytes());
        hasher.update(b"\0");
        for path in &self.scope {
            hasher.update(path.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(b"context\0");
        for path in &self.context {
            hasher.update(path.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(b"checks\0");
        for check in &self.acceptance_checks {
            hasher.update(check.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(b"depends\0");
        for dependency in &self.depends_on {
            hasher.update(dependency.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(self.effective_worker_target().fingerprint().as_bytes());
        hasher.update(b"\0");
        match self.effective_reviewer_target() {
            ReviewerTarget::SameAsWorker => {
                hasher.update(b"same\0");
            }
            ReviewerTarget::Target(target) => {
                hasher.update(b"target\0");
                hasher.update(target.fingerprint().as_bytes());
            }
        }
        format!("card-{}", hasher.finalize().to_hex())
    }

    pub fn validate(
        &self,
        root: &Path,
        agents: &BTreeMap<String, ExternalAgentConfig>,
    ) -> Result<()> {
        if self.version != DELEGATION_FORMAT_VERSION {
            return Err(HarnessError::Other(format!(
                "unsupported feature card version {}",
                self.version
            )));
        }
        validate_id(&self.card_id, "feature card")?;
        validate_text(&self.title, "title", MAX_FEATURE_TITLE_CHARS)?;
        validate_text(&self.objective, "objective", MAX_FEATURE_OBJECTIVE_CHARS)?;
        validate_text(&self.lane, "lane", MAX_FEATURE_LANE_CHARS)?;
        if self.scope.is_empty() {
            return Err(HarnessError::Other(
                "feature card scope must not be empty".into(),
            ));
        }
        validate_paths(root, &self.scope, "scope")?;
        validate_paths(root, &self.context, "context")?;
        let context_chars: usize = self.context.iter().map(|path| path.chars().count()).sum();
        if context_chars > MAX_FEATURE_CONTEXT_CHARS {
            return Err(HarnessError::Other(
                "feature card context selection is too large".into(),
            ));
        }
        if self.depends_on.len() > MAX_FEATURE_DEPENDENCIES {
            return Err(HarnessError::Other(
                "too many feature card dependencies".into(),
            ));
        }
        for dependency in &self.depends_on {
            validate_id(dependency, "dependency")?;
        }
        if self.acceptance_checks.len() > MAX_FEATURE_CHECKS {
            return Err(HarnessError::Other("too many acceptance checks".into()));
        }
        for check in &self.acceptance_checks {
            validate_check_command(check)?;
        }
        match self.effective_worker_target() {
            DelegationTarget::ExternalAgent { agent_id } => {
                if agent_id.trim().is_empty() {
                    return Err(HarnessError::Other(
                        "external agent id must not be empty".into(),
                    ));
                }
                let config = agents.get(&agent_id).ok_or_else(|| {
                    HarnessError::Other(format!("external agent {agent_id} is not configured"))
                })?;
                if config.workspace != ExternalWorkspace::Isolated {
                    return Err(HarnessError::Other(
                        "feature cards require an isolated external worker workspace".into(),
                    ));
                }
            }
            DelegationTarget::Provider {
                provider_id,
                model,
                effort,
            } => {
                validate_id(&provider_id, "provider")?;
                if let Some(model) = model {
                    validate_text(&model, "model", 200)?;
                }
                if let Some(effort) = effort {
                    validate_text(&effort, "effort", 32)?;
                }
            }
        }
        if !self.review_required {
            return Err(HarnessError::Other(
                "implementation feature cards require an independent review".into(),
            ));
        }
        let encoded = serde_json::to_string(self)
            .map_err(|error| HarnessError::Other(format!("encode feature card: {error}")))?;
        if encoded.chars().count() > MAX_FEATURE_CARD_JSON_CHARS {
            return Err(HarnessError::Other(
                "feature card payload is too large".into(),
            ));
        }
        Ok(())
    }

    pub fn prompt(
        &self,
        root: &Path,
        snapshot: &WorkspaceSnapshot,
        dependency_summary: &str,
        limits: &WorkerLimits,
    ) -> String {
        let context = bounded_context(root, &self.context);
        let card = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into());
        let limits = limits.prompt_note();
        format!(
            "You are a fresh Zest implementation worker. Work only on this feature card. Do not create delegation jobs, do not address the end user, and do not use unrelated conversation history. Your edits stay in this isolated workspace and will be returned as a diff.\n\n# Feature card\n{card}\n\n# Project instructions and selected context\n{context}\n\n# Dependency summaries\n{dependency_summary}\n\n# Workspace snapshot\nhead={:?}\nfingerprint={}\n\n{limits}\n\nImplement the objective within the declared scope. Run the listed acceptance checks when practical. Return concise JSON with exactly these fields: summary (string), changedFiles (array of relative paths), checksAttempted (array of strings), blockers (array of strings).",
            snapshot.head, snapshot.fingerprint
        )
    }

    pub fn review_prompt(
        &self,
        root: &Path,
        snapshot: &WorkspaceSnapshot,
        worker_result: &WorkerResult,
        checks: &[AcceptanceCheckResult],
        limits: &WorkerLimits,
    ) -> String {
        let limits = limits.prompt_note();
        let context = bounded_context(root, &self.context);
        let card = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into());
        let worker = serde_json::to_string_pretty(worker_result).unwrap_or_else(|_| "{}".into());
        let checks = if checks.is_empty() {
            "(none declared)".to_string()
        } else {
            format!(
                "Zest ran these commands itself, in a separate workspace with the worker diff applied. Treat them as evidence. Zest adds them to the final report, so leave them out of your reply.\n```json\n{}\n```",
                serde_json::to_string_pretty(checks).unwrap_or_else(|_| "[]".into())
            )
        };
        format!(
            "You are a fresh, independent Zest reviewer. Inspect the current isolated workspace and the applied worker diff. You may read files, but you must not edit files and you must not create delegation jobs. Any reviewer-side edits are discarded. Zest runs the card's acceptance checks itself and their results are below, so do not run them yourself. Do not address the end user.\n\n# Feature card\n{card}\n\n# Selected context\n{context}\n\n# Worker result\n{worker}\n\n# Acceptance-check results\n{checks}\n\n# Workspace snapshot\nhead={:?}\nfingerprint={}\n\n{limits}\n\nReply with one JSON object and nothing else. Do not wrap it in markdown or prose. Shape: {{\"decision\":\"accepted\" or \"changes_requested\",\"summary\":\"…\",\"findings\":[{{\"severity\":\"blocking\" or \"advisory\",\"path\":\"relative/path\",\"message\":\"…\"}}]}}. Judge the diff against the objective, the scope and the acceptance-check results.",
            snapshot.head, snapshot.fingerprint
        )
    }
}

fn validate_text(value: &str, field: &str, max: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(HarnessError::Other(format!(
            "feature card {field} must not be empty"
        )));
    }
    if value.chars().count() > max {
        return Err(HarnessError::Other(format!(
            "feature card {field} exceeds {max} characters"
        )));
    }
    if value.contains('\0') {
        return Err(HarnessError::Other(format!(
            "feature card {field} contains NUL"
        )));
    }
    Ok(())
}

fn validate_check_command(command: &str) -> Result<()> {
    if command.trim().is_empty() {
        return Err(HarnessError::Other(
            "acceptance check must not be empty".into(),
        ));
    }
    if command.chars().count() > MAX_FEATURE_CHECK_CHARS {
        return Err(HarnessError::Other(format!(
            "acceptance check exceeds {MAX_FEATURE_CHECK_CHARS} characters"
        )));
    }
    if command.contains('\0') || command.contains('\n') || command.contains('\r') {
        return Err(HarnessError::Other(
            "acceptance checks must be one command per item".into(),
        ));
    }
    Ok(())
}

fn validate_paths(root: &Path, paths: &[String], field: &str) -> Result<()> {
    if paths.len() > MAX_FEATURE_PATHS {
        return Err(HarnessError::Other(format!(
            "too many feature card {field} paths"
        )));
    }
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|error| HarnessError::Other(format!("cannot resolve project root: {error}")))?;
    for raw in paths {
        if raw.chars().count() > MAX_FEATURE_PATH_CHARS {
            return Err(HarnessError::Other(format!(
                "feature card {field} path is too long"
            )));
        }
        let path = safe_relative_path(raw, field)?;
        if is_protected_delegation_path(&path) {
            return Err(HarnessError::Other(format!(
                "feature card {field} path {raw} is protected"
            )));
        }
        let candidate = root.join(&path);
        let existing = if candidate.exists() {
            std::fs::canonicalize(&candidate).map_err(|error| {
                HarnessError::Other(format!(
                    "cannot resolve feature card {field} path {raw}: {error}"
                ))
            })?
        } else {
            nearest_existing(candidate.parent().unwrap_or(root))
        };
        if !existing.starts_with(&canonical_root) {
            return Err(HarnessError::Other(format!(
                "feature card {field} path {raw} resolves outside the project"
            )));
        }
    }
    Ok(())
}

fn is_protected_delegation_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    path.components().any(|component| {
        matches!(
            component,
            Component::Normal(value) if value == ".git" || value == ".zest"
        )
    }) || is_sensitive_path(&normalized)
}

fn safe_relative_path(raw: &str, field: &str) -> Result<PathBuf> {
    if raw.trim().is_empty() || Path::new(raw).is_absolute() {
        return Err(HarnessError::Other(format!(
            "feature card {field} paths must be non-empty and relative"
        )));
    }
    let mut output = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => output.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !output.pop() {
                    return Err(HarnessError::Other(format!(
                        "feature card {field} path {raw} escapes the project"
                    )));
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(HarnessError::Other(format!(
                    "feature card {field} paths must remain inside the project"
                )))
            }
        }
    }
    if output.as_os_str().is_empty() && matches!(raw.trim(), "." | "./") {
        return Ok(PathBuf::from("."));
    }
    if output.as_os_str().is_empty() {
        return Err(HarnessError::Other(format!(
            "feature card {field} path {raw} is invalid"
        )));
    }
    Ok(output)
}

fn bounded_context(root: &Path, paths: &[String]) -> String {
    let mut output = String::new();
    let mut remaining = MAX_FEATURE_CONTEXT_CHARS;
    let instructions = crate::prompt::load_project_docs(root);
    if !instructions.trim().is_empty() {
        output.push_str("## Project instructions\n");
        let clipped = clip_chars(&instructions, remaining.min(12_000));
        remaining = remaining.saturating_sub(clipped.chars().count());
        output.push_str(&clipped);
        output.push('\n');
    }
    for raw in paths {
        if remaining < 100 {
            break;
        }
        let Ok(relative) = safe_relative_path(raw, "context") else {
            continue;
        };
        if is_protected_delegation_path(&relative) {
            continue;
        }
        let path = root.join(&relative);
        let Ok(resolved) = fs::canonicalize(&path) else {
            continue;
        };
        let Ok(canonical_root) = fs::canonicalize(root) else {
            continue;
        };
        if !resolved.starts_with(canonical_root) {
            continue;
        }
        let Ok(content) = fs::read_to_string(&resolved) else {
            continue;
        };
        let take = remaining.min(6_000);
        let clipped = clip_chars(&content, take);
        output.push_str(&format!("\n## {raw}\n{clipped}\n"));
        remaining = remaining.saturating_sub(clipped.chars().count());
    }
    if output.trim().is_empty() {
        "(no selected context files were available)".into()
    } else {
        output
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationStatus {
    Planned,
    AwaitingApproval,
    Queued,
    WorkerRunning,
    ReviewRunning,
    ReadyToApply,
    Accepted,
    ChangesRequested,
    Blocked,
    Failed,
    Cancelled,
    ApplyConflict,
}

impl DelegationStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Accepted | Self::Cancelled | Self::Failed)
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Planned
                | Self::AwaitingApproval
                | Self::Queued
                | Self::WorkerRunning
                | Self::ReviewRunning
                | Self::ChangesRequested
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptRole {
    Worker,
    Reviewer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationAttempt {
    pub attempt_id: String,
    pub role: AttemptRole,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<DelegationTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AttemptUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_target: Option<ResolvedTargetMetadata>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationArtifacts {
    pub worker_diff: String,
    pub worker_result: String,
    pub review_result: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationJob {
    pub version: u32,
    pub job_id: String,
    pub project_root: String,
    pub parent_thread_id: String,
    pub card: FeatureCard,
    #[serde(default)]
    pub reviewer_target: ReviewerTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<DelegationOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_fingerprint: Option<TargetFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_worker_target: Option<ResolvedTargetMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_reviewer_target: Option<ResolvedTargetMetadata>,
    pub status: DelegationStatus,
    /// The coordinator saved its intent to run Git, but has not recorded the outcome yet.
    #[serde(default)]
    apply_pending: bool,
    pub worker_attempt_id: Option<String>,
    pub reviewer_attempt_id: Option<String>,
    pub attempt: u32,
    pub attempts: Vec<DelegationAttempt>,
    pub base_workspace_snapshot: WorkspaceSnapshot,
    pub artifacts: DelegationArtifacts,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub orchestration: OrchestrationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_receipt: Option<DispatchReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Hash of the saved `worker.diff` while it still awaits a verdict. A
    /// card that blocked or failed during review can then be reviewed again
    /// without rerunning the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewable_diff: Option<String>,
    /// The queued run skips the worker and reviews `worker.diff` again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_only: bool,
    /// The snapshot commit the last worker attempt started from. Checks and
    /// reviewers start there too, not from the checkout as it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_base: Option<String>,
}

/// Explain why a queued job cannot proceed because one of its prerequisites
/// can no longer reach `Accepted` without an explicit user action.
pub fn dependency_blocker(job: &DelegationJob, jobs: &[DelegationJob]) -> Option<String> {
    for dependency in &job.card.depends_on {
        let Some(other) = jobs
            .iter()
            .find(|candidate| &candidate.job_id == dependency)
        else {
            return Some(format!("dependency {dependency} is missing"));
        };
        let status = match other.status {
            DelegationStatus::Failed => Some("failed"),
            DelegationStatus::Cancelled => Some("cancelled"),
            _ => None,
        };
        if let Some(status) = status {
            return Some(format!(
                "dependency {dependency} is {status}; resolve it before starting this job"
            ));
        }
    }
    None
}

impl DelegationJob {
    pub fn worker_target(&self) -> DelegationTarget {
        self.card.effective_worker_target()
    }

    pub fn resolved_reviewer_target(&self) -> DelegationTarget {
        match &self.reviewer_target {
            ReviewerTarget::SameAsWorker => self.worker_target(),
            ReviewerTarget::Target(target) => target.clone(),
        }
    }

    pub fn approve(&mut self) -> Result<()> {
        let worker = ResolvedTargetMetadata {
            target: self.worker_target(),
            config_fingerprint: "legacy-target-only".into(),
            credential_fingerprint: None,
        };
        let reviewer = ResolvedTargetMetadata {
            target: self.resolved_reviewer_target(),
            config_fingerprint: "legacy-target-only".into(),
            credential_fingerprint: None,
        };
        self.approve_with_resolved_targets(worker, reviewer)
    }

    pub fn approve_with_resolved_targets(
        &mut self,
        worker: ResolvedTargetMetadata,
        reviewer: ResolvedTargetMetadata,
    ) -> Result<()> {
        if self.status != DelegationStatus::AwaitingApproval {
            return Err(HarnessError::Other(format!(
                "delegation job {:?} is not awaiting approval",
                self.status
            )));
        }
        if worker.target.identity() != self.worker_target().identity() {
            return Err(HarnessError::Other(
                "resolved worker target does not match the requested worker".into(),
            ));
        }
        if reviewer.target.identity() != self.resolved_reviewer_target().identity() {
            return Err(HarnessError::Other(
                "resolved reviewer target does not match the requested reviewer".into(),
            ));
        }
        self.approved_at = Some(now_millis());
        self.approval_fingerprint = Some(TargetFingerprint {
            worker: worker.fingerprint(),
            reviewer: reviewer.fingerprint(),
            worker_config_fingerprint: Some(worker.config_fingerprint.clone()),
            worker_credential_fingerprint: worker.credential_fingerprint.clone(),
            reviewer_config_fingerprint: Some(reviewer.config_fingerprint.clone()),
            reviewer_credential_fingerprint: reviewer.credential_fingerprint.clone(),
        });
        self.resolved_worker_target = Some(worker);
        self.resolved_reviewer_target = Some(reviewer);
        self.updated_at = now_millis();
        self.orchestration.resolve_gate(
            "approval",
            GateStatus::Approved,
            "Dispatch targets approved",
            self.updated_at,
        );
        self.orchestration.add_message(
            MessageKind::Decision,
            "user",
            "Dispatch targets approved",
            self.updated_at,
        );
        Ok(())
    }

    pub fn grant_dispatch_receipt(&mut self, source: impl Into<String>) {
        self.dispatch_receipt = Some(DispatchReceipt::for_job(self, source));
        self.updated_at = now_millis();
    }

    pub fn has_valid_dispatch_receipt(&self) -> bool {
        self.dispatch_receipt
            .as_ref()
            .is_some_and(|receipt| receipt.matches(self))
    }

    pub fn require_updated_at(&self, expected: Option<u64>) -> Result<()> {
        let Some(expected) = expected else {
            return Ok(());
        };
        if self.updated_at == expected {
            return Ok(());
        }
        Err(HarnessError::Other(format!(
            "delegation job {} changed; expected updatedAt {expected}, found {}",
            self.job_id, self.updated_at
        )))
    }

    pub fn is_approved(&self) -> bool {
        self.approved_at.is_some()
            && self
                .approval_fingerprint
                .as_ref()
                .is_some_and(|fingerprint| {
                    let worker = self.resolved_worker_target.as_ref();
                    let reviewer = self.resolved_reviewer_target.as_ref();
                    match (worker, reviewer) {
                        (Some(worker), Some(reviewer)) => {
                            fingerprint.worker == worker.fingerprint()
                                && fingerprint.reviewer == reviewer.fingerprint()
                        }
                        _ => {
                            fingerprint.worker == self.worker_target().fingerprint()
                                && fingerprint.reviewer
                                    == self.resolved_reviewer_target().fingerprint()
                        }
                    }
                })
    }

    pub fn is_approved_for(
        &self,
        worker: &ResolvedTargetMetadata,
        reviewer: &ResolvedTargetMetadata,
    ) -> bool {
        self.approved_at.is_some()
            && self
                .approval_fingerprint
                .as_ref()
                .is_some_and(|fingerprint| {
                    fingerprint.worker == worker.fingerprint()
                        && fingerprint.reviewer == reviewer.fingerprint()
                })
    }

    pub fn transition(&mut self, next: DelegationStatus) -> Result<bool> {
        if self.status == next {
            return Ok(false);
        }
        if matches!(
            self.status,
            DelegationStatus::Accepted | DelegationStatus::Cancelled
        ) {
            return Err(HarnessError::Other(format!(
                "terminal delegation status {:?} cannot transition",
                self.status
            )));
        }
        let allowed = matches!(
            (self.status, next),
            (
                DelegationStatus::Planned,
                DelegationStatus::AwaitingApproval
            ) | (DelegationStatus::AwaitingApproval, DelegationStatus::Queued)
                | (DelegationStatus::Queued, DelegationStatus::WorkerRunning)
                | (DelegationStatus::Queued, DelegationStatus::ReviewRunning)
                | (DelegationStatus::Blocked, DelegationStatus::Queued)
                | (DelegationStatus::Failed, DelegationStatus::Queued)
                | (DelegationStatus::Queued, DelegationStatus::AwaitingApproval)
                | (
                    DelegationStatus::WorkerRunning,
                    DelegationStatus::ReviewRunning
                )
                | (
                    DelegationStatus::ReviewRunning,
                    DelegationStatus::ReadyToApply
                )
                | (
                    DelegationStatus::ReviewRunning,
                    DelegationStatus::ChangesRequested
                )
                | (
                    DelegationStatus::ChangesRequested,
                    DelegationStatus::AwaitingApproval
                )
                | (
                    DelegationStatus::Blocked,
                    DelegationStatus::AwaitingApproval
                )
                | (DelegationStatus::Failed, DelegationStatus::AwaitingApproval)
                | (
                    DelegationStatus::ApplyConflict,
                    DelegationStatus::AwaitingApproval
                )
                | (DelegationStatus::ReadyToApply, DelegationStatus::Accepted)
                | (
                    DelegationStatus::ReadyToApply,
                    DelegationStatus::ApplyConflict
                )
                | (_, DelegationStatus::Blocked)
                | (_, DelegationStatus::Failed)
                | (_, DelegationStatus::Cancelled)
        );
        if !allowed {
            return Err(HarnessError::Other(format!(
                "invalid delegation transition {:?} -> {:?}",
                self.status, next
            )));
        }
        if next == DelegationStatus::Queued && !self.is_approved() {
            return Err(HarnessError::Other(
                "delegation job requires an approval record before queuing".into(),
            ));
        }
        // Leaving `blocked` or `failed` for the queue only reviews the saved
        // diff again; a new worker attempt goes through a fresh approval.
        if next == DelegationStatus::Queued
            && matches!(
                self.status,
                DelegationStatus::Blocked | DelegationStatus::Failed
            )
            && !self.review_only
        {
            return Err(HarnessError::Other(
                "only a review of the saved worker diff can be queued from here; retry for a new worker attempt".into(),
            ));
        }
        if next == DelegationStatus::ReviewRunning
            && self.status == DelegationStatus::Queued
            && !self.review_only
        {
            return Err(HarnessError::Other(
                "a queued job reaches review through its worker".into(),
            ));
        }
        if next == DelegationStatus::AwaitingApproval {
            self.dispatch_receipt = None;
            self.approved_at = None;
            self.approval_fingerprint = None;
            self.resolved_worker_target = None;
            self.resolved_reviewer_target = None;
            self.reviewable_diff = None;
            self.review_only = false;
        }
        if matches!(
            next,
            DelegationStatus::ReadyToApply | DelegationStatus::ChangesRequested
        ) {
            // A verdict exists; asking another reviewer is reviewer shopping.
            self.reviewable_diff = None;
        }
        self.status = next;
        self.apply_pending = false;
        self.updated_at = now_millis();
        self.orchestration.set_phase(
            LifecyclePhase::from(next),
            self.updated_at,
            format!("delegation status changed to {next:?}"),
        );
        Ok(true)
    }

    /// Queue a fresh reviewer for the saved worker diff of a card that
    /// blocked or failed before any verdict. `saved_diff` is the current
    /// `worker.diff`; it must be the diff the worker attempt produced.
    pub fn queue_review_again(&mut self, saved_diff: &str) -> Result<()> {
        if !matches!(
            self.status,
            DelegationStatus::Blocked | DelegationStatus::Failed
        ) {
            return Err(HarnessError::Other(
                "only a blocked or failed card can be reviewed again".into(),
            ));
        }
        if self.reviewable_diff.as_deref() != Some(worker_diff_hash(saved_diff).as_str()) {
            return Err(HarnessError::Other(
                "this card has no worker diff awaiting a verdict; retry for a new worker attempt"
                    .into(),
            ));
        }
        if !self.is_approved() {
            return Err(HarnessError::Other(
                "this card is no longer approved; retry and approve it again".into(),
            ));
        }
        self.review_only = true;
        if let Err(error) = self.transition(DelegationStatus::Queued) {
            self.review_only = false;
            return Err(error);
        }
        self.error = None;
        self.orchestration.add_message(
            MessageKind::Decision,
            "user",
            "Review again requested; the saved worker diff is reviewed by a fresh reviewer",
            self.updated_at,
        );
        Ok(())
    }

    pub fn block_interrupted_apply(&mut self) -> Result<bool> {
        if self.status != DelegationStatus::ReadyToApply || !self.apply_pending {
            return Ok(false);
        }
        self.transition(DelegationStatus::Blocked)?;
        self.set_error(
            "Apply was interrupted before its result was saved. Inspect the project changes and worker.diff before retrying. Some or all changes may already be present.",
        );
        Ok(true)
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        let message = clip_chars(&message.into(), 4_000);
        self.error = Some(message.clone());
        self.updated_at = now_millis();
        self.orchestration
            .add_message(MessageKind::Error, "coordinator", message, self.updated_at);
        match self.orchestration.phase {
            LifecyclePhase::Blocked | LifecyclePhase::Failed => self.orchestration.open_gate(
                "recovery",
                "Recovery",
                self.error.as_deref().unwrap_or_default(),
                self.updated_at,
            ),
            LifecyclePhase::ChangesRequested => self.orchestration.open_gate(
                "changes",
                "Requested changes",
                self.error.as_deref().unwrap_or_default(),
                self.updated_at,
            ),
            _ => {}
        }
    }

    pub fn start_attempt(&mut self, role: AttemptRole, agent: &str) -> Result<String> {
        let target = if role == AttemptRole::Reviewer {
            self.resolved_reviewer_target()
        } else {
            self.worker_target()
        };
        self.start_attempt_for_target(role, agent, target)
    }

    pub fn start_attempt_for_target(
        &mut self,
        role: AttemptRole,
        agent: &str,
        target: DelegationTarget,
    ) -> Result<String> {
        self.start_attempt_with_metadata(
            role,
            agent,
            ResolvedTargetMetadata {
                target,
                config_fingerprint: "unresolved".into(),
                credential_fingerprint: None,
            },
        )
    }

    pub fn start_attempt_with_metadata(
        &mut self,
        role: AttemptRole,
        agent: &str,
        resolved_target: ResolvedTargetMetadata,
    ) -> Result<String> {
        if role == AttemptRole::Worker {
            self.attempt = self.attempt.saturating_add(1);
        }
        let prefix = match role {
            AttemptRole::Worker => "worker",
            AttemptRole::Reviewer => "reviewer",
        };
        let attempt_id = crate::thread::new_id(prefix);
        let target_identity = resolved_target.target.identity().to_string();
        let attempt = DelegationAttempt {
            attempt_id: attempt_id.clone(),
            role: role.clone(),
            agent: agent.to_string(),
            target: Some(resolved_target.target.clone()),
            target_fingerprint: Some(resolved_target.fingerprint()),
            usage: None,
            resolved_target: Some(resolved_target),
            started_at: now_millis(),
            finished_at: None,
        };
        if role == AttemptRole::Worker {
            self.worker_attempt_id = Some(attempt_id.clone());
        } else {
            self.reviewer_attempt_id = Some(attempt_id.clone());
        }
        self.attempts.push(attempt);
        self.updated_at = now_millis();
        self.orchestration.start_dispatch(
            attempt_id.clone(),
            match role {
                AttemptRole::Worker => DispatchRole::Worker,
                AttemptRole::Reviewer => DispatchRole::Reviewer,
            },
            target_identity,
            self.attempt,
            self.updated_at,
        );
        Ok(attempt_id)
    }

    pub fn set_attempt_usage(&mut self, attempt_id: &str, usage: AttemptUsage) -> Result<()> {
        let attempt = self
            .attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
            .ok_or_else(|| {
                HarnessError::Other(format!("unknown delegation attempt {attempt_id}"))
            })?;
        attempt.usage = Some(usage);
        self.updated_at = now_millis();
        Ok(())
    }

    pub fn set_attempt_resolved_target(
        &mut self,
        attempt_id: &str,
        target: ResolvedTargetMetadata,
    ) -> Result<()> {
        let attempt = self
            .attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
            .ok_or_else(|| {
                HarnessError::Other(format!("unknown delegation attempt {attempt_id}"))
            })?;
        attempt.target = Some(target.target.clone());
        attempt.target_fingerprint = Some(target.fingerprint());
        attempt.resolved_target = Some(target);
        self.updated_at = now_millis();
        Ok(())
    }

    pub fn finish_attempt(&mut self, attempt_id: &str) {
        if let Some(attempt) = self
            .attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
        {
            attempt.finished_at = Some(now_millis());
        }
        self.updated_at = now_millis();
        self.orchestration.finish_dispatch(
            DispatchStatus::Completed,
            self.updated_at,
            "dispatch completed",
        );
    }

    pub fn finish_active_attempts(&mut self) {
        self.finish_active_attempts_with_status(
            DispatchStatus::Cancelled,
            "dispatch stopped during recovery",
        );
    }

    pub fn finish_active_attempts_with_status(
        &mut self,
        dispatch_status: DispatchStatus,
        detail: impl AsRef<str>,
    ) {
        let now = now_millis();
        let mut changed = false;
        for attempt in &mut self.attempts {
            if attempt.finished_at.is_none() {
                attempt.finished_at = Some(now);
                changed = true;
            }
        }
        if changed {
            self.updated_at = now;
            self.orchestration
                .finish_dispatch(dispatch_status, now, detail);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerResult {
    pub summary: String,
    #[serde(alias = "changed_files")]
    pub changed_files: Vec<String>,
    #[serde(alias = "checks_attempted")]
    pub checks_attempted: Vec<String>,
    pub blockers: Vec<String>,
}

impl WorkerResult {
    pub fn from_external(text: &str, diff: &str) -> Option<Self> {
        if let Ok(value) = serde_json::from_str::<Self>(text.trim()) {
            if !value.summary.trim().is_empty() {
                return Some(value);
            }
        }
        let summary = text.trim();
        if summary.is_empty() {
            return None;
        }
        Some(Self {
            summary: clip_chars(summary, 8_000),
            changed_files: diff_paths(diff),
            checks_attempted: Vec::new(),
            blockers: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    #[serde(alias = "accept", alias = "approved", alias = "approve")]
    Accepted,
    #[serde(alias = "changes", alias = "reject", alias = "rejected")]
    ChangesRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeverity {
    Blocking,
    Advisory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFinding {
    pub severity: ReviewSeverity,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCheckResult {
    pub command: String,
    pub status: CheckStatus,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewReport {
    pub decision: ReviewDecision,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
    #[serde(default)]
    pub checks: Vec<AcceptanceCheckResult>,
}

impl ReviewReport {
    pub fn parse(raw: &str, required_checks: &[String]) -> Result<Self> {
        let value = raw.trim();
        if value.chars().count() > MAX_REVIEW_REPORT_CHARS {
            return Err(HarnessError::Other("reviewer report is too large".into()));
        }
        let report: Self = parse_review_json(value)?;
        report.validate(required_checks)?;
        Ok(report)
    }

    /// Parse a reviewer's verdict and attach the acceptance-check results the
    /// coordinator recorded itself. Any `checks` the reviewer wrote are
    /// ignored: the reviewer judges, it does not transcribe command output.
    pub fn parse_verdict(raw: &str, checks: Vec<AcceptanceCheckResult>) -> Result<Self> {
        let value = raw.trim();
        if value.chars().count() > MAX_REVIEW_REPORT_CHARS {
            return Err(HarnessError::Other("reviewer report is too large".into()));
        }
        let verdict: ReviewVerdict = parse_review_json(value)?;
        let report = Self {
            decision: verdict.decision,
            summary: verdict.summary,
            findings: verdict.findings,
            checks,
        };
        report.validate(&[])?;
        Ok(report)
    }

    /// Why an accepted verdict still cannot be applied, naming the first
    /// acceptance check that did not pass.
    pub fn unmet_check(&self, required_checks: &[String]) -> Option<String> {
        required_checks.iter().find_map(|required| {
            match self.checks.iter().find(|check| check.command == *required) {
                None => Some(format!("acceptance check `{required}` has no result")),
                Some(check) if check.status == CheckStatus::Failed => {
                    Some(format!("acceptance check `{required}` failed"))
                }
                Some(check) if check.status == CheckStatus::Skipped => Some(format!(
                    "acceptance check `{required}` was not run: {}",
                    check.output
                )),
                Some(_) => None,
            }
        })
    }

    pub fn validate(&self, required_checks: &[String]) -> Result<()> {
        if self.summary.trim().is_empty() || self.summary.chars().count() > 8_000 {
            return Err(HarnessError::Other(
                "review report summary is missing or too long".into(),
            ));
        }
        if self.findings.len() > MAX_REVIEW_FINDINGS {
            return Err(HarnessError::Other(
                "review report has too many findings".into(),
            ));
        }
        for finding in &self.findings {
            if finding.path.trim().is_empty() || finding.message.trim().is_empty() {
                return Err(HarnessError::Other("review finding is incomplete".into()));
            }
            if finding.message.chars().count() > 8_000 {
                return Err(HarnessError::Other("review finding is too long".into()));
            }
        }
        if self.checks.len() > MAX_REVIEW_CHECKS {
            return Err(HarnessError::Other(
                "review report has too many checks".into(),
            ));
        }
        for check in &self.checks {
            validate_check_command(&check.command)?;
            if check.output.chars().count() > MAX_REVIEW_OUTPUT_CHARS {
                return Err(HarnessError::Other(
                    "review check output is too long".into(),
                ));
            }
        }
        for required in required_checks {
            let Some(evidence) = self.checks.iter().find(|check| check.command == *required) else {
                return Err(HarnessError::Other(format!(
                    "review report is missing required check: {required}"
                )));
            };
            if evidence.output.trim().is_empty()
                || (self.decision == ReviewDecision::Accepted
                    && evidence.status != CheckStatus::Passed)
            {
                return Err(HarnessError::Other(format!(
                    "required check lacks evidence: {required}"
                )));
            }
        }
        Ok(())
    }

    pub fn can_accept(&self, required_checks: &[String]) -> bool {
        self.validate(required_checks).is_ok()
            && self.decision == ReviewDecision::Accepted
            && !self
                .findings
                .iter()
                .any(|finding| finding.severity == ReviewSeverity::Blocking)
    }
}

/// The part of a review report the reviewer owns.
#[derive(Debug, Deserialize)]
struct ReviewVerdict {
    decision: ReviewDecision,
    summary: String,
    #[serde(default)]
    findings: Vec<ReviewFinding>,
}

fn parse_review_json<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    let mut last_error = None;
    let mut consider = |payload: &str| -> Option<T> {
        match deserialize_review_prefix(payload) {
            Ok(report) => Some(report),
            Err(error) => {
                last_error = Some(error);
                None
            }
        }
    };
    if let Some(report) = consider(raw) {
        return Ok(report);
    }
    if raw.trim_start().starts_with('"') {
        let mut de = serde_json::Deserializer::from_str(raw.trim_start());
        if let Ok(inner) = String::deserialize(&mut de) {
            if let Some(report) = consider(&inner) {
                return Ok(report);
            }
        }
    }
    let fences = fenced_blocks(raw);
    for block in fences.iter().filter(|block| is_json_fence(block.lang)) {
        if let Some(report) = consider(block.body) {
            return Ok(report);
        }
    }
    for block in fences.iter().filter(|block| !is_json_fence(block.lang)) {
        if let Some(report) = consider(block.body) {
            return Ok(report);
        }
    }
    for slice in objects_near_decision_keys(raw) {
        if let Some(report) = consider(slice) {
            return Ok(report);
        }
    }
    let mut rest = raw;
    let mut scanned = 0;
    while let Some(offset) = rest.find('{') {
        if let Some(report) = consider(&rest[offset..]) {
            return Ok(report);
        }
        rest = &rest[offset + 1..];
        scanned += 1;
        if scanned >= 256 {
            break;
        }
    }
    Err(HarnessError::Other(format!(
        "reviewer returned malformed JSON: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no JSON object found".into())
    )))
}

fn deserialize_review_prefix<T: serde::de::DeserializeOwned>(
    raw: &str,
) -> std::result::Result<T, serde_json::Error> {
    let trimmed = raw.trim_start();
    match deserialize_report_or_normalized(trimmed) {
        Ok(report) => Ok(report),
        Err(error) => {
            let stripped = strip_trailing_commas(trimmed);
            if stripped != trimmed {
                deserialize_report_or_normalized(&stripped)
            } else {
                Err(error)
            }
        }
    }
}

fn deserialize_report_or_normalized<T: serde::de::DeserializeOwned>(
    raw: &str,
) -> std::result::Result<T, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw);
    match T::deserialize(&mut de) {
        Ok(report) => Ok(report),
        Err(error) => {
            let mut de = serde_json::Deserializer::from_str(raw);
            match serde_json::Value::deserialize(&mut de) {
                Ok(value) => serde_json::from_value(normalize_review_value(value)),
                Err(_) => Err(error),
            }
        }
    }
}

fn normalize_review_value(mut value: serde_json::Value) -> serde_json::Value {
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    if let Some(verdict) = object.remove("verdict") {
        object.entry("decision").or_insert(verdict);
    }
    if let Some(serde_json::Value::String(decision)) = object.get_mut("decision") {
        let normalized = decision.trim().replace('-', "_").to_ascii_lowercase();
        *decision = match normalized.as_str() {
            "accept" | "approved" | "approve" | "pass" | "passed" | "ok" => "accepted".into(),
            "changes" | "reject" | "rejected" | "request_changes" | "changesrequested" => {
                "changes_requested".into()
            }
            other => other.to_string(),
        };
    }
    for key in ["findings", "checks"] {
        if matches!(object.get(key), Some(serde_json::Value::Null)) {
            object.insert(key.to_string(), serde_json::Value::Array(Vec::new()));
        }
    }
    if let Some(serde_json::Value::Array(findings)) = object.get_mut("findings") {
        for finding in findings {
            if let Some(serde_json::Value::String(severity)) = finding.get_mut("severity") {
                *severity = severity.trim().to_ascii_lowercase();
            }
        }
    }
    if let Some(serde_json::Value::Array(checks)) = object.get_mut("checks") {
        for check in checks {
            if let Some(serde_json::Value::String(status)) = check.get_mut("status") {
                *status = status.trim().to_ascii_lowercase();
            }
        }
    }
    value
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    let mut escape = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut next = index + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && (bytes[next] == b'}' || bytes[next] == b']') {
                index += 1;
                continue;
            }
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

struct FencedBlock<'a> {
    lang: &'a str,
    body: &'a str,
}

fn fenced_blocks(raw: &str) -> Vec<FencedBlock<'_>> {
    let mut blocks = Vec::new();
    let mut rest = raw;
    while let Some(open) = rest.find("```") {
        let after = &rest[open + 3..];
        let (lang, body) = match after.find('\n') {
            Some(newline) => (
                after[..newline].trim().trim_end_matches('\r'),
                &after[newline + 1..],
            ),
            None => {
                let lang_len = after
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
                    .unwrap_or(0);
                (after[..lang_len].trim(), after[lang_len..].trim_start())
            }
        };
        let Some(close) = body.find("```") else {
            break;
        };
        blocks.push(FencedBlock {
            lang,
            body: body[..close].trim(),
        });
        rest = &body[close + 3..];
        if blocks.len() >= 32 {
            break;
        }
    }
    blocks
}

fn is_json_fence(lang: &str) -> bool {
    matches!(
        lang.to_ascii_lowercase().as_str(),
        "json" | "jsonc" | "json5"
    )
}

fn objects_near_decision_keys(raw: &str) -> Vec<&str> {
    let lower = raw.to_ascii_lowercase();
    let mut seen = Vec::new();
    let mut slices = Vec::new();
    for key in ["\"decision\"", "\"verdict\""] {
        let mut from = 0;
        while let Some(relative) = lower[from..].find(key) {
            let at = from + relative;
            for start in object_starts_before(raw, at) {
                if !seen.contains(&start) {
                    seen.push(start);
                    slices.push(&raw[start..]);
                }
            }
            from = at + key.len();
            if slices.len() >= 24 {
                return slices;
            }
        }
    }
    slices
}

fn object_starts_before(raw: &str, key_at: usize) -> Vec<usize> {
    let bytes = raw.as_bytes();
    let mut starts = Vec::new();
    let mut depth = 0i32;
    let mut index = key_at;
    while index > 0 {
        index -= 1;
        match bytes[index] {
            b'}' => depth += 1,
            b'{' => {
                if depth == 0 {
                    starts.push(index);
                    if starts.len() >= 8 {
                        break;
                    }
                } else {
                    depth -= 1;
                }
            }
            _ => {}
        }
    }
    starts
}

pub fn validate_review_paths(root: &Path, report: &ReviewReport) -> Result<()> {
    for finding in &report.findings {
        let relative = safe_relative_path(&finding.path, "review finding")?;
        let candidate = root.join(relative);
        let existing = nearest_existing(candidate.parent().unwrap_or(root));
        let root = fs::canonicalize(root)
            .map_err(|error| HarnessError::Other(format!("resolve project root: {error}")))?;
        if !existing.starts_with(root) {
            return Err(HarnessError::Other(format!(
                "review finding path escapes the project: {}",
                finding.path
            )));
        }
    }
    Ok(())
}

/// A job file in the store that [`DelegationStore::list_all`] could not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableJob {
    pub job_id: String,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct DelegationStore {
    root: PathBuf,
}

impl DelegationStore {
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
        let root = project_root.as_ref().to_path_buf();
        fs::create_dir_all(root.join(".zest").join("delegations"))
            .map_err(|error| HarnessError::Other(format!("create delegation store: {error}")))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join(".zest").join("delegations")
    }

    fn job_path(&self, job_id: &str) -> Result<PathBuf> {
        Ok(self
            .dir()
            .join(format!("{}.json", validate_id(job_id, "delegation job")?)))
    }

    fn artifact_path(&self, job_id: &str, name: &str) -> Result<PathBuf> {
        let job_id = validate_id(job_id, "delegation job")?;
        let name = match name {
            "worker.diff"
            | "worker-result.json"
            | "review-result.json"
            | "worker-partial.diff"
            | "worker-transcript.jsonl" => name,
            _ => return Err(HarnessError::Other("unknown delegation artifact".into())),
        };
        let path = self.dir().join(job_id).join(name);
        Ok(path)
    }

    pub fn load(&self, job_id: &str) -> Result<Option<DelegationJob>> {
        let job_id = validate_id(job_id, "delegation job")?;
        read_job(&self.job_path(&job_id)?, &job_id)
    }

    pub fn begin_apply(&self, job: &mut DelegationJob) -> Result<()> {
        if job.status != DelegationStatus::ReadyToApply || job.apply_pending {
            return Err(HarnessError::Other(
                "expected a reviewed job awaiting apply".into(),
            ));
        }
        job.apply_pending = true;
        self.save(job)
    }

    pub fn save(&self, job: &DelegationJob) -> Result<()> {
        validate_id(&job.job_id, "delegation job")?;
        if job.version != DELEGATION_FORMAT_VERSION {
            return Err(HarnessError::Other(
                "unsupported delegation job version".into(),
            ));
        }
        let _guard = state_lock()?;
        let path = self.job_path(&job.job_id)?;
        let mut applying = job.apply_pending;
        if let Some(current) = read_job(&path, &job.job_id)? {
            applying |= current.apply_pending;
            if current.status == DelegationStatus::Cancelled
                && job.status != DelegationStatus::Cancelled
            {
                return Err(HarnessError::Other(
                    "delegation job was cancelled while this attempt was running".into(),
                ));
            }
        }
        if applying {
            return fsutil::atomic_write_json_durable(&path, job, &self.root).map_err(|error| {
                HarnessError::Other(format!(
                    "persist apply for delegation {}: {error}",
                    job.job_id
                ))
            });
        }
        write_json(&path, "delegation job", &job.job_id, job)
    }

    pub fn create(
        &self,
        parent_thread_id: &str,
        mut card: FeatureCard,
        snapshot: WorkspaceSnapshot,
    ) -> Result<DelegationJob> {
        validate_id(parent_thread_id, "parent thread")?;
        if card.card_id.trim().is_empty() {
            card.card_id = crate::thread::new_id("card");
        }
        card.validate(&self.root, &BTreeMap::new())
            .or_else(|error| {
                // The caller normally validates with the configured agent map. The
                // store still validates all local invariants without requiring a
                // second copy of config, so only the agent lookup error is ignored.
                if error.to_string().contains("external agent") {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
        let existing = self.list()?;
        for dependency in &card.depends_on {
            if !existing.iter().any(|job| &job.job_id == dependency) {
                return Err(HarnessError::Other(format!(
                    "feature card dependency {dependency} does not exist"
                )));
            }
        }
        let job_id = crate::thread::new_id("job");
        let now = now_millis();
        let mut orchestration = OrchestrationState::new(
            format!("run-{job_id}"),
            card.card_id.clone(),
            parent_thread_id,
            capture_worktree_lineage(&self.root, &snapshot),
        );
        orchestration.set_phase(
            LifecyclePhase::AwaitingApproval,
            now,
            "feature card is waiting for dispatch approval",
        );
        let job = DelegationJob {
            version: DELEGATION_FORMAT_VERSION,
            job_id: job_id.clone(),
            project_root: self.root.to_string_lossy().into_owned(),
            parent_thread_id: parent_thread_id.to_string(),
            reviewer_target: card.effective_reviewer_target(),
            origin: Some(DelegationOrigin {
                coordinator: "zest".into(),
                chat_id: None,
                thread_id: Some(parent_thread_id.to_string()),
                idempotency_key: None,
            }),
            approved_at: None,
            approval_fingerprint: None,
            resolved_worker_target: None,
            resolved_reviewer_target: None,
            card: {
                if card.worker_target.is_none() {
                    card.worker_target = Some(card.effective_worker_target());
                }
                card
            },
            status: DelegationStatus::AwaitingApproval,
            apply_pending: false,
            worker_attempt_id: None,
            reviewer_attempt_id: None,
            attempt: 0,
            attempts: Vec::new(),
            base_workspace_snapshot: snapshot,
            artifacts: DelegationArtifacts {
                worker_diff: format!(".zest/delegations/{job_id}/worker.diff"),
                worker_result: format!(".zest/delegations/{job_id}/worker-result.json"),
                review_result: format!(".zest/delegations/{job_id}/review-result.json"),
            },
            created_at: now,
            updated_at: now,
            error: None,
            orchestration,
            dispatch_receipt: None,
            idempotency_key: None,
            reviewable_diff: None,
            review_only: false,
            worker_base: None,
        };
        if self.load(&job_id)?.is_some() {
            return Err(HarnessError::Other(
                "generated duplicate delegation job id".into(),
            ));
        }
        self.save(&job)?;
        Ok(job)
    }

    pub fn find_by_idempotency_key(&self, key: &str) -> Result<Option<DelegationJob>> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(None);
        }
        Ok(self
            .list()?
            .into_iter()
            .find(|job| job.idempotency_key.as_deref() == Some(key)))
    }

    /// Every readable job, newest first. A job file that cannot be read is
    /// left out (see [`Self::list_all`]), so one corrupt card cannot hide the
    /// board or stall the queue.
    pub fn list(&self) -> Result<Vec<DelegationJob>> {
        Ok(self.list_all()?.0)
    }

    /// Every readable job, newest first, and the job files that could not be
    /// read with the reason.
    pub fn list_all(&self) -> Result<(Vec<DelegationJob>, Vec<UnreadableJob>)> {
        let _guard = state_lock()?;
        let mut jobs: Vec<DelegationJob> = Vec::new();
        let mut unreadable = Vec::new();
        let entries = fs::read_dir(self.dir())
            .map_err(|error| HarnessError::Other(format!("list delegation jobs: {error}")))?;
        for entry in entries {
            let entry = entry.map_err(|error| HarnessError::Other(error.to_string()))?;
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            match read_job(&path, id) {
                Ok(Some(job)) => jobs.push(job),
                Ok(None) => {}
                Err(error) => unreadable.push(UnreadableJob {
                    job_id: id.to_string(),
                    error: error.to_string(),
                }),
            }
        }
        jobs.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.job_id.cmp(&right.job_id))
        });
        Ok((jobs, unreadable))
    }

    pub fn write_artifact(&self, job_id: &str, name: &str, data: &[u8]) -> Result<()> {
        let path = self.artifact_path(job_id, name)?;
        fsutil::atomic_write(&path, data).map_err(|error| {
            HarnessError::Other(format!(
                "write delegation artifact {}: {error}",
                path.display()
            ))
        })
    }

    pub fn read_artifact(&self, job_id: &str, name: &str) -> Result<Vec<u8>> {
        let path = self.artifact_path(job_id, name)?;
        fs::read(&path).map_err(|error| {
            HarnessError::Other(format!(
                "read delegation artifact {}: {error}",
                path.display()
            ))
        })
    }

    pub fn reconcile_after_restart(&self) -> Result<Vec<DelegationJob>> {
        let mut changed = Vec::new();
        for mut job in self.list()? {
            if job.block_interrupted_apply()? {
                self.save(&job)?;
                changed.push(job);
                continue;
            }
            if !matches!(
                job.status,
                DelegationStatus::WorkerRunning | DelegationStatus::ReviewRunning
            ) {
                continue;
            }
            job.transition(DelegationStatus::Blocked)?;
            job.finish_active_attempts();
            job.set_error("The app restarted while this job was running. Review the artifacts and start a fresh attempt.");
            self.save(&job)?;
            changed.push(job);
        }
        Ok(changed)
    }

    pub fn transition(
        &self,
        job_id: &str,
        next: DelegationStatus,
    ) -> Result<Option<DelegationJob>> {
        let Some(mut job) = self.load(job_id)? else {
            return Ok(None);
        };
        job.transition(next)?;
        self.save(&job)?;
        Ok(Some(job))
    }

    pub fn update(&self, mut job: DelegationJob) -> Result<DelegationJob> {
        job.updated_at = now_millis();
        self.save(&job)?;
        Ok(job)
    }
}

fn read_job(path: &Path, id: &str) -> Result<Option<DelegationJob>> {
    let Some(mut value) = read_json::<serde_json::Value>(path, "delegation job", id)? else {
        return Ok(None);
    };
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if version == u64::from(LEGACY_DELEGATION_FORMAT_VERSION) {
        let card = value
            .get_mut("card")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| {
                HarnessError::Other(format!("delegation job {id} has no feature card"))
            })?;
        let agent = card
            .get("agent")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| HarnessError::Other(format!("legacy delegation job {id} has no agent")))?
            .to_string();
        card.insert(
            "version".into(),
            serde_json::json!(DELEGATION_FORMAT_VERSION),
        );
        card.insert(
            "workerTarget".into(),
            serde_json::json!({"kind":"externalAgent", "agentId":agent}),
        );
        card.insert(
            "reviewerTarget".into(),
            serde_json::json!({"kind":"sameAsWorker"}),
        );
        card.insert("reviewRequired".into(), serde_json::json!(true));
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "version".into(),
                serde_json::json!(DELEGATION_FORMAT_VERSION),
            );
            object.insert(
                "reviewerTarget".into(),
                serde_json::json!({"kind":"sameAsWorker"}),
            );
            object.insert("approvedAt".into(), serde_json::Value::Null);
            object.insert("approvalFingerprint".into(), serde_json::Value::Null);
            object.insert("origin".into(), serde_json::json!({"coordinator":"legacy"}));
            if matches!(
                object.get("status").and_then(serde_json::Value::as_str),
                Some("worker_running" | "review_running")
            ) {
                object.insert("status".into(), serde_json::json!("blocked"));
                object.insert(
                    "error".into(),
                    serde_json::json!("Legacy running job recovered after restart; explicit approval is required for a fresh attempt."),
                );
            }
        }
    }
    if version == u64::from(V2_DELEGATION_FORMAT_VERSION) {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "version".into(),
                serde_json::json!(DELEGATION_FORMAT_VERSION),
            );
            if let Some(card) = object
                .get_mut("card")
                .and_then(serde_json::Value::as_object_mut)
            {
                card.insert(
                    "version".into(),
                    serde_json::json!(DELEGATION_FORMAT_VERSION),
                );
            }
        }
    }
    let mut job: DelegationJob = serde_json::from_value(value).map_err(|error| {
        HarnessError::Other(format!(
            "delegation job {id} is corrupt at {}: {error}",
            path.display()
        ))
    })?;
    if job.version != DELEGATION_FORMAT_VERSION {
        return Err(HarnessError::Other(format!(
            "unsupported delegation job version {}",
            job.version
        )));
    }
    let needs_orchestration_repair = job.orchestration.is_uninitialized();
    if needs_orchestration_repair {
        let mut orchestration = OrchestrationState::new(
            format!("run-{}", job.job_id),
            job.card.card_id.clone(),
            job.parent_thread_id.clone(),
            capture_worktree_lineage(Path::new(&job.project_root), &job.base_workspace_snapshot),
        );
        orchestration.set_phase(
            LifecyclePhase::from(job.status),
            job.updated_at,
            "recovered orchestration state from the delegation record",
        );
        job.orchestration = orchestration;
    }
    if version == u64::from(LEGACY_DELEGATION_FORMAT_VERSION)
        || version == u64::from(V2_DELEGATION_FORMAT_VERSION)
        || needs_orchestration_repair
    {
        write_json(path, "migrated delegation job", id, &job)?;
    }
    Ok(Some(job))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path, kind: &str, id: &str) -> Result<Option<T>> {
    let body = match fs::read_to_string(path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(HarnessError::Other(format!(
                "read {kind} {id} {}: {error}",
                path.display()
            )))
        }
    };
    serde_json::from_str(&body).map(Some).map_err(|error| {
        HarnessError::Other(format!(
            "{kind} {id} is corrupt at {}: {error}",
            path.display()
        ))
    })
}

fn write_json<T: Serialize>(path: &Path, kind: &str, id: &str, value: &T) -> Result<()> {
    fsutil::atomic_write_json(path, value).map_err(|error| {
        HarnessError::Other(format!("write {kind} {id} {}: {error}", path.display()))
    })
}

/// Capture only stable checkout metadata. This is synchronous because it is
/// used at the tool boundary and by the explicit apply command, never inside
/// an external worker stream.
pub fn capture_worktree_lineage(root: &Path, snapshot: &WorkspaceSnapshot) -> WorktreeLineage {
    let branch = git_output(root, &["branch", "--show-current"]);
    WorktreeLineage {
        base_ref: branch.clone(),
        start_ref: snapshot.head.clone(),
        branch,
        checkout_path: Some(root.to_string_lossy().into_owned()),
        host: "local".into(),
        parent_task: None,
    }
}

pub fn capture_workspace_snapshot(root: &Path) -> WorkspaceSnapshot {
    let head = git_output(root, &["rev-parse", "HEAD"]);
    let status =
        git_bytes(root, &["status", "--porcelain=v1", "--untracked-files=all"]).unwrap_or_default();
    let tracked = git_bytes(root, &["diff", "--binary", "HEAD", "--"]).unwrap_or_default();
    let untracked =
        git_bytes(root, &["ls-files", "--others", "--exclude-standard", "-z"]).unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(head.as_deref().unwrap_or("none").as_bytes());
    hasher.update(&status);
    hasher.update(&tracked);
    for raw in untracked.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let relative = String::from_utf8_lossy(raw).replace('\\', "/");
        if relative == ".zest" || relative.starts_with(".zest/") || is_sensitive_path(&relative) {
            continue;
        }
        hasher.update(relative.as_bytes());
        if let Ok(content) = fs::read(root.join(&relative)) {
            hasher.update(&content);
        }
    }
    WorkspaceSnapshot {
        head,
        fingerprint: hasher.finalize().to_hex().to_string(),
        captured_at: now_millis(),
    }
}

fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .hide_console_window()
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn git_bytes(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .hide_console_window()
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

pub fn diff_paths(diff: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut add = |path: &str| {
        if path == "/dev/null" || path == "dev/null" || path == "NUL" {
            return;
        }
        if !path.starts_with("/dev/") && !paths.iter().any(|item| item == path) {
            paths.push(path.to_string());
        }
    };
    for line in diff.lines() {
        if let Some(path) = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("--- a/"))
        {
            add(path);
            continue;
        }
        if let Some(paths_in_header) = line.strip_prefix("diff --git a/") {
            if let Some((from, to)) = paths_in_header.split_once(" b/") {
                add(from);
                add(to);
            }
        }
    }
    paths
}

pub fn validate_diff_paths(root: &Path, diff: &str) -> Result<()> {
    if diff.trim().is_empty() {
        return Err(HarnessError::Other("delegation diff is empty".into()));
    }
    let paths = diff_paths(diff);
    if paths.is_empty() {
        return Err(HarnessError::Other(
            "delegation diff contains no file paths".into(),
        ));
    }
    let root = fs::canonicalize(root)
        .map_err(|error| HarnessError::Other(format!("resolve project root: {error}")))?;
    for path in paths {
        let relative = safe_relative_path(&path, "diff")?;
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        if relative_text == ".zest"
            || relative_text.starts_with(".zest/")
            || is_sensitive_path(&relative_text)
        {
            return Err(HarnessError::Other(format!(
                "delegation diff touches a protected path: {relative_text}"
            )));
        }
        let candidate = root.join(relative);
        if let Some(parent) = candidate.parent() {
            let existing = nearest_existing(parent);
            if !existing.starts_with(&root) {
                return Err(HarnessError::Other(
                    "delegation diff path escapes the project".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Validate both the project boundary and the feature card's declared edit
/// scope. A scope entry may name a file, a directory, or `.` for the project
/// root; path checks are lexical first and symlink-aware for existing parents.
pub fn validate_diff_scope(root: &Path, diff: &str, scope: &[String]) -> Result<()> {
    validate_diff_paths(root, diff)?;
    if scope.is_empty() {
        return Err(HarnessError::Other(
            "delegation feature scope must not be empty".into(),
        ));
    }
    let allowed = scope
        .iter()
        .map(|raw| safe_relative_path(raw, "scope"))
        .collect::<Result<Vec<_>>>()?;
    for path in diff_paths(diff) {
        let relative = safe_relative_path(&path, "diff")?;
        let relative = relative.to_string_lossy().replace('\\', "/");
        let in_scope = allowed.iter().any(|scope| {
            let scope = scope.to_string_lossy().replace('\\', "/");
            scope == "." || relative == scope || relative.starts_with(&format!("{scope}/"))
        });
        if !in_scope {
            return Err(HarnessError::Other(format!(
                "delegation diff path is outside the feature scope: {relative}"
            )));
        }
    }
    Ok(())
}

fn nearest_existing(path: &Path) -> PathBuf {
    let mut cursor = path.to_path_buf();
    while fs::symlink_metadata(&cursor).is_err() {
        if !cursor.pop() {
            break;
        }
    }
    // A dangling symlink is itself an existing filesystem entry, but it has
    // no canonical target. Return an empty path so callers fail closed rather
    // than treating the symlink's lexical location as safely inside root.
    fs::canonicalize(&cursor).unwrap_or_default()
}

/// Apply an accepted diff without ever asking Git to accept partial hunks.
/// The caller should persist the returned job after this function succeeds.
pub fn apply_diff_checked(root: &Path, diff: &str) -> Result<()> {
    apply_worker_diff(root, diff, None).map(|_| ())
}

/// How [`apply_worker_diff`] brought a diff into the checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The diff applied as it is.
    Clean,
    /// The checkout had changed around the worker's edits; a three-way merge
    /// from the worker's base placed the same changes.
    ThreeWay,
}

/// Apply a reviewed worker diff. When it no longer applies as it is and
/// `base` (the commit the worker started from) is known, merge it three
/// ways in temporary worktrees and apply the result only if that merge is
/// clean. Either way Git never leaves a partial apply or conflict markers in
/// the checkout.
pub fn apply_worker_diff(root: &Path, diff: &str, base: Option<&str>) -> Result<ApplyOutcome> {
    validate_diff_paths(root, diff)?;
    let _guard = apply_lock()?;
    let plain = match git_apply_patch(root, diff, true) {
        Ok(()) => {
            git_apply_patch(root, diff, false)?;
            return Ok(ApplyOutcome::Clean);
        }
        Err(error) => error,
    };
    let Some(base) = base else {
        return Err(plain);
    };
    let merged = three_way_patch(root, diff, base).map_err(|error| {
        HarnessError::Other(format!(
            "{plain}; a three-way merge from the worker's base did not apply either: {error}"
        ))
    })?;
    if merged.trim().is_empty() {
        return Err(HarnessError::Other(format!(
            "{plain}; a three-way merge found nothing left to change, so the changes may already be in the checkout"
        )));
    }
    let allowed = diff_paths(diff);
    if let Some(extra) = diff_paths(&merged)
        .into_iter()
        .find(|path| !allowed.contains(path))
    {
        return Err(HarnessError::Other(format!(
            "{plain}; a three-way merge touched {extra}, which the reviewed diff does not"
        )));
    }
    validate_diff_paths(root, &merged)?;
    git_apply_patch(root, &merged, true)?;
    git_apply_patch(root, &merged, false)?;
    Ok(ApplyOutcome::ThreeWay)
}

/// Worktrees created for a three-way merge, removed when dropped.
struct MergeWorktrees<'a> {
    root: &'a Path,
    paths: Vec<PathBuf>,
}

impl Drop for MergeWorktrees<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = Command::new("git")
                .hide_console_window()
                .args(["worktree", "remove", "--force"])
                .arg(path)
                .current_dir(self.root)
                .output();
        }
    }
}

fn git_checked(cwd: &Path, args: &[&std::ffi::OsStr]) -> std::result::Result<String, String> {
    let output = Command::new("git")
        .hide_console_window()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("could not start git: {error}"))?;
    if !output.status.success() {
        return Err(clip_chars(
            String::from_utf8_lossy(&output.stderr).trim(),
            2_000,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The worker's change (base -> base + diff), replayed onto a snapshot of
/// the checkout as it is now, as a patch against the checkout.
fn three_way_patch(root: &Path, diff: &str, base: &str) -> std::result::Result<String, String> {
    use std::ffi::OsStr;
    if !(matches!(base.len(), 40 | 64) && base.bytes().all(|byte| byte.is_ascii_hexdigit())) {
        return Err("the worker's base is not a commit id".into());
    }
    let identity = [
        OsStr::new("-c"),
        OsStr::new("user.name=Zest"),
        OsStr::new("-c"),
        OsStr::new("user.email=zest@localhost"),
        OsStr::new("-c"),
        OsStr::new("commit.gpgSign=false"),
    ];
    // `stash create` records tracked changes as a commit without touching
    // the checkout, the index or any ref.
    let ours = match git_checked(root, &[OsStr::new("stash"), OsStr::new("create")])?.trim() {
        "" => git_checked(root, &[OsStr::new("rev-parse"), OsStr::new("HEAD")])?
            .trim()
            .to_string(),
        stash => stash.to_string(),
    };
    let temp = crate::tools::isolated_workspace::worktree_tempdir()
        .map_err(|error| format!("create merge directory: {error}"))?;
    let theirs_dir = temp.path().join("theirs");
    let ours_dir = temp.path().join("ours");
    let mut worktrees = MergeWorktrees {
        root,
        paths: Vec::new(),
    };
    let add = |dir: &Path, commit: &str| {
        git_checked(
            root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                OsStr::new("--quiet"),
                dir.as_os_str(),
                OsStr::new(commit),
            ],
        )
    };
    add(&theirs_dir, base)?;
    worktrees.paths.push(theirs_dir.clone());
    git_apply_patch(&theirs_dir, diff, false).map_err(|error| error.to_string())?;
    git_checked(&theirs_dir, &[OsStr::new("add"), OsStr::new("-A")])?;
    let mut commit = identity.to_vec();
    commit.extend(
        [
            "commit",
            "--no-verify",
            "--quiet",
            "-m",
            "Zest worker change",
        ]
        .iter()
        .map(OsStr::new),
    );
    git_checked(&theirs_dir, &commit)?;
    let theirs = git_checked(&theirs_dir, &[OsStr::new("rev-parse"), OsStr::new("HEAD")])?
        .trim()
        .to_string();

    add(&ours_dir, &ours)?;
    worktrees.paths.push(ours_dir.clone());
    let mut pick = identity.to_vec();
    pick.extend([
        OsStr::new("cherry-pick"),
        OsStr::new("--no-commit"),
        OsStr::new(&theirs),
    ]);
    git_checked(&ours_dir, &pick).map_err(|error| format!("the changes conflict: {error}"))?;
    let patch = git_checked(
        &ours_dir,
        &[
            OsStr::new("diff"),
            OsStr::new("--cached"),
            OsStr::new("--binary"),
            OsStr::new("--no-ext-diff"),
            OsStr::new("HEAD"),
        ],
    )?;
    drop(worktrees);
    Ok(patch)
}

fn git_apply_patch(root: &Path, diff: &str, check_only: bool) -> Result<()> {
    if check_only {
        let check = Command::new("git")
            .hide_console_window()
            .args(["apply", "--check", "--binary", "--whitespace=nowarn", "-"])
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| HarnessError::Other(format!("start git apply --check: {error}")))?;
        return apply_to_child(check, diff, "check");
    }
    let apply = Command::new("git")
        .hide_console_window()
        .args(["apply", "--binary", "--whitespace=nowarn", "-"])
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| HarnessError::Other(format!("start git apply: {error}")))?;
    apply_to_child(apply, diff, "apply")
}

fn apply_to_child(mut child: std::process::Child, diff: &str, phase: &str) -> Result<()> {
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(diff.as_bytes()).map_err(|error| {
            HarnessError::Other(format!("write git apply {phase} input: {error}"))
        })?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| HarnessError::Other(format!("wait for git apply {phase}: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(HarnessError::Other(format!(
            "git apply {phase} failed{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> crate::fsutil::ScratchDir {
        crate::fsutil::ScratchDir::new(&format!("zest-delegation-{name}-"))
    }

    fn card(_root: &Path) -> FeatureCard {
        FeatureCard {
            version: DELEGATION_FORMAT_VERSION,
            card_id: "card-1".into(),
            title: "Add feature".into(),
            objective: "Implement the feature".into(),
            lane: "core".into(),
            scope: vec!["src".into()],
            context: vec![],
            depends_on: vec![],
            agent: "worker".into(),
            worker_target: None,
            acceptance_checks: vec!["cargo test -p zest-core".into()],
            review_required: true,
            reviewer_target: ReviewerTarget::SameAsWorker,
            created_at: now_millis(),
        }
    }

    fn agent_config() -> BTreeMap<String, ExternalAgentConfig> {
        let mut agents = BTreeMap::new();
        agents.insert(
            "worker".into(),
            ExternalAgentConfig {
                mode: crate::config::ExternalAgentMode::Headless,
                command: "worker".into(),
                args: vec!["{prompt}".into()],
                allow_mcp: false,
                model: None,
                workspace: ExternalWorkspace::Isolated,
                timeout_secs: 10,
                idle_timeout_secs: None,
            },
        );
        agents
    }

    #[test]
    fn feature_card_rejects_escape_and_invalid_worker() {
        let root = scratch("card-validation");
        let mut value = card(&root);
        value.scope = vec!["../outside".into()];
        assert!(value.validate(&root, &agent_config()).is_err());
        value.scope = vec!["src".into()];
        value.agent = "missing".into();
        assert!(value.validate(&root, &agent_config()).is_err());
    }

    #[test]
    fn feature_card_rejects_protected_context_and_does_not_prompt_secret_content() {
        let root = scratch("protected-context");
        fs::write(root.join(".env"), "CUSTOM_AUTH=do-not-share\n").unwrap();
        let mut value = card(&root);
        value.context = vec![".env".into()];
        assert!(value.validate(&root, &agent_config()).is_err());

        let prompt = value.prompt(
            &root,
            &WorkspaceSnapshot {
                head: None,
                fingerprint: "test".into(),
                captured_at: 0,
            },
            "",
            &WorkerLimits::default(),
        );
        assert!(!prompt.contains("do-not-share"));
    }

    /// The worker and reviewer are told their real time limits, and the
    /// reviewer is not asked to run checks Zest has already run.
    #[test]
    fn card_prompts_state_limits_and_who_runs_the_checks() {
        let root = scratch("prompt-limits");
        let value = card(&root);
        let snapshot = WorkspaceSnapshot {
            head: None,
            fingerprint: "test".into(),
            captured_at: 0,
        };
        let limits = WorkerLimits::default();
        let worker = value.prompt(&root, &snapshot, "", &limits);
        assert!(worker.contains(&limits.prompt_note()));
        let review = value.review_prompt(
            &root,
            &snapshot,
            &WorkerResult {
                summary: "done".into(),
                changed_files: Vec::new(),
                checks_attempted: Vec::new(),
                blockers: Vec::new(),
            },
            &[],
            &limits,
        );
        assert!(review.contains(&limits.prompt_note()));
        assert!(review.contains("so do not run them yourself"));
        assert!(!review.contains("run checks"));
        // The reply contract stays the last thing the reviewer reads.
        assert!(review.trim_end().ends_with("the acceptance-check results."));
    }

    #[test]
    fn transitions_are_idempotent_and_reject_skips() {
        let root = scratch("transitions");
        let card = card(&root);
        let now = now_millis();
        let mut job = DelegationJob {
            version: 1,
            job_id: "job-1".into(),
            project_root: root.to_string_lossy().into_owned(),
            parent_thread_id: "thread-1".into(),
            card,
            reviewer_target: ReviewerTarget::SameAsWorker,
            origin: None,
            approved_at: None,
            approval_fingerprint: None,
            resolved_worker_target: None,
            resolved_reviewer_target: None,
            status: DelegationStatus::Planned,
            apply_pending: false,
            worker_attempt_id: None,
            reviewer_attempt_id: None,
            attempt: 0,
            attempts: vec![],
            base_workspace_snapshot: WorkspaceSnapshot {
                head: None,
                fingerprint: "x".into(),
                captured_at: now,
            },
            artifacts: DelegationArtifacts {
                worker_diff: "delegations/job-1/worker.diff".into(),
                worker_result: "delegations/job-1/worker-result.json".into(),
                review_result: "delegations/job-1/review-result.json".into(),
            },
            created_at: now,
            updated_at: now,
            error: None,
            orchestration: OrchestrationState::default(),
            dispatch_receipt: None,
            idempotency_key: None,
            reviewable_diff: None,
            review_only: false,
            worker_base: None,
        };
        assert!(job.transition(DelegationStatus::AwaitingApproval).unwrap());
        assert!(!job.transition(DelegationStatus::AwaitingApproval).unwrap());
        assert!(job.transition(DelegationStatus::WorkerRunning).is_err());
        job.approve().unwrap();
        assert!(job.transition(DelegationStatus::Queued).unwrap());
        assert!(job.transition(DelegationStatus::WorkerRunning).unwrap());
        assert!(job.transition(DelegationStatus::ReviewRunning).unwrap());
        assert!(job.transition(DelegationStatus::ReadyToApply).unwrap());
        assert!(job.transition(DelegationStatus::Accepted).unwrap());
        assert!(job.transition(DelegationStatus::WorkerRunning).is_err());
        assert!(job.transition(DelegationStatus::Cancelled).is_err());
    }

    #[test]
    fn review_requires_every_check_and_blocks_blocking_findings() {
        let checks = vec!["cargo test".into()];
        let raw = r#"{
            "decision":"accepted",
            "summary":"Looks good",
            "findings":[],
            "checks":[{"command":"cargo test","status":"passed","output":"ok"}]
        }"#;
        let report = ReviewReport::parse(raw, &checks).unwrap();
        assert!(report.can_accept(&checks));

        let missing = r#"{"decision":"accepted","summary":"Looks good","findings":[],"checks":[]}"#;
        assert!(ReviewReport::parse(missing, &checks).is_err());

        let malformed = "not json";
        assert!(ReviewReport::parse(malformed, &checks).is_err());

        let prose = r#"
Here is my review of the lima counter.

```json
{"decision":"accepted","summary":"Small app looks correct","findings":[],"checks":[{"command":"cargo test","status":"passed","output":"ok"}]}
```

The JSON is the verdict.
"#;
        let from_prose = ReviewReport::parse(prose, &checks).unwrap();
        assert!(from_prose.can_accept(&checks));

        let trailing = r#"The change is fine.
{"decision":"accepted","summary":"Looks good","findings":[],"checks":[{"command":"cargo test","status":"passed","output":"ok"}]}
Thanks."#;
        assert!(ReviewReport::parse(trailing, &checks)
            .unwrap()
            .can_accept(&checks));

        let aliased = r#"{"decision":"accept","summary":"Looks good"}"#;
        assert!(ReviewReport::parse(aliased, &[]).is_ok());

        let blocking = r#"{
            "decision":"accepted",
            "summary":"Needs one fix",
            "findings":[{"severity":"blocking","path":"src/a.rs","message":"Missing guard"}],
            "checks":[{"command":"cargo test","status":"passed","output":"ok"}]
        }"#;
        assert!(!ReviewReport::parse(blocking, &checks)
            .unwrap()
            .can_accept(&checks));
        let report = ReviewReport {
            decision: ReviewDecision::ChangesRequested,
            summary: "Needs work".into(),
            findings: vec![ReviewFinding {
                severity: ReviewSeverity::Blocking,
                path: "../outside.rs".into(),
                message: "bad path".into(),
            }],
            checks: vec![],
        };
        assert!(validate_review_paths(&scratch("review-paths"), &report).is_err());
    }

    #[test]
    fn verdict_takes_check_results_from_the_coordinator_not_the_reviewer() {
        let required = vec!["cargo test".to_string()];
        let recorded = vec![AcceptanceCheckResult {
            command: "cargo test".into(),
            status: CheckStatus::Passed,
            output: "$ cargo test\nexit 0\n\ntest result: ok".into(),
        }];
        // The reviewer left the checks out entirely: still a usable verdict.
        let report = ReviewReport::parse_verdict(
            r#"{"decision":"accepted","summary":"Looks good","findings":[]}"#,
            recorded.clone(),
        )
        .unwrap();
        assert_eq!(report.checks, recorded);
        assert!(report.can_accept(&required));
        assert_eq!(report.unmet_check(&required), None);

        // A reviewer that paraphrases or misreports a check cannot change it.
        let report = ReviewReport::parse_verdict(
            r#"{"decision":"accepted","summary":"Looks good","checks":[{"command":"cargo test","status":"PASS","output":"trust me"}]}"#,
            recorded,
        )
        .unwrap();
        assert_eq!(
            report.checks[0].output,
            "$ cargo test\nexit 0\n\ntest result: ok"
        );

        // An accepted verdict over a failed check is not applicable, and says why.
        let failed = vec![AcceptanceCheckResult {
            command: "cargo test".into(),
            status: CheckStatus::Failed,
            output: "$ cargo test\nexit 101".into(),
        }];
        let report = ReviewReport::parse_verdict(
            r#"{"decision":"accepted","summary":"Looks good"}"#,
            failed,
        )
        .unwrap();
        assert!(!report.can_accept(&required));
        assert_eq!(
            report.unmet_check(&required).as_deref(),
            Some("acceptance check `cargo test` failed")
        );
    }

    #[test]
    fn review_report_extracts_json_when_code_fences_come_first() {
        let checks = vec!["cargo test".into()];
        let braces = "{\n".repeat(40);
        let lima = format!(
            r#"The lima counter looks correct.

```html
<!DOCTYPE html>
<html><body><script>
{braces}
</script></body></html>
```

```javascript
const state = {{ count: 0 }};
function render() {{
  document.body.textContent = state.count;
}}
```

Here is the JSON verdict:

```json
{{
  "decision": "Accepted",
  "summary": "Small vanilla counter is complete",
  "findings": null,
  "checks": [{{"command":"cargo test","status":"Passed","output":"ok"}}],
}}
```
"#
        );
        let report = ReviewReport::parse(&lima, &checks).unwrap();
        assert!(report.can_accept(&checks));
        assert_eq!(report.decision, ReviewDecision::Accepted);

        let verdict = r#"I accept this change.
{"verdict":"approved","summary":"Looks good","findings":null}"#;
        assert!(ReviewReport::parse(verdict, &[]).is_ok());
    }

    #[test]
    fn only_an_unjudged_saved_diff_can_be_reviewed_again() {
        let root = scratch("review-again");
        let store = DelegationStore::open(&root).unwrap();
        let mut job = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        job.approve().unwrap();
        job.transition(DelegationStatus::Queued).unwrap();
        job.transition(DelegationStatus::WorkerRunning).unwrap();
        job.reviewable_diff = Some(worker_diff_hash("diff-1"));
        job.transition(DelegationStatus::ReviewRunning).unwrap();
        job.transition(DelegationStatus::Blocked).unwrap();

        // Without the flag, a blocked card cannot jump back into the queue.
        assert!(job.transition(DelegationStatus::Queued).is_err());
        // A different diff on disk is not the one that awaits review.
        assert!(job.queue_review_again("diff-2").is_err());
        assert_eq!(job.status, DelegationStatus::Blocked);

        job.queue_review_again("diff-1").unwrap();
        assert_eq!(job.status, DelegationStatus::Queued);
        assert!(job.review_only);
        job.transition(DelegationStatus::ReviewRunning).unwrap();
        job.transition(DelegationStatus::ChangesRequested).unwrap();
        // A verdict closes the door: no reviewer shopping.
        assert_eq!(job.reviewable_diff, None);

        // A queued job without the flag still has to run its worker first.
        let mut fresh = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        fresh.approve().unwrap();
        fresh.transition(DelegationStatus::Queued).unwrap();
        assert!(fresh.transition(DelegationStatus::ReviewRunning).is_err());
    }

    #[test]
    fn changes_requested_creates_a_fresh_worker_attempt() {
        let root = scratch("fresh-attempt");
        let now = now_millis();
        let mut job = DelegationJob {
            version: DELEGATION_FORMAT_VERSION,
            job_id: "job-fresh".into(),
            project_root: root.to_string_lossy().into_owned(),
            parent_thread_id: "thread-1".into(),
            card: card(&root),
            reviewer_target: ReviewerTarget::SameAsWorker,
            origin: None,
            approved_at: None,
            approval_fingerprint: None,
            resolved_worker_target: None,
            resolved_reviewer_target: None,
            status: DelegationStatus::AwaitingApproval,
            apply_pending: false,
            worker_attempt_id: None,
            reviewer_attempt_id: None,
            attempt: 0,
            attempts: vec![],
            base_workspace_snapshot: WorkspaceSnapshot {
                head: None,
                fingerprint: "x".into(),
                captured_at: now,
            },
            artifacts: DelegationArtifacts {
                worker_diff: "delegations/job-fresh/worker.diff".into(),
                worker_result: "delegations/job-fresh/worker-result.json".into(),
                review_result: "delegations/job-fresh/review-result.json".into(),
            },
            created_at: now,
            updated_at: now,
            error: None,
            orchestration: OrchestrationState::default(),
            dispatch_receipt: None,
            idempotency_key: None,
            reviewable_diff: None,
            review_only: false,
            worker_base: None,
        };
        job.approve().unwrap();
        job.transition(DelegationStatus::Queued).unwrap();
        job.transition(DelegationStatus::WorkerRunning).unwrap();
        let first = job.start_attempt(AttemptRole::Worker, "worker").unwrap();
        assert_eq!(job.attempt, 1);
        job.transition(DelegationStatus::ReviewRunning).unwrap();
        job.transition(DelegationStatus::ChangesRequested).unwrap();
        job.transition(DelegationStatus::AwaitingApproval).unwrap();
        job.approve().unwrap();
        job.transition(DelegationStatus::Queued).unwrap();
        job.transition(DelegationStatus::WorkerRunning).unwrap();
        // Attempt IDs are generated for each worker invocation, and a retry
        // starts from a new queued state after the reviewer loop.
        let second = job.start_attempt(AttemptRole::Worker, "worker").unwrap();
        assert_ne!(first, second);
        assert_eq!(job.attempt, 2);
    }

    #[test]
    fn store_round_trips_and_reconciles_active_jobs() {
        let root = scratch("store");
        let store = DelegationStore::open(&root).unwrap();
        let feature = card(&root);
        feature.validate(&root, &agent_config()).unwrap();
        let job = store
            .create("thread-1", feature, capture_workspace_snapshot(&root))
            .unwrap();
        assert_eq!(store.load(&job.job_id).unwrap().unwrap().job_id, job.job_id);
        let mut running = job;
        running.approve().unwrap();
        running.transition(DelegationStatus::Queued).unwrap();
        running.transition(DelegationStatus::WorkerRunning).unwrap();
        store.save(&running).unwrap();
        let reconciled = store.reconcile_after_restart().unwrap();
        assert_eq!(reconciled.len(), 1);
        assert_eq!(
            store.load(&running.job_id).unwrap().unwrap().status,
            DelegationStatus::Blocked
        );
    }

    #[test]
    fn store_create_preserves_distinct_reviewer_target_on_card_and_job() {
        let root = scratch("distinct-reviewer-target");
        let store = DelegationStore::open(&root).unwrap();
        let reviewer = ReviewerTarget::Target(DelegationTarget::Provider {
            provider_id: "anthropic-reviewer".into(),
            model: Some("claude-sonnet".into()),
            effort: Some("high".into()),
        });
        let mut feature = card(&root);
        feature.reviewer_target = reviewer.clone();
        let job = store
            .create(
                "thread-reviewer",
                feature,
                capture_workspace_snapshot(&root),
            )
            .unwrap();

        assert_eq!(job.card.reviewer_target, reviewer);
        assert_eq!(job.reviewer_target, reviewer);
        assert_eq!(
            job.resolved_reviewer_target(),
            DelegationTarget::Provider {
                provider_id: "anthropic-reviewer".into(),
                model: Some("claude-sonnet".into()),
                effort: Some("high".into()),
            }
        );

        // The record must survive a trip through disk, not only memory.
        let loaded = store.load(&job.job_id).unwrap().expect("job reloads");
        assert_eq!(loaded.reviewer_target, reviewer);
        assert_eq!(loaded.card.reviewer_target, reviewer);
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].reviewer_target, reviewer);
    }

    #[test]
    fn reviewer_targets_round_trip_through_json() {
        for reviewer in [
            ReviewerTarget::SameAsWorker,
            ReviewerTarget::Target(DelegationTarget::Provider {
                provider_id: "reviewer".into(),
                model: Some("m".into()),
                effort: None,
            }),
            ReviewerTarget::Target(DelegationTarget::ExternalAgent {
                agent_id: "claude".into(),
            }),
        ] {
            let json = serde_json::to_string(&reviewer).unwrap();
            let back: ReviewerTarget = serde_json::from_str(&json)
                .unwrap_or_else(|error| panic!("{json} did not deserialize: {error}"));
            assert_eq!(back, reviewer, "{json}");
        }
        assert_eq!(
            serde_json::to_value(ReviewerTarget::SameAsWorker).unwrap(),
            serde_json::json!({ "kind": "sameAsWorker" }),
            "records that never chose a reviewer keep their existing shape"
        );
    }

    #[test]
    fn a_legacy_reviewer_target_with_a_duplicate_kind_still_loads() {
        let legacy = r#"{"kind":"target","kind":"provider","providerId":"reviewer","model":"m"}"#;
        let reviewer: ReviewerTarget = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            reviewer,
            ReviewerTarget::Target(DelegationTarget::Provider {
                provider_id: "reviewer".into(),
                model: Some("m".into()),
                effort: None,
            })
        );
        let agent: ReviewerTarget =
            serde_json::from_str(r#"{"kind":"target","kind":"externalAgent","agentId":"claude"}"#)
                .unwrap();
        assert_eq!(
            agent,
            ReviewerTarget::Target(DelegationTarget::ExternalAgent {
                agent_id: "claude".into()
            })
        );
        assert!(serde_json::from_str::<ReviewerTarget>(r#"{"kind":"nonsense"}"#).is_err());
    }

    #[test]
    fn worker_result_fallback_and_diff_paths_are_bounded() {
        let result = WorkerResult::from_external(
            "implemented it",
            "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n",
        )
        .unwrap();
        assert_eq!(result.changed_files, vec![String::from("src/a.rs")]);
        assert_eq!(
            diff_paths("diff --git a/assets/icon.png b/assets/icon.png\nBinary files differ"),
            vec![String::from("assets/icon.png")]
        );
    }

    #[test]
    fn diff_scope_rejects_paths_outside_the_card() {
        let root = scratch("diff-scope");
        fs::create_dir_all(root.join("src")).unwrap();
        let diff = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n";
        validate_diff_scope(&root, diff, &["src".into()]).unwrap();
        let outside = "diff --git a/docs/a.md b/docs/a.md\n--- a/docs/a.md\n+++ b/docs/a.md\n";
        assert!(validate_diff_scope(&root, outside, &["src".into()]).is_err());
    }

    #[test]
    fn serialized_old_job_defaults_optional_error() {
        let value = serde_json::json!({
            "version": 1,
            "jobId": "job-1",
            "projectRoot": ".",
            "parentThreadId": "thread-1",
            "card": serde_json::json!({
                "version": 1, "cardId": "card-1", "title": "x", "objective": "y",
                "lane": "z", "scope": ["src"], "context": [], "dependsOn": [],
                "agent": "worker", "acceptanceChecks": [], "reviewRequired": true, "createdAt": 0
            }),
            "status": "planned",
            "workerAttemptId": null,
            "reviewerAttemptId": null,
            "attempt": 0,
            "attempts": [],
            "baseWorkspaceSnapshot": {"head": null, "fingerprint": "x", "capturedAt": 0},
            "artifacts": {"workerDiff":"a", "workerResult":"b", "reviewResult":"c"},
            "createdAt": 0,
            "updatedAt": 0
        });
        let job: DelegationJob = serde_json::from_value(value).unwrap();
        assert!(job.error.is_none());
    }

    #[test]
    fn provider_targets_round_trip_without_credentials() {
        let target = DelegationTarget::Provider {
            provider_id: "deepseek".into(),
            model: Some("deepseek-chat".into()),
            effort: Some("high".into()),
        };
        let encoded = serde_json::to_string(&target).unwrap();
        assert!(encoded.contains("deepseek"));
        assert!(!encoded.contains("key"));
        assert_eq!(
            serde_json::from_str::<DelegationTarget>(&encoded).unwrap(),
            target
        );
        assert_eq!(target.fingerprint(), target.fingerprint());
    }

    #[test]
    fn provider_target_validation_is_bounded_and_does_not_require_external_config() {
        let root = scratch("provider-validation");
        let mut value = card(&root);
        value.agent.clear();
        value.worker_target = Some(DelegationTarget::Provider {
            provider_id: "deepseek".into(),
            model: Some("deepseek-chat".into()),
            effort: None,
        });
        value.validate(&root, &BTreeMap::new()).unwrap();
        value.objective = "x".repeat(MAX_FEATURE_OBJECTIVE_CHARS + 1);
        assert!(value.validate(&root, &BTreeMap::new()).is_err());
    }

    #[test]
    fn approval_gates_queue_and_retry_clears_approval() {
        let root = scratch("approval-gate");
        let store = DelegationStore::open(&root).unwrap();
        let mut job = store
            .create(
                "thread-approval",
                card(&root),
                capture_workspace_snapshot(&root),
            )
            .unwrap();
        assert!(!job.is_approved());
        assert!(job.transition(DelegationStatus::Queued).is_err());
        job.approve().unwrap();
        assert!(job.is_approved());
        job.transition(DelegationStatus::Queued).unwrap();
        job.transition(DelegationStatus::WorkerRunning).unwrap();
        job.transition(DelegationStatus::Failed).unwrap();
        job.transition(DelegationStatus::AwaitingApproval).unwrap();
        assert!(!job.is_approved());
    }

    #[test]
    fn resolved_approval_invalidates_when_target_metadata_changes() {
        let root = scratch("resolved-approval");
        let store = DelegationStore::open(&root).unwrap();
        let mut job = store
            .create(
                "thread-resolved-approval",
                card(&root),
                capture_workspace_snapshot(&root),
            )
            .unwrap();
        let worker = ResolvedTargetMetadata {
            target: job.worker_target(),
            config_fingerprint: "worker-config-a".into(),
            credential_fingerprint: Some("worker-credential-a".into()),
        };
        let reviewer = worker.clone();
        job.approve_with_resolved_targets(worker.clone(), reviewer.clone())
            .unwrap();
        assert!(job.is_approved());
        assert!(job.is_approved_for(&worker, &reviewer));

        let mut changed_worker = worker;
        changed_worker.config_fingerprint = "worker-config-b".into();
        assert!(!job.is_approved_for(&changed_worker, &reviewer));
    }

    #[test]
    fn cancelled_job_cannot_be_resurrected_by_a_stale_save() {
        let root = scratch("cancelled-save");
        let store = DelegationStore::open(&root).unwrap();
        let original = store
            .create(
                "thread-cancelled-save",
                card(&root),
                capture_workspace_snapshot(&root),
            )
            .unwrap();
        let mut cancelled = original.clone();
        cancelled.transition(DelegationStatus::Cancelled).unwrap();
        store.save(&cancelled).unwrap();

        let error = store.save(&original).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(
            store.load(&original.job_id).unwrap().unwrap().status,
            DelegationStatus::Cancelled
        );
    }

    #[test]
    fn v1_load_migrates_target_defaults_and_interrupts_running_job() {
        let root = scratch("v1-migration");
        let dir = root.join(".zest").join("delegations");
        fs::create_dir_all(&dir).unwrap();
        let legacy = serde_json::json!({
            "version": 1, "jobId": "legacy-job", "projectRoot": root.to_path_buf(),
            "parentThreadId": "thread-legacy",
            "card": {"version": 1, "cardId": "legacy-card", "title": "x", "objective": "y",
                "lane": "z", "scope": ["src"], "context": [], "dependsOn": [],
                "agent": "worker", "acceptanceChecks": [], "reviewRequired": true, "createdAt": 1},
            "status": "worker_running", "workerAttemptId": null, "reviewerAttemptId": null,
            "attempt": 1, "attempts": [],
            "baseWorkspaceSnapshot": {"head": null, "fingerprint": "x", "capturedAt": 1},
            "artifacts": {"workerDiff":"diff", "workerResult":"result", "reviewResult":"review"},
            "createdAt": 1, "updatedAt": 1
        });
        fs::write(
            dir.join("legacy-job.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let job = DelegationStore::open(&root)
            .unwrap()
            .load("legacy-job")
            .unwrap()
            .unwrap();
        assert_eq!(job.version, DELEGATION_FORMAT_VERSION);
        assert_eq!(
            job.card.effective_worker_target(),
            DelegationTarget::ExternalAgent {
                agent_id: "worker".into()
            }
        );
        assert_eq!(job.reviewer_target, ReviewerTarget::SameAsWorker);
        assert_eq!(job.status, DelegationStatus::Blocked);
        assert!(!job.is_approved());
        assert!(job.error.unwrap().contains("explicit approval"));
    }

    #[test]
    fn store_rejects_missing_dependencies() {
        let root = scratch("missing-dependency");
        let store = DelegationStore::open(&root).unwrap();
        let mut feature = card(&root);
        feature.depends_on = vec!["job-does-not-exist".into()];
        assert!(store
            .create("thread-1", feature, capture_workspace_snapshot(&root))
            .is_err());
    }

    #[test]
    fn dependency_blocker_reports_failed_and_cancelled_prerequisites() {
        let root = scratch("dependency-blocker");
        let store = DelegationStore::open(&root).unwrap();
        let first = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        let mut failed = first.clone();
        failed.transition(DelegationStatus::Failed).unwrap();
        store.save(&failed).unwrap();

        let mut dependent_card = card(&root);
        dependent_card.depends_on = vec![first.job_id.clone()];
        let dependent = store
            .create(
                "thread-1",
                dependent_card,
                capture_workspace_snapshot(&root),
            )
            .unwrap();
        let jobs = store.list().unwrap();
        let blocked = dependency_blocker(&dependent, &jobs).unwrap();
        assert!(blocked.contains(&first.job_id));
        assert!(blocked.contains("failed"));

        let mut cancelled = failed;
        cancelled.status = DelegationStatus::Cancelled;
        store.save(&cancelled).unwrap();
        let jobs = store.list().unwrap();
        assert!(dependency_blocker(&dependent, &jobs)
            .unwrap()
            .contains("cancelled"));
    }

    #[test]
    fn a_moved_checkout_gets_a_three_way_apply_or_stays_untouched() {
        let root = scratch("three-way");
        run_git(&root, &["init", "--quiet"]);
        run_git(&root, &["config", "user.name", "Zest Test"]);
        run_git(&root, &["config", "user.email", "zest-test@localhost"]);
        run_git(&root, &["config", "core.autocrlf", "false"]);
        let lines = |edit: &[(usize, &str)]| {
            let mut lines: Vec<String> = (1..=9).map(|n| format!("line {n}")).collect();
            for (index, text) in edit {
                lines[*index] = text.to_string();
            }
            lines.join("\n") + "\n"
        };
        fs::write(root.join("file.txt"), lines(&[])).unwrap();
        run_git(&root, &["add", "file.txt"]);
        run_git(&root, &["commit", "--quiet", "-m", "baseline"]);
        let base = String::from_utf8(run_git_output(&root, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        fs::write(root.join("file.txt"), lines(&[(6, "worker line 7")])).unwrap();
        let diff = String::from_utf8(run_git_output(&root, &["diff", "--binary"]).stdout).unwrap();

        // The user changed line 5 meanwhile: the hunk's context no longer
        // matches, but the edits do not overlap.
        fs::write(root.join("file.txt"), lines(&[(4, "user line 5")])).unwrap();
        assert!(apply_worker_diff(&root, &diff, None).is_err());
        assert_eq!(
            apply_worker_diff(&root, &diff, Some(&base)).unwrap(),
            ApplyOutcome::ThreeWay
        );
        assert_eq!(
            fs::read_to_string(root.join("file.txt")).unwrap(),
            lines(&[(4, "user line 5"), (6, "worker line 7")])
        );

        // Overlapping edits conflict: the checkout is left exactly as it was.
        fs::write(root.join("file.txt"), lines(&[(6, "user line 7")])).unwrap();
        let error = apply_worker_diff(&root, &diff, Some(&base)).unwrap_err();
        assert!(error.to_string().contains("three-way merge"), "{error}");
        assert_eq!(
            fs::read_to_string(root.join("file.txt")).unwrap(),
            lines(&[(6, "user line 7")])
        );
        let worktrees =
            String::from_utf8(run_git_output(&root, &["worktree", "list"]).stdout).unwrap();
        assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
    }

    #[test]
    fn list_skips_and_reports_an_unreadable_job_file() {
        let root = scratch("unreadable-job");
        let store = DelegationStore::open(&root).unwrap();
        let job = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        fs::write(store.dir().join("job-broken.json"), "{ not json").unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].job_id, job.job_id);
        let (jobs, unreadable) = store.list_all().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].job_id, "job-broken");
        assert!(
            unreadable[0].error.contains("corrupt"),
            "{:?}",
            unreadable[0]
        );
    }

    #[test]
    fn apply_checks_are_non_destructive_on_conflict() {
        let root = scratch("safe-apply");
        run_git(&root, &["init", "--quiet"]);
        run_git(&root, &["config", "user.name", "Zest Test"]);
        run_git(&root, &["config", "user.email", "zest-test@localhost"]);
        fs::write(root.join("file.txt"), "before\n").unwrap();
        run_git(&root, &["add", "file.txt"]);
        run_git(&root, &["commit", "--quiet", "-m", "baseline"]);
        fs::write(root.join("file.txt"), "worker\n").unwrap();
        let diff = String::from_utf8(run_git_output(&root, &["diff", "--binary"]).stdout).unwrap();
        fs::write(root.join("file.txt"), "before\n").unwrap();
        apply_diff_checked(&root, &diff).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("file.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "worker\n"
        );

        fs::write(root.join("file.txt"), "conflicting\n").unwrap();
        let before = fs::read_to_string(root.join("file.txt")).unwrap();
        assert!(apply_diff_checked(&root, &diff).is_err());
        assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), before);
    }

    fn run_git(root: &Path, args: &[&str]) {
        let output = run_git_output(root, args);
        assert!(output.status.success(), "git {:?}: {:?}", args, output);
    }

    fn run_git_output(root: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap()
    }

    #[test]
    fn v2_jobs_migrate_to_the_receipt_format() {
        let root = scratch("v2-migrate");
        let dir = root.join(".zest").join("delegations");
        fs::create_dir_all(&dir).unwrap();
        let v2 = serde_json::json!({
            "version": 2,
            "jobId": "v2-job",
            "projectRoot": root.to_string_lossy(),
            "parentThreadId": "thread-1",
            "card": {
                "version": 2,
                "cardId": "card-v2",
                "title": "Legacy card",
                "objective": "Keep state",
                "lane": "test",
                "scope": ["."],
                "context": [],
                "dependsOn": [],
                "agent": "worker",
                "workerTarget": {"kind":"externalAgent","agentId":"worker"},
                "acceptanceChecks": [],
                "reviewRequired": true,
                "reviewerTarget": {"kind":"sameAsWorker"},
                "createdAt": 1
            },
            "reviewerTarget": {"kind":"sameAsWorker"},
            "status": "awaiting_approval",
            "attempt": 0,
            "attempts": [],
            "baseWorkspaceSnapshot": {"head": null, "fingerprint": "x", "capturedAt": 1},
            "artifacts": {
                "workerDiff": "delegations/v2-job/worker.diff",
                "workerResult": "delegations/v2-job/worker-result.json",
                "reviewResult": "delegations/v2-job/review-result.json"
            },
            "createdAt": 1,
            "updatedAt": 1
        });
        fs::write(dir.join("v2-job.json"), serde_json::to_vec(&v2).unwrap()).unwrap();
        let job = DelegationStore::open(&root)
            .unwrap()
            .load("v2-job")
            .unwrap()
            .unwrap();
        assert_eq!(job.version, DELEGATION_FORMAT_VERSION);
        assert_eq!(job.card.version, DELEGATION_FORMAT_VERSION);
        assert!(job.dispatch_receipt.is_none());
        assert!(job.idempotency_key.is_none());
        assert_eq!(job.status, DelegationStatus::AwaitingApproval);
    }

    #[test]
    fn dispatch_receipt_binds_to_the_approved_card_fingerprint() {
        let root = scratch("receipt-fingerprint");
        let store = DelegationStore::open(&root).unwrap();
        let mut job = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        job.grant_dispatch_receipt("delegate_feature");
        assert!(job.has_valid_dispatch_receipt());
        job.card.title = "edited after approval".into();
        assert!(!job.has_valid_dispatch_receipt());
    }

    #[test]
    fn store_finds_jobs_by_idempotency_key() {
        let root = scratch("idempotency-key");
        let store = DelegationStore::open(&root).unwrap();
        let mut job = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        job.idempotency_key = Some("ext-1".into());
        store.update(job.clone()).unwrap();
        let found = store.find_by_idempotency_key("ext-1").unwrap().unwrap();
        assert_eq!(found.job_id, job.job_id);
        assert!(store.find_by_idempotency_key("missing").unwrap().is_none());
    }

    #[test]
    fn require_updated_at_rejects_a_stale_revision() {
        let root = scratch("stale-revision");
        let store = DelegationStore::open(&root).unwrap();
        let job = store
            .create("thread-1", card(&root), capture_workspace_snapshot(&root))
            .unwrap();
        assert!(job.require_updated_at(None).is_ok());
        assert!(job.require_updated_at(Some(job.updated_at)).is_ok());
        assert!(job
            .require_updated_at(Some(job.updated_at.saturating_sub(1)))
            .is_err());
    }
}
