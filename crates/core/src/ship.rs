//! Commit, push and open a pull request for a chat's work in one step.
//!
//! [`draft`] asks the chat's own model for a commit message, a pull request
//! title and description, and a branch name, from the redacted working-tree diff
//! and the repository's recent commit subjects (so the text follows the
//! project's conventions). Nothing is run until the user accepts the draft;
//! [`ship`] then creates the branch when the checkout is on the default branch,
//! commits everything except likely secret files, pushes, and opens the pull
//! request with `gh` (or reuses the one the branch already has).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::anthropic::types::{text_of, Message};
use crate::error::{HarnessError, Result};
use crate::provider::{Provider, StreamEvent, TurnRequest};
use crate::pull_request::{lookup_pull_request, PullRequestLookup};
use crate::workspace_changes::{
    command_error, commit_all_but_secrets, create_pull_request, inspect, is_safe_git_ref,
    push_current_branch, run_cmd_with_timeout,
};
use crate::PullRequestLink;

/// The diff the model sees. Enough for a summary, small enough for a cheap turn.
const MAX_DIFF_BYTES: usize = 24 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

const SYSTEM: &str = "You write git commit messages and pull request descriptions for a code change. Follow the repository's own conventions shown by its recent commit subjects. Be specific and brief. Never add Co-Authored-By trailers, sign-offs or any note that an AI wrote the text. Return JSON only.";

/// What the user reviews before anything runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShipDraft {
    pub commit_message: String,
    pub pr_title: String,
    pub pr_body: String,
    /// The branch to create; empty when the current branch is used as it is.
    pub branch: String,
}

/// What the draft is written from.
#[derive(Debug, Clone, Default)]
pub struct DraftContext {
    /// Redacted diff of the working tree against `HEAD`, cut at [`MAX_DIFF_BYTES`].
    pub diff: String,
    pub changed_files: Vec<String>,
    /// Subjects of the last commits, newest first.
    pub recent_subjects: Vec<String>,
    /// Subjects of the commits on this branch that the default branch lacks.
    pub branch_subjects: Vec<String>,
    pub branch: Option<String>,
    /// The checkout is on the default branch (or detached), so a new branch is needed.
    pub needs_branch: bool,
    /// What the user asked the chat for, if known: the first user message.
    pub request: String,
}

/// Reads the repository for a draft. Fails outside a Git repository.
pub async fn draft_context(root: &Path, request: &str) -> Result<DraftContext> {
    let snapshot = inspect(root, None, None).await?;
    if snapshot.unavailable {
        return Err(HarnessError::Other(
            "this project is not a Git repository".into(),
        ));
    }
    let mut diff = snapshot.diff.clone();
    if diff.len() > MAX_DIFF_BYTES {
        let end = crate::bounded::floor_boundary(&diff, MAX_DIFF_BYTES);
        diff.truncate(end);
        diff.push_str("\n[diff cut short]\n");
    }
    let branch = current_branch(root).await;
    let default = default_branch(root).await;
    let branch_subjects = match &default {
        Some(base) if branch.as_deref() != Some(base.as_str()) => {
            git_lines(
                root,
                &["log", "--format=%s", "-n", "30", &format!("{base}..HEAD")],
            )
            .await
        }
        _ => Vec::new(),
    };
    Ok(DraftContext {
        diff,
        changed_files: snapshot
            .changed_files
            .iter()
            .map(|file| file.path.clone())
            .collect(),
        recent_subjects: git_lines(root, &["log", "--format=%s", "-n", "15"]).await,
        branch_subjects,
        needs_branch: branch.is_none() || branch == default,
        branch,
        request: request.chars().take(2_000).collect(),
    })
}

/// The prompt for [`draft`], public so its shape can be tested.
pub fn draft_prompt(ctx: &DraftContext) -> String {
    let list = |items: &[String]| {
        if items.is_empty() {
            "(none)".to_string()
        } else {
            items
                .iter()
                .map(|item| format!("- {item}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    let branch_rule = if ctx.needs_branch {
        "\"branch\" is a new branch name in the repository's style, e.g. fix/short-topic or feat/short-topic: lowercase, words joined by hyphens, at most 50 characters."
    } else {
        "\"branch\" is an empty string: the work stays on the current branch."
    };
    format!(
        "Write the commit and pull request for this change.\n\n\
         Return exactly this JSON: {{\"commit_message\": \"subject line, blank line, optional body\", \"pr_title\": \"...\", \"pr_body\": \"Markdown\", \"branch\": \"...\"}}.\n\
         The commit subject follows the style of the recent subjects below and stays under 72 characters. \
         The pull request title may equal the commit subject. The pull request body says what changed and why, \
         and how it was checked if the diff shows tests. Redacted secret files such as `.env` are never committed, so leave them out of both. {branch_rule}\n\n\
         What the user asked for:\n{request}\n\n\
         Current branch: {branch}\n\n\
         Recent commit subjects:\n{recent}\n\n\
         Commits already on this branch:\n{on_branch}\n\n\
         Changed files:\n{files}\n\n\
         Uncommitted diff:\n```diff\n{diff}\n```",
        request = if ctx.request.trim().is_empty() {
            "(unknown)"
        } else {
            ctx.request.trim()
        },
        branch = ctx.branch.as_deref().unwrap_or("(detached)"),
        recent = list(&ctx.recent_subjects),
        on_branch = list(&ctx.branch_subjects),
        files = list(&ctx.changed_files),
        diff = ctx.diff,
    )
}

/// Reads the model's answer: the first JSON object in `text`, with attribution
/// trailers removed and the branch name made safe (or derived from the title).
pub fn parse_draft(text: &str, ctx: &DraftContext) -> Result<ShipDraft> {
    let value = first_draft_object(text)
        .ok_or_else(|| HarnessError::Other("the model did not return a draft".into()))?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let commit_message = without_attribution(&field("commit_message"));
    if commit_message.is_empty() {
        return Err(HarnessError::Other(
            "the draft has no commit message".into(),
        ));
    }
    let subject = commit_message
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let pr_title = match field("pr_title") {
        title if title.is_empty() => subject.clone(),
        title => title.lines().next().unwrap_or("").trim().to_string(),
    };
    let branch = if ctx.needs_branch {
        let proposed = branch_name(&field("branch"));
        if proposed.is_empty() {
            branch_name(&format!("zest/{subject}"))
        } else {
            proposed
        }
    } else {
        String::new()
    };
    Ok(ShipDraft {
        commit_message,
        pr_title,
        pr_body: without_attribution(&field("pr_body")),
        branch,
    })
}

/// The first complete JSON object in `text` that has a `commit_message`. A
/// model may wrap it in prose or a code fence, repeat it, or add a remark
/// with braces after it, so each `{` is tried as a start and anything after
/// the object is ignored.
fn first_draft_object(text: &str) -> Option<Value> {
    text.char_indices()
        .filter(|(_, ch)| *ch == '{')
        .find_map(|(at, _)| {
            let value = serde_json::Deserializer::from_str(&text[at..])
                .into_iter::<Value>()
                .next()?
                .ok()?;
            value.get("commit_message").is_some().then_some(value)
        })
}

/// Asks `provider` for a draft. A tool-less turn with no approval host, so the
/// model can only answer.
pub async fn draft(
    provider: Arc<dyn Provider>,
    model: &str,
    ctx: &DraftContext,
) -> Result<ShipDraft> {
    if ctx.changed_files.is_empty() && ctx.branch_subjects.is_empty() {
        return Err(HarnessError::Other("there are no changes to commit".into()));
    }
    let request = TurnRequest {
        model: model.to_string(),
        system: Some(SYSTEM.into()),
        messages: vec![Message::user_text(draft_prompt(ctx))],
        tools: Vec::new(),
        allow_tool_use: false,
        max_tokens: 2_000,
        effort: None,
        thinking: false,
        provider_session: None,
        interaction: None,
        cancel: None,
    };
    let mut sink = |_: StreamEvent<'_>| {};
    let completion = provider.stream_turn(&request, &mut sink).await?;
    parse_draft(&text_of(&completion.content), ctx)
}

/// What the user accepted.
#[derive(Debug, Clone, Default)]
pub struct ShipPlan {
    pub commit_message: String,
    pub pr_title: String,
    pub pr_body: String,
    /// Created and checked out first when not empty.
    pub branch: String,
    pub open_pr: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ShipOutcome {
    pub branch: String,
    /// `git commit`'s summary line, `None` when there was nothing to commit.
    pub commit: Option<String>,
    /// Likely secret files that were left out of the commit.
    pub left_out: Vec<String>,
    /// The pull request's URL, when one was opened or already existed.
    pub pr_url: Option<String>,
    pub pull_request: Option<PullRequestLink>,
}

/// Creates the branch (if the plan names one), commits, pushes and opens the
/// pull request. Stops at the first failing step; the steps before it stay done.
pub async fn ship(root: &Path, plan: &ShipPlan) -> Result<ShipOutcome> {
    let branch = plan.branch.trim();
    if !branch.is_empty() {
        if !is_safe_git_ref(branch) || branch.contains("//") || branch.ends_with('/') {
            return Err(HarnessError::Other(format!(
                "`{branch}` is not a usable branch name"
            )));
        }
        let switch =
            run_cmd_with_timeout("git", root, &["switch", "-c", branch], GIT_TIMEOUT).await?;
        if !switch.status.success() {
            return Err(command_error("git switch", &switch));
        }
    }
    let mut outcome = ShipOutcome {
        branch: current_branch(root).await.unwrap_or_default(),
        ..Default::default()
    };
    if outcome.branch.is_empty() {
        return Err(HarnessError::Other(
            "the checkout is not on a branch; name a branch to create".into(),
        ));
    }
    if is_dirty(root).await? {
        match commit_all_but_secrets(root, &plan.commit_message).await {
            Ok((summary, left_out)) => {
                outcome.commit = Some(summary);
                outcome.left_out = left_out;
            }
            // Only secrets changed: nothing of the work is left to commit.
            Err(error) if error.to_string().contains("nothing to commit") => {}
            Err(error) => return Err(error),
        }
    }
    push_current_branch(root).await?;
    if plan.open_pr {
        if let PullRequestLookup::Found(existing) = lookup_pull_request(root).await {
            outcome.pr_url = Some(existing.url.clone());
            outcome.pull_request = Some(existing);
        } else {
            let url = create_pull_request(root, &plan.pr_title, &plan.pr_body).await?;
            outcome.pr_url = Some(url);
            if let PullRequestLookup::Found(created) = lookup_pull_request(root).await {
                outcome.pull_request = Some(created);
            }
        }
    }
    Ok(outcome)
}

/// The branch checked out in `root`, `None` when HEAD is detached.
pub async fn current_branch(root: &Path) -> Option<String> {
    git_lines(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .into_iter()
        .next()
}

/// The remote's default branch (`origin/HEAD`), else a local `main` or `master`.
pub async fn default_branch(root: &Path) -> Option<String> {
    if let Some(remote_head) = git_lines(
        root,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    )
    .await
    .into_iter()
    .next()
    {
        return Some(
            remote_head
                .strip_prefix("origin/")
                .unwrap_or(&remote_head)
                .to_string(),
        );
    }
    for name in ["main", "master"] {
        let found = git_lines(
            root,
            &["rev-parse", "--verify", "-q", &format!("refs/heads/{name}")],
        )
        .await;
        if !found.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

async fn is_dirty(root: &Path) -> Result<bool> {
    let status = run_cmd_with_timeout("git", root, &["status", "--porcelain"], GIT_TIMEOUT).await?;
    if !status.status.success() {
        return Err(command_error("git status", &status));
    }
    Ok(!status.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Non-empty output lines of a Git command, or nothing when it fails.
async fn git_lines(root: &Path, args: &[&str]) -> Vec<String> {
    match run_cmd_with_timeout("git", root, args, GIT_TIMEOUT).await {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Drops `Co-Authored-By:`, `Signed-off-by:` and "Generated with" lines.
fn without_attribution(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let lower = line.trim().to_ascii_lowercase();
            !(lower.starts_with("co-authored-by:")
                || lower.starts_with("signed-off-by:")
                || lower.contains("generated with"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// A branch name Git and [`is_safe_git_ref`] accept: lowercase ASCII, words
/// joined by `-`, at most one `/` level kept per segment, 50 characters.
fn branch_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().to_ascii_lowercase().chars() {
        let ch = match ch {
            'a'..='z' | '0'..='9' | '/' | '.' | '_' => ch,
            _ => '-',
        };
        let last = out.chars().last();
        if (ch == '-' || ch == '/' || ch == '.') && matches!(last, None | Some('-' | '/' | '.')) {
            continue;
        }
        out.push(ch);
    }
    let mut out: String = out.chars().take(50).collect();
    while out.ends_with(['-', '/', '.']) {
        out.pop();
    }
    if out.ends_with(".lock") || !is_safe_git_ref(&out) {
        return String::new();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(needs_branch: bool) -> DraftContext {
        DraftContext {
            changed_files: vec!["src/lib.rs".into()],
            needs_branch,
            ..Default::default()
        }
    }

    #[test]
    fn a_draft_is_read_from_the_json_and_loses_attribution_lines() {
        let text = "Here it is:\n```json\n{\"commit_message\": \"fix(core): stop the loop\\n\\nIt spun.\\n\\nCo-Authored-By: Bot <b@x>\", \"pr_title\": \"\", \"pr_body\": \"Stops it.\\n\\nGenerated with SomeTool\", \"branch\": \"Fix/Stop the LOOP!!\"}\n```";
        let draft = parse_draft(text, &ctx(true)).unwrap();
        assert_eq!(draft.commit_message, "fix(core): stop the loop\n\nIt spun.");
        assert_eq!(draft.pr_title, "fix(core): stop the loop");
        assert_eq!(draft.pr_body, "Stops it.");
        assert_eq!(draft.branch, "fix/stop-the-loop");
    }

    #[test]
    fn no_branch_is_proposed_when_the_chat_is_already_on_one() {
        let text = r#"{"commit_message": "feat: add it", "pr_title": "Add it", "pr_body": "", "branch": "feat/add-it"}"#;
        assert_eq!(parse_draft(text, &ctx(false)).unwrap().branch, "");
    }

    #[test]
    fn an_unusable_branch_falls_back_to_one_named_after_the_subject() {
        let text = r#"{"commit_message": "Add the export button", "branch": "--force"}"#;
        assert_eq!(
            parse_draft(text, &ctx(true)).unwrap().branch,
            "force".to_string()
        );
        let text = r#"{"commit_message": "Add the export button", "branch": ""}"#;
        assert_eq!(
            parse_draft(text, &ctx(true)).unwrap().branch,
            "zest/add-the-export-button"
        );
    }

    /// Codex answered with the object and then a remark, which a parse from the
    /// first `{` to the last `}` read as "trailing characters".
    #[test]
    fn text_after_the_draft_or_a_second_copy_is_ignored() {
        let text = "{\"commit_message\": \"feat: add sub\"}

Note: I used {braces} here.";
        assert_eq!(
            parse_draft(text, &ctx(false)).unwrap().commit_message,
            "feat: add sub"
        );
        let twice = "{\"a\": 1} then {\"commit_message\": \"fix: one\"}
{\"commit_message\": \"fix: two\"}";
        assert_eq!(
            parse_draft(twice, &ctx(false)).unwrap().commit_message,
            "fix: one"
        );
    }

    #[test]
    fn a_draft_without_a_commit_message_is_refused() {
        assert!(parse_draft(r#"{"pr_title": "x"}"#, &ctx(true)).is_err());
        assert!(parse_draft("no json here", &ctx(true)).is_err());
    }

    #[test]
    fn the_prompt_carries_the_repository_conventions_and_the_diff() {
        let ctx = DraftContext {
            diff: "+new line".into(),
            changed_files: vec!["src/lib.rs".into()],
            recent_subjects: vec!["fix(core): earlier fix".into()],
            branch: Some("master".into()),
            needs_branch: true,
            request: "Make it faster".into(),
            ..Default::default()
        };
        let prompt = draft_prompt(&ctx);
        for part in [
            "fix(core): earlier fix",
            "+new line",
            "src/lib.rs",
            "Make it faster",
            "new branch name",
        ] {
            assert!(prompt.contains(part), "missing {part}: {prompt}");
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    /// The whole flow short of GitHub: a branch is made off the default one, the
    /// work is committed without the stray `.env`, and the branch reaches the remote.
    #[tokio::test]
    async fn shipping_branches_commits_without_secrets_and_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let root = dir.path().join("work");
        std::fs::create_dir_all(&root).unwrap();
        git(dir.path(), &["init", "-q", "--bare", "remote.git"]);
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("lib.txt"), "one\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        git(
            &root,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        );
        git(&root, &["push", "-q", "-u", "origin", "main"]);

        std::fs::write(root.join("lib.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=secret\n").unwrap();
        let context = draft_context(&root, "add a line").await.unwrap();
        assert!(context.needs_branch);
        assert!(!context.diff.contains("TOKEN=secret"), "{}", context.diff);

        let outcome = ship(
            &root,
            &ShipPlan {
                commit_message: "feat: add a line".into(),
                branch: "feat/add-a-line".into(),
                open_pr: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.branch, "feat/add-a-line");
        assert!(outcome.commit.is_some());
        assert_eq!(outcome.left_out, [".env"]);

        let committed = std::process::Command::new("git")
            .args(["show", "--name-only", "--format=%s", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        let committed = String::from_utf8_lossy(&committed.stdout);
        assert!(committed.contains("feat: add a line"), "{committed}");
        assert!(committed.contains("lib.txt"), "{committed}");
        assert!(!committed.contains(".env"), "{committed}");
        let pushed = std::process::Command::new("git")
            .args(["branch", "--list", "feat/add-a-line"])
            .current_dir(&remote)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&pushed.stdout).contains("feat/add-a-line"));
    }
}
