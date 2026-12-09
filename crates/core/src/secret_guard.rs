//! Secret files under a sandbox that writes without asking.
//!
//! When a vendor agent runs in its own Auto sandbox (in-workspace writes need no
//! approval), Zest no longer sees a write before it happens, so it cannot ask
//! about `.env` the way its own tools do. Instead it takes a [`SecretSnapshot`]
//! of the workspace's likely-secret files when the turn starts, and when the
//! turn ends it lists what changed so each change can be kept (after asking) or
//! undone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::provider::claude_control::{preview_permission, settle_card};
use crate::provider::{ProviderFileChangeRequest, ProviderInteractionHost, StreamEvent};
use crate::thread::new_id;
use crate::tools::approval::{ApprovalDecision, PolicyOutcome, ToolRisk};
use crate::tools::sensitive::is_sensitive_path;

/// Folders that hold dependencies or build output, never a project's own secrets.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".turbo",
];

/// How deep the scan looks. Secret files sit near a project's or a package's root.
const MAX_DEPTH: usize = 6;

/// A secret file larger than this is not snapshotted, so it is neither checked nor restored.
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretChangeKind {
    Modified,
    Deleted,
    Created,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretChange {
    /// Workspace-relative, with forward slashes.
    pub path: String,
    pub kind: SecretChangeKind,
}

impl SecretChange {
    /// "changed .env", for the card and the activity row.
    pub fn describe(&self) -> String {
        let verb = match self.kind {
            SecretChangeKind::Modified => "changed",
            SecretChangeKind::Deleted => "deleted",
            SecretChangeKind::Created => "created",
        };
        format!("{verb} {}", self.path)
    }
}

/// The likely-secret files of a workspace and their bytes at one moment.
#[derive(Debug, Clone, Default)]
pub struct SecretSnapshot {
    root: PathBuf,
    files: BTreeMap<String, Vec<u8>>,
}

impl SecretSnapshot {
    pub fn take(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            files: scan(root),
        }
    }

    /// What differs from the snapshot now, in path order.
    pub fn changes(&self) -> Vec<SecretChange> {
        let now = scan(&self.root);
        let mut changes = Vec::new();
        for (path, before) in &self.files {
            match now.get(path) {
                None => changes.push(SecretChange {
                    path: path.clone(),
                    kind: SecretChangeKind::Deleted,
                }),
                Some(after) if after != before => changes.push(SecretChange {
                    path: path.clone(),
                    kind: SecretChangeKind::Modified,
                }),
                Some(_) => {}
            }
        }
        for path in now.keys().filter(|path| !self.files.contains_key(*path)) {
            changes.push(SecretChange {
                path: path.clone(),
                kind: SecretChangeKind::Created,
            });
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        changes
    }

    /// Puts a changed file back as it was: the old bytes for a modified or deleted
    /// file, removal for a created one.
    pub fn undo(&self, change: &SecretChange) -> std::io::Result<()> {
        let path = self.root.join(&change.path);
        match change.kind {
            SecretChangeKind::Created => match std::fs::remove_file(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
            SecretChangeKind::Modified | SecretChangeKind::Deleted => {
                let Some(bytes) = self.files.get(&change.path) else {
                    return Ok(());
                };
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, bytes)
            }
        }
    }
}

/// The key a path is matched on: workspace-relative, forward slashes, and on
/// Windows lowercase, so `D:\proj\.env`, `.\.env` and `.env` name the same file.
pub fn workspace_key(root: &Path, path: &str) -> String {
    let path = Path::new(path);
    let relative = path.strip_prefix(root).unwrap_or(path);
    let key = relative.to_string_lossy().replace('\\', "/");
    let key = key.trim_start_matches("./");
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key.to_string()
    }
}

/// Snapshots the secret files before a turn whose agent may write them without
/// asking Zest, off the async runtime.
pub(crate) async fn snapshot(root: &Path) -> Option<SecretSnapshot> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || SecretSnapshot::take(&root))
        .await
        .ok()
}

/// Checks the secret files after such a turn. After a finished turn each change
/// is put to the user like a file-change approval (a session grant or the mode
/// may already allow it); a refused, unanswered or interrupted one is undone. A
/// file the user already allowed on a card this turn (`approved`, matched by
/// [`workspace_key`]) is kept without asking again. Each outcome shows as an
/// activity row naming `agent`.
pub(crate) async fn settle(
    snapshot: &SecretSnapshot,
    finished: bool,
    agent: &str,
    tool_name: &str,
    approved: &[String],
    interaction: Option<std::sync::Arc<dyn ProviderInteractionHost>>,
    on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
) {
    let changes = {
        let snapshot = snapshot.clone();
        tokio::task::spawn_blocking(move || snapshot.changes())
            .await
            .unwrap_or_default()
    };
    let approved: Vec<String> = approved
        .iter()
        .map(|path| workspace_key(&snapshot.root, path))
        .collect();
    let policy = interaction.as_ref().and_then(|host| host.approval_policy());
    for (index, change) in changes.iter().enumerate() {
        let keep = if !finished {
            false
        } else if approved.contains(&workspace_key(&snapshot.root, &change.path)) {
            true
        } else {
            match preview_permission(
                policy.as_ref(),
                tool_name,
                &change.path,
                ToolRisk::Sensitive,
                false,
            ) {
                PolicyOutcome::Allow => true,
                PolicyOutcome::Block(_) => false,
                PolicyOutcome::Ask => match interaction.as_ref() {
                    Some(host) => {
                        let approval_id = new_id("secret-change");
                        host.prepare_file_change_approval(&approval_id).await;
                        let reason = format!(
                            "{agent} {} without asking. Keep it? Deny puts the file back as it was.",
                            change.describe()
                        );
                        on_event(StreamEvent::ApprovalNeeded {
                            approval_id: approval_id.clone(),
                            tool_name: tool_name.into(),
                            tool_call_id: approval_id.clone(),
                            risk: ToolRisk::Sensitive,
                            path: change.path.clone(),
                            summary: reason.clone(),
                            diff: String::new(),
                        });
                        let decision = host
                            .decide_file_change(ProviderFileChangeRequest {
                                approval_id: approval_id.clone(),
                                path: Some(change.path.clone()),
                                diff: None,
                                reason: Some(reason),
                            })
                            .await;
                        let keep = matches!(
                            decision,
                            ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession
                        );
                        settle_card(on_event, tool_name, &approval_id, &change.path, keep);
                        keep
                    }
                    None => false,
                },
            }
        };
        let id = format!("secret-guard-{index}");
        let (title, status) = if keep {
            (format!("Kept: {agent} {}", change.describe()), "done")
        } else {
            match snapshot.undo(change) {
                Ok(()) => (
                    format!("Undone: {agent} {} without approval", change.describe()),
                    "failed",
                ),
                Err(error) => (
                    format!("Could not undo: {agent} {} ({error})", change.describe()),
                    "failed",
                ),
            }
        };
        on_event(StreamEvent::ProviderActivity {
            id: &id,
            title: &title,
            status,
        });
    }
}

fn scan(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    // Secret files are usually git-ignored, so the scan must not honour ignore files.
    let walk = ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .max_depth(Some(MAX_DEPTH))
        .filter_entry(|entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            !(is_dir
                && entry.depth() > 0
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| SKIPPED_DIRS.contains(&name)))
        })
        .build();
    for entry in walk.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if !is_sensitive_path(&relative) {
            continue;
        }
        if entry
            .metadata()
            .map(|m| m.len() > MAX_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        if let Ok(bytes) = std::fs::read(entry.path()) {
            files.insert(relative, bytes);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(changes: &[SecretChange]) -> Vec<(&str, SecretChangeKind)> {
        changes.iter().map(|c| (c.path.as_str(), c.kind)).collect()
    }

    #[test]
    fn edits_deletes_and_new_secret_files_are_listed_and_ordinary_files_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        std::fs::create_dir_all(root.join("api")).unwrap();
        std::fs::write(root.join("api/.env.local"), "KEY=2").unwrap();
        std::fs::write(root.join("notes.txt"), "a").unwrap();
        let snapshot = SecretSnapshot::take(root);

        std::fs::write(root.join(".env"), "KEY=changed").unwrap();
        std::fs::remove_file(root.join("api/.env.local")).unwrap();
        std::fs::write(root.join("api/.env.production"), "NEW=1").unwrap();
        std::fs::write(root.join("notes.txt"), "b").unwrap();
        std::fs::write(root.join(".env.example"), "TEMPLATE=1").unwrap();

        assert_eq!(
            kinds(&snapshot.changes()),
            [
                (".env", SecretChangeKind::Modified),
                ("api/.env.local", SecretChangeKind::Deleted),
                ("api/.env.production", SecretChangeKind::Created),
            ]
        );
    }

    #[test]
    fn undo_puts_each_secret_file_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        std::fs::write(root.join("credentials.json"), "{}").unwrap();
        let snapshot = SecretSnapshot::take(root);
        std::fs::write(root.join(".env"), "KEY=changed").unwrap();
        std::fs::remove_file(root.join("credentials.json")).unwrap();
        std::fs::write(root.join(".env.local"), "NEW=1").unwrap();

        for change in snapshot.changes() {
            snapshot.undo(&change).unwrap();
        }
        assert_eq!(std::fs::read_to_string(root.join(".env")).unwrap(), "KEY=1");
        assert_eq!(
            std::fs::read_to_string(root.join("credentials.json")).unwrap(),
            "{}"
        );
        assert!(!root.join(".env.local").exists());
        assert!(snapshot.changes().is_empty());
    }

    /// A secret the user already allowed on a card this turn is kept without a
    /// second card; any other change with nobody to ask is undone.
    #[tokio::test]
    async fn an_approved_file_is_kept_and_an_unasked_one_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        let snapshot = SecretSnapshot::take(root);
        std::fs::write(root.join(".env"), "KEY=approved").unwrap();
        std::fs::write(root.join(".env.local"), "NEW=1").unwrap();

        let approved = [root.join(".env").to_string_lossy().into_owned()];
        let mut rows = Vec::new();
        let mut sink = |event: StreamEvent<'_>| {
            if let StreamEvent::ProviderActivity { title, .. } = event {
                rows.push(title.to_string());
            }
        };
        settle(
            &snapshot,
            true,
            "Claude Code",
            "Write",
            &approved,
            None,
            &mut sink,
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "KEY=approved"
        );
        assert!(!root.join(".env.local").exists());
        assert_eq!(
            rows,
            [
                "Kept: Claude Code changed .env",
                "Undone: Claude Code created .env.local without approval",
            ]
        );
    }

    #[test]
    fn workspace_keys_match_absolute_relative_and_dotted_paths() {
        let root = Path::new(if cfg!(windows) { r"D:\proj" } else { "/proj" });
        let absolute = root.join("api").join(".env");
        let key = workspace_key(root, &absolute.to_string_lossy());
        assert_eq!(key, "api/.env");
        assert_eq!(workspace_key(root, "./api/.env"), key);
        assert_eq!(workspace_key(root, "api/.env"), key);
    }

    #[test]
    fn dependency_and_git_folders_are_not_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let snapshot = SecretSnapshot::take(root);
        for folder in ["node_modules/pkg", "target/debug", ".git"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join(".env"), "X=1").unwrap();
        }
        assert!(snapshot.changes().is_empty());
    }
}
