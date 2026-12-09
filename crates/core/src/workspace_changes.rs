//! Git workspace change inspection, plus the few writes the Changes page offers.
//!
//! This module owns the expensive and security-sensitive part of branch review:
//! comparing a thread's starting commit with the current checkout, adding
//! untracked files, redacting likely-secret paths, and producing a bounded
//! patch for the desktop. Callers do not need to know which Git commands or
//! path cases are involved.

use crate::process_job::HideConsoleWindow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::timeout;

use crate::error::{HarnessError, Result};
use crate::tools::sensitive::is_sensitive_path;

/// Maximum patch payload sent to a desktop window in one change snapshot.
/// Large repositories still expose complete file/count metadata and mark the
/// visible patch as truncated.
pub const MAX_DISPLAY_DIFF_BYTES: usize = 2 * 1024 * 1024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const INSPECTION_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
struct InspectionCacheKey {
    root: String,
    base_commit: Option<String>,
    base_branch: Option<String>,
    fingerprint: String,
}

#[derive(Debug, Clone)]
struct CachedInspection {
    key: InspectionCacheKey,
    snapshot: WorkspaceChangeSet,
}

fn inspection_cache() -> &'static Mutex<VecDeque<CachedInspection>> {
    static CACHE: OnceLock<Mutex<VecDeque<CachedInspection>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(INSPECTION_CACHE_CAPACITY)))
}

/// Git revisions are captured from `rev-parse HEAD` and persisted with a
/// thread. Keep accepting abbreviated hashes for older threads, but never pass
/// an option-like value into Git's revision parser.
pub fn is_safe_commit_id(value: &str) -> bool {
    let value = value.trim();
    (4..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Line counts of a checkout's uncommitted and committed changes since a start commit.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GitDiffStats {
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
}

/// Sums `git diff --numstat` output.
pub fn parse_git_numstat(output: &[u8]) -> GitDiffStats {
    let mut stats = GitDiffStats::default();
    for line in String::from_utf8_lossy(output).lines() {
        let mut fields = line.split('\t');
        let additions = fields.next().and_then(|value| value.parse::<u64>().ok());
        let deletions = fields.next().and_then(|value| value.parse::<u64>().ok());
        // Binary diffs report `-` for both counts. They still represent one
        // changed file, but do not have meaningful line statistics.
        if additions.is_some() || deletions.is_some() || line.contains("\t-\t") {
            stats.changed_files = stats.changed_files.saturating_add(1);
        }
        stats.additions = stats.additions.saturating_add(additions.unwrap_or(0));
        stats.deletions = stats.deletions.saturating_add(deletions.unwrap_or(0));
    }
    stats
}

/// Changed lines in `root` since `start_commit` (or against the index when absent),
/// as both desktop frontends show beside the composer. Failures count as no changes.
pub async fn diff_stats(root: &Path, start_commit: Option<&str>) -> GitDiffStats {
    let start_commit = start_commit.map(str::trim);
    let mut command = Command::new("git");
    command.args(["diff", "--numstat"]);
    if let Some(start_commit) = start_commit {
        if !is_safe_commit_id(start_commit) {
            return GitDiffStats::default();
        }
        command.arg(start_commit);
    }
    command.arg("--");
    command
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let output = match timeout(Duration::from_secs(30), command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        _ => return GitDiffStats::default(),
    };
    parse_git_numstat(&output.stdout)
}

/// Hosts pass a numeric pull-request id into `gh`. Reject zero and anything
/// large enough that it is no longer a plausible issue number.
pub fn is_safe_pr_number(number: u64) -> bool {
    (1..=1_000_000).contains(&number)
}

/// Branch and remote-ish refs used as `git diff <ref>...HEAD`. Option-like
/// values and path traversal are rejected so the range cannot become a flag.
pub fn is_safe_git_ref(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 255 || value.starts_with('-') || value.starts_with('.') {
        return false;
    }
    if value.contains("..") || value.contains('\\') || value.contains('\0') {
        return false;
    }
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-' | b'.'))
}

/// Turn a unified diff (from `gh pr diff` or `git diff A...HEAD`) into the
/// same bounded, redacted snapshot the workspace inspector returns.
pub fn snapshot_from_unified_diff(
    repository: impl Into<String>,
    raw: &[u8],
    base_branch: Option<&str>,
    branch: Option<&str>,
) -> WorkspaceChangeSet {
    let redacted = redact_diff(raw);
    let (diff, truncated) = bounded_utf8(&redacted, MAX_DISPLAY_DIFF_BYTES);
    let mut summaries = Vec::new();
    fill_stats_from_diff(&mut summaries, raw);
    for summary in &mut summaries {
        if is_sensitive_path(&summary.path) {
            summary.sensitive = true;
        }
    }
    WorkspaceChangeSet {
        change_id: blake3::hash(raw).to_hex().to_string(),
        repository: repository.into(),
        base_commit: None,
        base_branch: base_branch
            .filter(|value| is_safe_git_ref(value))
            .map(str::to_string),
        branch: branch
            .filter(|value| is_safe_git_ref(value))
            .map(str::to_string),
        additions: summaries.iter().map(|file| file.additions).sum(),
        deletions: summaries.iter().map(|file| file.deletions).sum(),
        changed_files: summaries,
        diff,
        truncated,
        unavailable: false,
    }
}

/// Compare `base_ref...HEAD` the way a pull request compares its merge base.
pub async fn inspect_merge_base(
    root: impl AsRef<Path>,
    base_ref: &str,
) -> Result<WorkspaceChangeSet> {
    let root = root.as_ref();
    if !is_safe_git_ref(base_ref) {
        return Ok(WorkspaceChangeSet::unavailable("invalid_base_ref"));
    }
    let range = format!("{base_ref}...HEAD");
    let output = match run_git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--find-renames",
            "--binary",
            range.as_str(),
            "--",
        ],
    )
    .await
    {
        Ok(output) if output.status.success() || output.status.code() == Some(1) => output,
        _ => return Ok(WorkspaceChangeSet::unavailable("git")),
    };
    let branch = git_branch(root).await;
    Ok(snapshot_from_unified_diff(
        "git",
        &output.stdout,
        Some(base_ref),
        branch.as_deref(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileChangeSummary {
    pub path: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
    pub sensitive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceChangeSet {
    /// Stable identity for the effective checkout state used to suppress
    /// repeated auto-opening of the same review.
    pub change_id: String,
    pub repository: String,
    pub base_commit: Option<String>,
    pub base_branch: Option<String>,
    pub branch: Option<String>,
    pub changed_files: Vec<FileChangeSummary>,
    pub additions: u64,
    pub deletions: u64,
    pub diff: String,
    pub truncated: bool,
    pub unavailable: bool,
}

impl WorkspaceChangeSet {
    pub fn empty(repository: impl Into<String>) -> Self {
        Self {
            change_id: blake3::hash(b"clean").to_hex().to_string(),
            repository: repository.into(),
            base_commit: None,
            base_branch: None,
            branch: None,
            changed_files: Vec::new(),
            additions: 0,
            deletions: 0,
            diff: String::new(),
            truncated: false,
            unavailable: false,
        }
    }

    pub fn unavailable(repository: impl Into<String>) -> Self {
        let mut snapshot = Self::empty(repository);
        snapshot.change_id = blake3::hash(b"unavailable").to_hex().to_string();
        snapshot.unavailable = true;
        snapshot
    }

    pub fn has_changes(&self) -> bool {
        !self.changed_files.is_empty() || !self.diff.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
struct StatusEntry {
    path: String,
    status: String,
    sensitive: bool,
}

/// Capture the cumulative branch/worktree patch for a thread.
pub async fn inspect(
    root: impl AsRef<Path>,
    base_commit: Option<&str>,
    base_branch: Option<&str>,
) -> Result<WorkspaceChangeSet> {
    let root = root.as_ref().to_path_buf();
    let base_commit = match base_commit.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if is_safe_commit_id(value) => Some(value),
        Some(_) => return Ok(WorkspaceChangeSet::unavailable("invalid_base_commit")),
        None => None,
    };
    let probe = match run_git(&root, &["rev-parse", "--is-inside-work-tree"]).await {
        Ok(output) => output,
        Err(_) => return Ok(WorkspaceChangeSet::unavailable("git")),
    };
    if !probe.status.success() || String::from_utf8_lossy(&probe.stdout).trim() != "true" {
        return Ok(WorkspaceChangeSet::unavailable("not_git"));
    }

    let branch = git_branch(&root).await;
    let status = run_git(
        &root,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    )
    .await?;
    if !status.status.success() {
        return Ok(WorkspaceChangeSet::unavailable("git"));
    }
    let entries = parse_status(&status.stdout);
    let head = git_head(&root).await;
    let fingerprint = workspace_fingerprint(&root, &head, &branch, &status.stdout, &entries).await;
    let cache_key = InspectionCacheKey {
        root: root.to_string_lossy().into_owned(),
        base_commit: base_commit.map(str::to_string),
        base_branch: base_branch.map(str::to_string),
        fingerprint,
    };
    if let Some(snapshot) = cached_inspection(&cache_key) {
        return Ok(snapshot);
    }

    let Some(raw_diff) = raw_workspace_diff(&root, base_commit, &entries).await? else {
        return Ok(WorkspaceChangeSet::unavailable("git"));
    };

    let change_id = change_id(&root, base_commit, &status.stdout, &raw_diff).await;
    let redacted = redact_diff(&raw_diff);
    let (diff, truncated) = bounded_utf8(&redacted, MAX_DISPLAY_DIFF_BYTES);
    let mut summaries = summaries_from_status(&entries);
    fill_stats_from_diff(&mut summaries, &raw_diff);

    let snapshot = WorkspaceChangeSet {
        change_id,
        repository: "git".into(),
        base_commit: base_commit.map(str::to_string),
        base_branch: base_branch.map(str::to_string),
        branch,
        additions: summaries.iter().map(|file| file.additions).sum(),
        deletions: summaries.iter().map(|file| file.deletions).sum(),
        changed_files: summaries,
        diff,
        truncated,
        unavailable: false,
    };
    cache_inspection(cache_key, snapshot.clone());
    Ok(snapshot)
}

/// The unredacted patch from `base_commit` (or `HEAD`) to the working tree, with untracked
/// files appended as new-file patches. `None` when Git cannot diff against an explicit base.
async fn raw_workspace_diff(
    root: &Path,
    base_commit: Option<&str>,
    entries: &[StatusEntry],
) -> Result<Option<Vec<u8>>> {
    let tracked_args = diff_args(base_commit);
    let mut raw_diff = match run_git(root, &tracked_args).await {
        Ok(tracked) if tracked.status.success() || tracked.status.code() == Some(1) => {
            tracked.stdout
        }
        // A repository without its first commit has no `HEAD`. Staged changes
        // are still useful review material, so use the index as the fallback.
        Ok(_) | Err(_) if base_commit.is_none() => run_git(root, &diff_cached_args())
            .await
            .map(|output| output.stdout)
            .unwrap_or_default(),
        Ok(_) | Err(_) => return Ok(None),
    };
    for entry in entries.iter().filter(|entry| entry.status == "untracked") {
        if is_sensitive_path(&entry.path) {
            raw_diff.extend_from_slice(
                format!(
                    "diff --git a/{0} b/{0}\n--- /dev/null\n+++ b/{0}\n@@ sensitive file omitted @@\n",
                    entry.path
                )
                .as_bytes(),
            );
            continue;
        }
        let full_path = root.join(&entry.path);
        if let Ok(content) = std::fs::read(&full_path) {
            raw_diff.extend_from_slice(&format_untracked_diff(&entry.path, &content));
        } else {
            let output = run_git(
                root,
                &[
                    "diff",
                    "--no-index",
                    "--binary",
                    "--",
                    "/dev/null",
                    &entry.path,
                ],
            )
            .await?;
            // `git diff --no-index` returns 1 when the files differ, which is the
            // normal result for an untracked file.
            if output.status.success() || output.status.code() == Some(1) {
                raw_diff.extend_from_slice(&output.stdout);
            }
        }
    }
    Ok(Some(raw_diff))
}

/// Takes the hunks named by `hunk_ids` out of `path` in the working tree and leaves the file's
/// other changes in place; returns how many were reverted.
///
/// The ids come from [`crate::diff_review::parse_file_patch`] over the patch on screen, but the
/// patch applied here is read fresh from Git. If the file changed since the review was loaded
/// its hunks have new ids, and the call fails without touching the file rather than guessing.
/// Likely-secret files are refused, as their contents were never shown.
pub async fn revert_hunks(
    root: impl AsRef<Path>,
    base_commit: Option<&str>,
    path: &str,
    hunk_ids: &[String],
) -> Result<usize> {
    let root = root.as_ref();
    let base_commit = base_commit.map(str::trim).filter(|value| !value.is_empty());
    if base_commit.is_some_and(|value| !is_safe_commit_id(value)) {
        return Err(HarnessError::Other("invalid base commit".into()));
    }
    if is_sensitive_path(path) {
        return Err(HarnessError::Other(format!(
            "{path} looks like a secret file, so its changes are not reverted from review."
        )));
    }
    let stale = || {
        HarnessError::Other(format!(
            "{path} changed since this review was loaded. Refresh and review it again."
        ))
    };
    let status = run_git(
        root,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    )
    .await?;
    if !status.status.success() {
        return Err(command_error("git status", &status));
    }
    let entries = parse_status(&status.stdout);
    let raw = raw_workspace_diff(root, base_commit, &entries)
        .await?
        .ok_or_else(|| HarnessError::Other("Git could not diff this checkout.".into()))?;
    let text = String::from_utf8_lossy(&raw);
    let file_patch = split_diff_by_file(&text)
        .into_iter()
        .find(|(file, _)| file == path)
        .map(|(_, patch)| patch)
        .ok_or_else(stale)?;
    if file_patch.contains(char::REPLACEMENT_CHARACTER) {
        return Err(HarnessError::Other(format!(
            "{path} is not UTF-8 text, so its hunks are not reverted from review."
        )));
    }
    let file = crate::diff_review::parse_file_patch(path, &file_patch);
    let patch = crate::diff_review::revert_patch(&file, hunk_ids).ok_or_else(stale)?;
    let full_path = root.join(path);
    let endings = std::fs::read(&full_path)
        .ok()
        .and_then(|bytes| LineEndings::of(&bytes));
    let output = run_git_with_input(
        root,
        &["apply", "-R", "--whitespace=nowarn", "-"],
        patch.as_bytes(),
    )
    .await?;
    if !output.status.success() {
        return Err(command_error("git apply", &output));
    }
    // `git apply` writes the whole file through checkout conversion, so with
    // `core.autocrlf` an LF file comes back CRLF. Keep the file's own style.
    if let (Some(endings), Ok(bytes)) = (endings, std::fs::read(&full_path)) {
        if let Some(restored) = endings.restore(&bytes) {
            std::fs::write(&full_path, restored).map_err(|error| {
                HarnessError::Other(format!("could not restore line endings in {path}: {error}"))
            })?;
        }
    }
    Ok(hunk_ids.len())
}

/// A file's line-ending style when it uses only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEndings {
    Lf,
    Crlf,
}

impl LineEndings {
    fn of(bytes: &[u8]) -> Option<Self> {
        let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
        let crlf = bytes.windows(2).filter(|pair| pair == b"\r\n").count();
        match (newlines, crlf) {
            (0, _) => None,
            (_, 0) => Some(Self::Lf),
            (n, c) if n == c => Some(Self::Crlf),
            _ => None,
        }
    }

    /// `bytes` rewritten in this style, or `None` when they already are.
    fn restore(self, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(bytes.len());
        for (index, byte) in bytes.iter().enumerate() {
            match (self, *byte) {
                (Self::Lf, b'\r') if bytes.get(index + 1) == Some(&b'\n') => {}
                (Self::Crlf, b'\n') if index == 0 || bytes[index - 1] != b'\r' => {
                    out.extend_from_slice(b"\r\n")
                }
                _ => out.push(*byte),
            }
        }
        (out != bytes).then_some(out)
    }
}

fn cached_inspection(key: &InspectionCacheKey) -> Option<WorkspaceChangeSet> {
    let mut cache = inspection_cache().lock().ok()?;
    let index = cache.iter().position(|entry| &entry.key == key)?;
    let entry = cache.remove(index)?;
    let snapshot = entry.snapshot.clone();
    cache.push_front(entry);
    Some(snapshot)
}

fn cache_inspection(key: InspectionCacheKey, snapshot: WorkspaceChangeSet) {
    let Ok(mut cache) = inspection_cache().lock() else {
        return;
    };
    cache.retain(|entry| entry.key != key);
    cache.push_front(CachedInspection { key, snapshot });
    cache.truncate(INSPECTION_CACHE_CAPACITY);
}

async fn git_head(root: &Path) -> Option<String> {
    let output = run_git(root, &["rev-parse", "HEAD"]).await.ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!head.is_empty()).then_some(head)
}

async fn workspace_fingerprint(
    root: &Path,
    head: &Option<String>,
    branch: &Option<String>,
    status: &[u8],
    entries: &[StatusEntry],
) -> String {
    let index_fingerprint = git_index_fingerprint(root, entries).await;
    let root_string = root.to_string_lossy().into_owned();
    let worktree_root = root.to_path_buf();
    let paths = entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>();
    let worktree_fingerprint =
        tokio::task::spawn_blocking(move || worktree_content_fingerprint(&worktree_root, &paths))
            .await
            .unwrap_or_else(|_| "worktree-fingerprint-unavailable".to_string());

    let mut hasher = blake3::Hasher::new();
    hasher.update(root_string.as_bytes());
    hasher.update(head.as_deref().unwrap_or_default().as_bytes());
    hasher.update(branch.as_deref().unwrap_or_default().as_bytes());
    hasher.update(status);
    hasher.update(index_fingerprint.as_bytes());
    hasher.update(worktree_fingerprint.as_bytes());

    hasher.finalize().to_hex().to_string()
}

async fn git_index_fingerprint(root: &Path, entries: &[StatusEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }

    let mut args = vec!["--literal-pathspecs", "ls-files", "--stage", "-z", "--"];
    args.extend(entries.iter().map(|entry| entry.path.as_str()));
    match run_git(root, &args).await {
        Ok(output) if output.status.success() => blake3::hash(&output.stdout).to_hex().to_string(),
        Ok(output) => format!("index-command-failed:{}", output.status),
        Err(_) => "index-command-unavailable".to_string(),
    }
}

fn worktree_content_fingerprint(root: &Path, paths: &[String]) -> String {
    let mut hasher = blake3::Hasher::new();

    // Git status is the cheap primary probe, but metadata alone can remain
    // unchanged when a file is rewritten with the same size and timestamp.
    // Hash the current worktree content for every reported path so a cache hit
    // can never return a stale diff for that class of edit.
    for path in paths {
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        match std::fs::symlink_metadata(root.join(path)) {
            Ok(metadata) => {
                hasher.update(b"present");
                hasher.update(&metadata.len().to_le_bytes());
                hasher.update(&[metadata.is_file() as u8, metadata.is_dir() as u8]);
                hasher.update(&[metadata.permissions().readonly() as u8]);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    hasher.update(&metadata.permissions().mode().to_le_bytes());
                }

                if metadata.file_type().is_symlink() {
                    match std::fs::read_link(root.join(path)) {
                        Ok(target) => {
                            hasher.update(b"symlink-target");
                            hasher.update(target.to_string_lossy().as_bytes());
                        }
                        Err(_) => {
                            hasher.update(b"symlink-target-unavailable");
                        }
                    }
                } else if metadata.is_file() {
                    match hash_file(root.join(path)) {
                        Ok(content_hash) => {
                            hasher.update(b"content");
                            hasher.update(content_hash.as_bytes());
                        }
                        Err(_) => {
                            hasher.update(b"content-unavailable");
                        }
                    }
                }
            }
            Err(_) => {
                hasher.update(b"missing");
            }
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn hash_file(path: impl AsRef<Path>) -> std::io::Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn diff_args(base_commit: Option<&str>) -> Vec<&str> {
    let mut args = vec!["diff", "--no-ext-diff", "--find-renames", "--binary"];
    if let Some(base_commit) = base_commit.filter(|value| !value.trim().is_empty()) {
        args.push(base_commit);
    } else {
        // Comparing against HEAD includes both staged and unstaged tracked
        // changes. Untracked paths are appended separately below.
        args.push("HEAD");
    }
    args.extend(["--"]);
    args
}

fn diff_cached_args() -> Vec<&'static str> {
    vec![
        "diff",
        "--no-ext-diff",
        "--find-renames",
        "--binary",
        "--cached",
        "--",
    ]
}

/// Split a unified diff into `(file_path, file_patch)` pairs in patch order.
pub fn split_diff_by_file(unified_diff: &str) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = Vec::new();
    for line in unified_diff.split_inclusive('\n') {
        if let Some(path) = diff_path(line.trim_end_matches(['\r', '\n'])) {
            files.push((path, String::from(line)));
        } else if let Some((_, patch)) = files.last_mut() {
            patch.push_str(line);
        }
    }
    files
}

pub(crate) async fn run_cmd_with_timeout(
    program: &str,
    root: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<std::process::Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    timeout(limit, command.output())
        .await
        .map_err(|_| HarnessError::Other(format!("{program} command timed out")))?
        .map_err(|error| HarnessError::Other(format!("could not run {program}: {error}")))
}

pub(crate) fn command_error(program: &str, output: &std::process::Output) -> HarnessError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exited with status {}", output.status)
    };
    HarnessError::Other(format!("{program} failed: {detail}"))
}

/// Stage all tracked/untracked changes in `root` and create a Git commit with `message`.
/// Likely secret files (`.env`, keys) are left unstaged and named in the summary.
pub async fn stage_all_and_commit(root: impl AsRef<Path>, message: &str) -> Result<String> {
    let (summary, skipped) = commit_all_but_secrets(root.as_ref(), message).await?;
    Ok(if skipped.is_empty() {
        summary
    } else {
        format!("{summary} Left out likely secrets: {}.", skipped.join(", "))
    })
}

/// Stages everything except likely secret files, which are listed in the result,
/// and commits. Fails when nothing is left to commit.
pub(crate) async fn commit_all_but_secrets(
    root: &Path,
    message: &str,
) -> Result<(String, Vec<String>)> {
    let message = message.trim();
    if message.is_empty() {
        return Err(HarnessError::Other("commit message cannot be empty".into()));
    }
    let add = run_cmd_with_timeout("git", root, &["add", "-A"], GIT_COMMAND_TIMEOUT).await?;
    if !add.status.success() {
        return Err(command_error("git add", &add));
    }
    let skipped = unstage_secrets(root).await?;
    let staged = run_cmd_with_timeout(
        "git",
        root,
        &["diff", "--cached", "--quiet"],
        GIT_COMMAND_TIMEOUT,
    )
    .await?;
    if staged.status.success() {
        return Err(HarnessError::Other(if skipped.is_empty() {
            "nothing to commit".into()
        } else {
            format!(
                "nothing to commit besides likely secrets: {}",
                skipped.join(", ")
            )
        }));
    }
    let commit =
        run_cmd_with_timeout("git", root, &["commit", "-m", message], GIT_COMMAND_TIMEOUT).await?;
    if !commit.status.success() {
        return Err(command_error("git commit", &commit));
    }
    let summary = String::from_utf8_lossy(&commit.stdout)
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("Committed changes.")
        .to_string();
    Ok((summary, skipped))
}

/// Takes likely secret files back out of the index. A one-click commit must not
/// publish a `.env` the repository forgot to ignore.
async fn unstage_secrets(root: &Path) -> Result<Vec<String>> {
    let names = run_cmd_with_timeout(
        "git",
        root,
        &["diff", "--cached", "--name-only", "-z"],
        GIT_COMMAND_TIMEOUT,
    )
    .await?;
    if !names.status.success() {
        return Err(command_error("git diff --cached", &names));
    }
    let secrets: Vec<String> = names
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .filter(|name| is_sensitive_path(name))
        .collect();
    for path in &secrets {
        let reset = run_cmd_with_timeout(
            "git",
            root,
            &["reset", "-q", "--", path],
            GIT_COMMAND_TIMEOUT,
        )
        .await?;
        if !reset.status.success() {
            return Err(command_error("git reset", &reset));
        }
    }
    Ok(secrets)
}

/// Push the current checked-out branch in `root`, setting upstream on `origin` if unset.
pub async fn push_current_branch(root: impl AsRef<Path>) -> Result<String> {
    let root = root.as_ref();
    let branch_out = run_cmd_with_timeout(
        "git",
        root,
        &["symbolic-ref", "--short", "-q", "HEAD"],
        GIT_COMMAND_TIMEOUT,
    )
    .await?;
    if !branch_out.status.success() {
        return Err(HarnessError::Other(
            "cannot push from detached HEAD; check out a branch first".into(),
        ));
    }
    let branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_string();
    if !is_safe_git_ref(&branch) {
        return Err(HarnessError::Other(format!(
            "refusing to push unsafe branch name `{branch}`"
        )));
    }
    let upstream = run_cmd_with_timeout(
        "git",
        root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        GIT_COMMAND_TIMEOUT,
    )
    .await?;
    let push_timeout = Duration::from_secs(60);
    let output = if upstream.status.success() {
        run_cmd_with_timeout("git", root, &["push"], push_timeout).await?
    } else {
        run_cmd_with_timeout(
            "git",
            root,
            &["push", "-u", "origin", branch.as_str()],
            push_timeout,
        )
        .await?
    };
    if !output.status.success() {
        return Err(command_error("git push", &output));
    }
    Ok(format!("Pushed `{branch}`."))
}

/// Create a GitHub pull request for the current branch using the `gh` CLI.
pub async fn create_pull_request(
    root: impl AsRef<Path>,
    title: &str,
    body: &str,
) -> Result<String> {
    let root = root.as_ref();
    let title = title.trim();
    let body = body.trim();
    let mut args: Vec<&str> = vec!["pr", "create"];
    if title.is_empty() {
        args.push("--fill");
    } else {
        args.push("--title");
        args.push(title);
        args.push("--body");
        args.push(body);
    }
    let output = run_cmd_with_timeout("gh", root, &args, Duration::from_secs(60)).await?;
    if !output.status.success() {
        return Err(command_error("gh pr create", &output));
    }
    let url = String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("Pull request created.")
        .to_string();
    Ok(url)
}

async fn run_git(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut command = Command::new("git");
    command.hide_console_window();
    command.args(args).current_dir(root).kill_on_drop(true);
    timeout(GIT_COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| HarnessError::Other("git command timed out".into()))?
        .map_err(|error| HarnessError::Other(format!("could not run git: {error}")))
}

/// Runs Git with `input` on its standard input, for commands that read a patch from `-`.
async fn run_git_with_input(
    root: &Path,
    args: &[&str],
    input: &[u8],
) -> Result<std::process::Output> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let run = async {
        let mut child = Command::new("git")
            .hide_console_window()
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // `git apply` reads the whole patch before writing anything, so writing it all first
        // cannot fill an output pipe and stall.
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(input).await?;
        drop(stdin);
        child.wait_with_output().await
    };
    timeout(GIT_COMMAND_TIMEOUT, run)
        .await
        .map_err(|_| HarnessError::Other("git command timed out".into()))?
        .map_err(|error| HarnessError::Other(format!("could not run git: {error}")))
}

fn format_untracked_diff(path: &str, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "diff --git a/{0} b/{0}\nnew file mode 100644\n--- /dev/null\n+++ b/{0}\n",
            path
        )
        .as_bytes(),
    );

    let check_len = content.len().min(8000);
    let is_binary = content[..check_len].contains(&0);

    if is_binary {
        out.extend_from_slice(
            format!("Binary files /dev/null and b/{0} differ\n", path).as_bytes(),
        );
        return out;
    }

    let text = String::from_utf8_lossy(content);
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return out;
    }

    out.extend_from_slice(format!("@@ -0,0 +1,{} @@\n", lines.len()).as_bytes());
    for line in lines {
        out.push(b'+');
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    if !content.is_empty() && !content.ends_with(b"\n") {
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
    out
}

fn read_git_branch_fast(root: &Path) -> Option<String> {
    let git_path = root.join(".git");
    let head = if git_path.is_file() {
        let content = std::fs::read_to_string(&git_path).ok()?;
        let line = content.lines().next()?.trim();
        let dir = line.strip_prefix("gitdir:")?.trim();
        let resolved = if Path::new(dir).is_absolute() {
            PathBuf::from(dir)
        } else {
            root.join(dir)
        };
        resolved.join("HEAD")
    } else {
        git_path.join("HEAD")
    };
    let contents = std::fs::read_to_string(head).ok()?;
    let line = contents.lines().next()?.trim();
    if let Some(branch) = line.strip_prefix("ref: refs/heads/") {
        return Some(branch.to_string());
    }
    if line.len() >= 7 && line.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(line[..7].to_string());
    }
    None
}

async fn git_branch(root: &Path) -> Option<String> {
    if let Some(branch) = read_git_branch_fast(root) {
        return Some(branch);
    }
    let output = run_git(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()?;
    if output.status.success() {
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !branch.is_empty() {
            return Some(branch);
        }
    }
    let output = run_git(root, &["rev-parse", "--short", "HEAD"])
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn parse_status(raw: &[u8]) -> Vec<StatusEntry> {
    let mut fields = raw.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let Some(field) = fields.next() {
        if field.len() < 3 {
            continue;
        }
        let text = String::from_utf8_lossy(field);
        let code = &text[..2];
        let path = text[3..].to_string();
        // Porcelain -z emits `XY <destination>\0<source>\0` for renames and
        // copies. The destination is already in this field, so step over the
        // trailing source rather than reading it as another entry.
        if code.contains('R') || code.contains('C') {
            let _ = fields.next();
        }
        let status = if code == "??" {
            "untracked".to_string()
        } else if code.contains('D') {
            "deleted".to_string()
        } else if code.contains('R') {
            "renamed".to_string()
        } else if code.contains('A') {
            "added".to_string()
        } else {
            "modified".to_string()
        };
        entries.push(StatusEntry {
            sensitive: is_sensitive_path(&path),
            path,
            status,
        });
    }
    entries
}

fn summaries_from_status(entries: &[StatusEntry]) -> Vec<FileChangeSummary> {
    entries
        .iter()
        .map(|entry| FileChangeSummary {
            path: entry.path.clone(),
            status: entry.status.clone(),
            additions: 0,
            deletions: 0,
            binary: false,
            sensitive: entry.sensitive,
        })
        .collect()
}

fn fill_stats_from_diff(summaries: &mut Vec<FileChangeSummary>, raw: &[u8]) {
    let text = String::from_utf8_lossy(raw);
    // `git status` already classified everything it could see, including the
    // untracked/staged distinction the patch headers cannot express. Only
    // entries discovered from the patch itself need a status derived here.
    let classified_by_status = summaries.len();
    let mut current: Option<usize> = None;
    for line in text.lines() {
        if let Some(path) = diff_path(line) {
            current = summaries.iter().position(|file| file.path == path);
            if current.is_none() {
                summaries.push(FileChangeSummary {
                    sensitive: is_sensitive_path(&path),
                    path,
                    status: "modified".into(),
                    additions: 0,
                    deletions: 0,
                    binary: false,
                });
                current = Some(summaries.len() - 1);
            }
        }
        let Some(index) = current else { continue };
        if index >= classified_by_status {
            if line.starts_with("new file mode ") || line.starts_with("--- /dev/null") {
                summaries[index].status = "added".into();
            } else if line.starts_with("deleted file mode ") || line.starts_with("+++ /dev/null") {
                summaries[index].status = "deleted".into();
            } else if line.starts_with("rename from ") || line.starts_with("rename to ") {
                summaries[index].status = "renamed".into();
            } else if line.starts_with("copy from ") || line.starts_with("copy to ") {
                summaries[index].status = "copied".into();
            }
        }
        if line.starts_with("Binary files") || line.starts_with("GIT binary patch") {
            summaries[index].binary = true;
        } else if line.starts_with('+') && !line.starts_with("+++") {
            summaries[index].additions = summaries[index].additions.saturating_add(1);
        } else if line.starts_with('-') && !line.starts_with("---") {
            summaries[index].deletions = summaries[index].deletions.saturating_add(1);
        }
    }
}

/// Read the reviewed path out of a `diff --git` header.
///
/// Git quotes a side of the header whenever the path holds non-ASCII bytes or
/// characters that need escaping, and it quotes each side independently. A
/// parser that only understands the bare form silently fails to recognise
/// those files, which matters because [`redact_diff`] keys secret suppression
/// off this function.
fn diff_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    let (left, right) = split_diff_header(rest)?;
    let left = left.strip_prefix("a/").unwrap_or(&left).to_string();
    let right = right.strip_prefix("b/").unwrap_or(&right).to_string();
    Some(if !right.is_empty() { right } else { left })
}

/// Split the two `a/` and `b/` sides of a header, decoding either side when
/// Git wrote it as a quoted C string.
fn split_diff_header(rest: &str) -> Option<(String, String)> {
    if let Some(quoted) = rest.strip_prefix('"') {
        let (left, remainder) = unquote_git_path(quoted)?;
        let remainder = remainder.strip_prefix(' ')?;
        let right = match remainder.strip_prefix('"') {
            Some(quoted) => unquote_git_path(quoted)?.0,
            None => remainder.to_string(),
        };
        return Some((left, right));
    }
    // An unquoted left side with a quoted right side happens on renames into a
    // non-ASCII name.
    if let Some(index) = rest.find(" \"") {
        let right = unquote_git_path(&rest[index + 2..])?.0;
        return Some((rest[..index].to_string(), right));
    }
    // Both sides bare. A path containing a space stays ambiguous in this form;
    // Git leaves that ambiguity in the header itself.
    let (left, right) = rest.split_once(" b/")?;
    Some((left.to_string(), format!("b/{right}")))
}

/// Decode one Git-quoted path, returning it alongside the rest of the line.
/// Git writes these as C string literals, escaping each non-ASCII *byte* in
/// octal, so decode to bytes first and interpret as UTF-8 afterwards.
fn unquote_git_path(input: &str) -> Option<(String, &str)> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            // Only ever stopping on an ASCII byte keeps this slice on a
            // character boundary.
            b'"' => {
                return Some((
                    String::from_utf8_lossy(&decoded).into_owned(),
                    &input[index + 1..],
                ))
            }
            b'\\' => {
                let escape = *bytes.get(index + 1)?;
                index += 2;
                match escape {
                    b'a' => decoded.push(0x07),
                    b'b' => decoded.push(0x08),
                    b'f' => decoded.push(0x0c),
                    b'n' => decoded.push(b'\n'),
                    b'r' => decoded.push(b'\r'),
                    b't' => decoded.push(b'\t'),
                    b'v' => decoded.push(0x0b),
                    b'0'..=b'7' => {
                        let mut value = u32::from(escape - b'0');
                        for _ in 0..2 {
                            let digit = bytes
                                .get(index)
                                .copied()
                                .filter(|byte| matches!(byte, b'0'..=b'7'))?;
                            value = value * 8 + u32::from(digit - b'0');
                            index += 1;
                        }
                        decoded.push(u8::try_from(value).ok()?);
                    }
                    other => decoded.push(other),
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    None
}

fn redact_diff(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut output = String::new();
    let mut omitted_sensitive_body = false;
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            output.push_str(line);
            output.push('\n');
            // A header this parser cannot read is treated as sensitive. Losing
            // a body is recoverable; printing one that was never checked
            // against the secret list is not.
            omitted_sensitive_body = diff_path(line).is_none_or(|path| is_sensitive_path(&path));
            if omitted_sensitive_body {
                output.push_str("@@ sensitive file omitted @@\n");
            }
            continue;
        }
        if omitted_sensitive_body {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

/// Head-only clip whose notice sits *outside* the limit, deliberately.
///
/// The flag, not the text, is what this caller acts on, and the notice is a UI
/// affordance rather than a wire cost — so unlike
/// [`crate::bounded::ends_within`] the budget bounds the diff and the notice is
/// added after it. Pinned by `bounded_utf8_marks_truncation`.
fn bounded_utf8(raw: &str, limit: usize) -> (String, bool) {
    if raw.len() <= limit {
        return (raw.to_string(), false);
    }
    let end = crate::bounded::floor_boundary(raw, limit);
    let mut value = raw[..end].to_string();
    value.push_str("\n\n[Diff truncated; file and line counts remain complete.]\n");
    (value, true)
}

async fn change_id(
    root: &Path,
    base_commit: Option<&str>,
    status: &[u8],
    raw_diff: &[u8],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(root.to_string_lossy().as_bytes());
    hasher.update(base_commit.unwrap_or_default().as_bytes());
    hasher.update(status);
    hasher.update(raw_diff);
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_counts_lines_and_binary_files() {
        let stats = super::parse_git_numstat(
            b"3	1	src/lib.rs
-	-	assets/logo.png
10	0	README.md
",
        );
        assert_eq!(
            (stats.additions, stats.deletions, stats.changed_files),
            (13, 1, 3)
        );
        assert_eq!(
            super::parse_git_numstat(b""),
            super::GitDiffStats::default()
        );
    }

    /// Git emits `XY <destination>\0<source>\0`, destination first. Reading
    /// the second field instead reports the pre-rename path and then lets the
    /// patch pass append the real one as a phantom second entry.
    #[test]
    fn status_parser_handles_untracked_and_renamed_entries() {
        let raw = b"?? new.txt\0R  new-name.txt\0old.txt\0";
        let entries = parse_status(raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].status, "untracked");
        assert_eq!(entries[1].path, "new-name.txt");
        assert_eq!(entries[1].status, "renamed");
    }

    #[test]
    fn a_rename_stays_one_entry_after_patch_stats_are_filled() {
        let mut summaries = summaries_from_status(&parse_status(b"R  new-name.txt\0old.txt\0"));
        fill_stats_from_diff(
            &mut summaries,
            concat!(
                "diff --git a/old.txt b/new-name.txt\n",
                "similarity index 90%\n",
                "rename from old.txt\n",
                "rename to new-name.txt\n",
                "@@ -1 +1 @@\n",
                "-before\n",
                "+after\n",
            )
            .as_bytes(),
        );

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].path, "new-name.txt");
        assert_eq!(summaries[0].status, "renamed");
        assert_eq!((summaries[0].additions, summaries[0].deletions), (1, 1));
    }

    #[test]
    fn untracked_files_keep_their_status_through_the_patch_pass() {
        let mut summaries = summaries_from_status(&parse_status(b"?? new.txt\0"));
        // The untracked body is synthesised with `git diff --no-index`, whose
        // header claims a new file.
        fill_stats_from_diff(
            &mut summaries,
            concat!(
                "diff --git a/new.txt b/new.txt\n",
                "new file mode 100644\n",
                "--- /dev/null\n",
                "+++ b/new.txt\n",
                "+plain\n",
            )
            .as_bytes(),
        );

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].status, "untracked");
        assert_eq!(summaries[0].additions, 1);
    }

    #[test]
    fn quoted_headers_resolve_to_the_real_path() {
        assert_eq!(
            diff_path("diff --git \"a/config/.env.caf\\303\\251\" \"b/config/.env.caf\\303\\251\"")
                .as_deref(),
            Some("config/.env.café")
        );
        assert_eq!(
            diff_path("diff --git a/plain.txt \"b/caf\\303\\251.txt\"").as_deref(),
            Some("café.txt")
        );
        assert_eq!(
            diff_path("diff --git \"a/tab\\there\" \"b/tab\\there\"").as_deref(),
            Some("tab\there")
        );
        assert_eq!(
            diff_path("diff --git a/src/lib.rs b/src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
    }

    /// Git quotes any path holding non-ASCII bytes, so a secret file with an
    /// accented name reaches the redactor in a form the bare parser missed.
    #[test]
    fn sensitive_files_with_quoted_paths_are_still_redacted() {
        let diff = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "diff --git \"a/config/.env.caf\\303\\251\" \"b/config/.env.caf\\303\\251\"\n",
            "@@ -1 +1 @@\n",
            "-API_KEY=supersecret123\n",
            "+API_KEY=rotated_secret_999\n",
        );
        let redacted = redact_diff(diff.as_bytes());
        assert!(!redacted.contains("supersecret123"));
        assert!(!redacted.contains("rotated_secret_999"));
        assert!(redacted.contains("sensitive file omitted"));
        assert!(redacted.contains("+new"));
    }

    /// An unreadable header must suppress the body rather than inherit the
    /// previous section's verdict.
    #[test]
    fn unparseable_headers_are_treated_as_sensitive() {
        let diff = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "@@ -1 +1 @@\n",
            "+safe\n",
            "diff --git nonsense\n",
            "+MAYBE_A_SECRET=1\n",
        );
        let redacted = redact_diff(diff.as_bytes());
        assert!(!redacted.contains("MAYBE_A_SECRET"));
        assert!(redacted.contains("+safe"));
    }

    #[test]
    fn sensitive_sections_are_replaced_without_leaking_body() {
        let diff = "diff --git a/.env b/.env\n+++ b/.env\n@@ -1 +1 @@\n-SECRET\n+NEW_SECRET\ndiff --git a/src/lib.rs b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let redacted = redact_diff(diff.as_bytes());
        assert!(redacted.contains("sensitive file omitted"));
        assert!(!redacted.contains("SECRET"));
        assert!(redacted.contains("src/lib.rs"));
    }

    #[test]
    fn bounded_diff_marks_truncation() {
        let (value, truncated) = bounded_utf8("abcdef", 3);
        assert!(truncated);
        assert!(value.starts_with("abc"));
        assert!(value.contains("Diff truncated"));
    }

    #[test]
    fn worktree_fingerprint_changes_when_same_sized_file_content_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("same-size.txt");
        std::fs::write(&path, b"aaaa").unwrap();

        let first = worktree_content_fingerprint(directory.path(), &["same-size.txt".to_string()]);
        std::fs::write(&path, b"bbbb").unwrap();
        let second = worktree_content_fingerprint(directory.path(), &["same-size.txt".to_string()]);

        assert_ne!(first, second);
    }

    /// Opt-in workload measurement; all files live in a disposable repository.
    #[tokio::test]
    #[ignore = "creates 100 MiB fixtures and measures repeated Git inspection"]
    async fn benchmark_repeated_inspection() {
        use std::io::{Seek, SeekFrom, Write};
        use std::time::Instant;

        for mib in [0, 10, 100] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let git = |args: &[&str]| {
                assert!(std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .output()
                    .unwrap()
                    .status
                    .success());
            };
            git(&["init", "--quiet"]);
            std::fs::write(root.join("source.txt"), b"initial\n").unwrap();
            git(&["add", "--", "source.txt"]);
            git(&[
                "-c",
                "user.name=Zest Benchmark",
                "-c",
                "user.email=benchmark@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ]);
            // Binary content bounds diff construction while still measuring full hashing.
            if mib > 0 {
                let mut file = std::fs::File::create(root.join("untracked.bin")).unwrap();
                let block = vec![0_u8; 1024 * 1024];
                for _ in 0..mib {
                    file.write_all(&block).unwrap();
                }
            }
            let cold = Instant::now();
            inspect(root, None, None).await.unwrap();
            println!(
                "inspection mib={mib} cold_ms={:.3}",
                cold.elapsed().as_secs_f64() * 1000.0
            );
            for iteration in 0..5 {
                let start = Instant::now();
                inspect(root, None, None).await.unwrap();
                let unchanged = start.elapsed().as_secs_f64() * 1000.0;
                if mib > 0 {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(root.join("untracked.bin"))
                        .unwrap();
                    file.seek(SeekFrom::Start(1024)).unwrap();
                    file.write_all(&[iteration + 1]).unwrap();
                } else {
                    std::fs::write(root.join("source.txt"), format!("edit {iteration}\n")).unwrap();
                }
                let start = Instant::now();
                inspect(root, None, None).await.unwrap();
                println!("inspection mib={mib} iteration={iteration} unchanged_ms={unchanged:.3} edited_ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
                if mib == 0 {
                    std::fs::write(root.join("source.txt"), b"initial\n").unwrap();
                    inspect(root, None, None).await.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn inspection_cache_invalidates_after_a_worktree_edit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("tracked.txt"), b"aaaa\n").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "--", "tracked.txt"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Zest Test",
                "-c",
                "user.email=zest-test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ])
            .current_dir(root)
            .status()
            .unwrap()
            .success());

        std::fs::write(root.join("tracked.txt"), b"bbbb\n").unwrap();
        let first = inspect(root, None, None).await.unwrap();
        std::fs::write(root.join("tracked.txt"), b"cccc\n").unwrap();
        let second = inspect(root, None, None).await.unwrap();

        assert!(first.diff.contains("+bbbb"));
        assert!(second.diff.contains("+cccc"));
        assert_ne!(first.change_id, second.change_id);
    }

    #[test]
    fn commit_ids_reject_option_like_values_but_keep_abbreviated_hashes() {
        assert!(is_safe_commit_id("abc123"));
        assert!(is_safe_commit_id(&"a".repeat(40)));
        assert!(is_safe_commit_id(&"b".repeat(64)));
        assert!(!is_safe_commit_id("--output=workspace.patch"));
        assert!(!is_safe_commit_id("not-a-commit"));
    }

    #[test]
    fn pull_request_numbers_reject_zero_and_huge_ids() {
        assert!(is_safe_pr_number(1));
        assert!(is_safe_pr_number(13));
        assert!(!is_safe_pr_number(0));
        assert!(!is_safe_pr_number(1_000_001));
    }

    #[test]
    fn git_refs_reject_ranges_and_flags() {
        assert!(is_safe_git_ref("main"));
        assert!(is_safe_git_ref("feature/pr-chip"));
        assert!(is_safe_git_ref("origin/main"));
        assert!(!is_safe_git_ref("--output=patch"));
        assert!(!is_safe_git_ref("main...HEAD"));
        assert!(!is_safe_git_ref("../etc"));
        assert!(!is_safe_git_ref(""));
    }

    #[test]
    fn unified_diff_snapshot_counts_files_and_redacts_secrets() {
        let diff = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "diff --git a/.env b/.env\n",
            "--- a/.env\n",
            "+++ b/.env\n",
            "@@ -1 +1 @@\n",
            "-SECRET=1\n",
            "+SECRET=2\n",
        );
        let snapshot = snapshot_from_unified_diff(
            "pull_request",
            diff.as_bytes(),
            Some("main"),
            Some("topic"),
        );
        assert_eq!(snapshot.repository, "pull_request");
        assert_eq!(snapshot.base_branch.as_deref(), Some("main"));
        assert_eq!(snapshot.branch.as_deref(), Some("topic"));
        assert_eq!(snapshot.changed_files.len(), 2);
        assert_eq!(snapshot.additions, 2);
        assert_eq!(snapshot.deletions, 2);
        assert!(snapshot.diff.contains("+new"));
        assert!(!snapshot.diff.contains("SECRET"));
        assert!(snapshot.diff.contains("sensitive file omitted"));
        assert!(!snapshot.unavailable);
    }

    #[tokio::test]
    async fn merge_base_diff_includes_commits_on_the_topic_branch() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["checkout", "-b", "base"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("tracked.txt"), b"base\n").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "--", "tracked.txt"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Zest Test",
                "-c",
                "user.email=zest-test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "base",
            ])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["checkout", "-b", "topic"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("tracked.txt"), b"topic\n").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "--", "tracked.txt"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Zest Test",
                "-c",
                "user.email=zest-test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "topic",
            ])
            .current_dir(root)
            .status()
            .unwrap()
            .success());

        let snapshot = inspect_merge_base(root, "base").await.unwrap();
        assert!(snapshot.diff.contains("-base"));
        assert!(snapshot.diff.contains("+topic"));
        assert!(!snapshot.unavailable);
        assert_eq!(snapshot.base_branch.as_deref(), Some("base"));

        let rejected = inspect_merge_base(root, "--output=patch").await.unwrap();
        assert!(rejected.unavailable);
    }

    #[test]
    fn patch_stats_classify_file_operations() {
        let diff = concat!(
            "diff --git a/added.txt b/added.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/added.txt\n",
            "+added\n",
            "diff --git a/deleted.txt b/deleted.txt\n",
            "deleted file mode 100644\n",
            "--- a/deleted.txt\n",
            "+++ /dev/null\n",
            "-deleted\n",
            "diff --git a/old.txt b/new.txt\n",
            "similarity index 100%\n",
            "rename from old.txt\n",
            "rename to new.txt\n",
        );
        let mut summaries = Vec::new();
        fill_stats_from_diff(&mut summaries, diff.as_bytes());

        assert_eq!(
            summaries
                .iter()
                .map(|file| (file.path.as_str(), file.status.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("added.txt", "added"),
                ("deleted.txt", "deleted"),
                ("new.txt", "renamed"),
            ]
        );
    }

    #[test]
    fn untracked_diff_formatting_matches_git_output() {
        let text_content = b"hello\nworld\n";
        let diff = format_untracked_diff("foo/bar.txt", text_content);
        let diff_str = String::from_utf8(diff).unwrap();
        assert!(diff_str.contains("diff --git a/foo/bar.txt b/foo/bar.txt\n"));
        assert!(diff_str.contains("new file mode 100644\n--- /dev/null\n+++ b/foo/bar.txt\n"));
        assert!(diff_str.contains("@@ -0,0 +1,2 @@\n+hello\n+world\n"));

        let binary_content = b"hello\0world";
        let bin_diff = format_untracked_diff("foo/bar.bin", binary_content);
        let bin_str = String::from_utf8(bin_diff).unwrap();
        assert!(bin_str.contains("Binary files /dev/null and b/foo/bar.bin differ\n"));
    }

    #[test]
    fn split_diff_by_file_extracts_each_file_patch() {
        let diff = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "diff --git a/src/b.rs b/src/b.rs\n",
            "--- a/src/b.rs\n",
            "+++ b/src/b.rs\n",
            "@@ -1 +1 @@\n",
            "-foo\n",
            "+bar\n",
        );
        let parts = split_diff_by_file(diff);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].0, "src/a.rs");
        assert!(parts[0].1.contains("+new"));
        assert!(!parts[0].1.contains("+bar"));
        assert_eq!(parts[1].0, "src/b.rs");
        assert!(parts[1].1.contains("+bar"));
    }

    #[tokio::test]
    async fn stage_all_and_commit_creates_commit_and_rejects_empty_message() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["config", "user.name", "Zest Test"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["config", "user.email", "zest-test@example.invalid"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());

        std::fs::write(root.join("hello.txt"), "hello world\n").unwrap();
        assert!(stage_all_and_commit(root, "   ").await.is_err());

        let summary = stage_all_and_commit(root, "feat: initial hello")
            .await
            .unwrap();
        assert!(summary.contains("feat: initial hello"), "summary={summary}");

        let snapshot = inspect(root, None, None).await.unwrap();
        assert!(snapshot.changed_files.is_empty());
    }

    /// `parse_status` names untracked entries "untracked"; the patch pass must use that name,
    /// or untracked files are listed with no body to read.
    #[tokio::test]
    async fn untracked_file_bodies_are_in_the_patch() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for args in [
            &["init", "--quiet"][..],
            &[
                "-c",
                "user.name=Zest Test",
                "-c",
                "user.email=zest-test@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "base",
            ][..],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(root.join("notes.txt"), "first line\nsecond line\n").unwrap();

        let snapshot = inspect(root, None, None).await.unwrap();
        assert_eq!(snapshot.changed_files[0].status, "untracked");
        assert!(
            snapshot
                .diff
                .contains("+++ b/notes.txt\n@@ -0,0 +1,2 @@\n+first line\n+second line\n"),
            "{}",
            snapshot.diff
        );
        assert_eq!(snapshot.additions, 2);
    }

    #[test]
    fn line_endings_are_restored_only_when_the_style_changed() {
        assert_eq!(LineEndings::of(b"a\nb\n"), Some(LineEndings::Lf));
        assert_eq!(LineEndings::of(b"a\r\nb\r\n"), Some(LineEndings::Crlf));
        assert_eq!(LineEndings::of(b"a\r\nb\n"), None);
        assert_eq!(LineEndings::of(b"no newline"), None);
        assert_eq!(LineEndings::Lf.restore(b"a\r\nb\r\n").unwrap(), b"a\nb\n");
        assert_eq!(LineEndings::Crlf.restore(b"a\nb\n").unwrap(), b"a\r\nb\r\n");
        assert_eq!(LineEndings::Lf.restore(b"a\nb\n"), None);
        assert_eq!(LineEndings::Crlf.restore(b"a\r\nb"), None);
    }

    /// With `core.autocrlf`, `git apply` writes the whole file back with CRLF. Reverting one
    /// hunk of an LF file must leave every other line's ending alone.
    #[tokio::test]
    async fn revert_hunks_keeps_an_lf_file_lf_under_autocrlf() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "Zest Test"]);
        git(&["config", "user.email", "zest-test@example.invalid"]);
        git(&["config", "core.autocrlf", "true"]);
        let base: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        std::fs::write(root.join("lf.txt"), &base).unwrap();
        git(&["add", "lf.txt"]);
        git(&["commit", "--quiet", "-m", "base"]);
        let edited = base
            .replace("line 2\n", "line two\n")
            .replace("line 19\n", "line nineteen\n");
        std::fs::write(root.join("lf.txt"), &edited).unwrap();

        let snapshot = inspect(root, None, None).await.unwrap();
        let (_, patch) = split_diff_by_file(&snapshot.diff).pop().unwrap();
        let hunks = crate::diff_review::parse_file_patch("lf.txt", &patch).hunks;
        assert_eq!(hunks.len(), 2);
        revert_hunks(root, None, "lf.txt", &[hunks[1].id.clone()])
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("lf.txt")).unwrap(),
            base.replace("line 2\n", "line two\n")
        );
    }

    /// Reverting from review takes out exactly the chosen hunks, works on files Git quotes or
    /// spaces, removes an untracked file whose only hunk is rejected, and refuses ids from a
    /// review that no longer matches the file.
    #[tokio::test]
    async fn revert_hunks_takes_out_only_the_chosen_hunks() {
        use crate::diff_review::parse_file_patch;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "Zest Test"]);
        git(&["config", "user.email", "zest-test@example.invalid"]);
        git(&["config", "core.autocrlf", "false"]);
        let numbered = |edits: &[(usize, &str)]| {
            (1..=30)
                .map(|n| {
                    edits
                        .iter()
                        .find(|(line, _)| *line == n)
                        .map_or(format!("line {n}"), |(_, text)| text.to_string())
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        std::fs::write(root.join("two hunks.txt"), numbered(&[])).unwrap();
        git(&["add", "--", "two hunks.txt"]);
        git(&["commit", "--quiet", "-m", "base"]);

        std::fs::write(
            root.join("two hunks.txt"),
            numbered(&[(3, "line three"), (25, "line twenty-five")]),
        )
        .unwrap();
        std::fs::write(root.join("new.txt"), "fresh\n").unwrap();

        let hunks_of = |snapshot: &WorkspaceChangeSet, path: &str| {
            let (_, patch) = split_diff_by_file(&snapshot.diff)
                .into_iter()
                .find(|(file, _)| file == path)
                .unwrap_or_else(|| panic!("{path} not in:\n{}", snapshot.diff));
            parse_file_patch(path, &patch).hunks
        };
        let snapshot = inspect(root, None, None).await.unwrap();
        let hunks = hunks_of(&snapshot, "two hunks.txt");
        assert_eq!(hunks.len(), 2);

        let reverted = revert_hunks(root, None, "two hunks.txt", &[hunks[1].id.clone()])
            .await
            .unwrap();
        assert_eq!(reverted, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("two hunks.txt")).unwrap(),
            numbered(&[(3, "line three")])
        );

        // The first hunk's id still names the same change, so it reverts too.
        revert_hunks(root, None, "two hunks.txt", &[hunks[0].id.clone()])
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("two hunks.txt")).unwrap(),
            numbered(&[])
        );

        let new_hunks = hunks_of(&snapshot, "new.txt");
        std::fs::write(root.join("new.txt"), "edited after review\n").unwrap();
        let stale = revert_hunks(root, None, "new.txt", &[new_hunks[0].id.clone()])
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("changed since"), "{stale}");
        assert!(root.join("new.txt").is_file());

        let snapshot = inspect(root, None, None).await.unwrap();
        let new_hunks = hunks_of(&snapshot, "new.txt");
        revert_hunks(root, None, "new.txt", &[new_hunks[0].id.clone()])
            .await
            .unwrap();
        assert!(!root.join("new.txt").exists());
        assert!(inspect(root, None, None)
            .await
            .unwrap()
            .changed_files
            .is_empty());

        let secret = revert_hunks(root, None, ".env", &["any".into()])
            .await
            .unwrap_err();
        assert!(secret.to_string().contains("secret"), "{secret}");
    }
}
