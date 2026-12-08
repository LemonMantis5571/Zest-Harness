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
