---
title: Branch changes and diff review
summary: A project chat shows what changed on its branch since the chat started, and Workbench > Changes shows the diff with secret files redacted, for review one hunk at a time.
paths:
  - crates/core/src/workspace_changes.rs
  - crates/core/src/diff_review.rs
  - crates/core/src/reading_diff.rs
  - crates/desktop/src/native_view.rs
  - crates/desktop/src/workspace.rs
  - crates/desktop/src/workspace/review.rs
tests:
  - crates/desktop/src/workspace_test.rs
verify:
  - cargo test -p zest-core --lib -- workspace_changes
  - cargo test -p zest-core --lib -- diff_review
  - cargo test -p zest-core --lib -- reading_diff
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- workspace::
  - npm run gpui:test
---

# Branch changes and diff review

## Behavior
- The branch diff compares the chat's `start_commit` with the working tree,
  including staged, unstaged, and untracked files. Every new desktop chat
  records the project's current commit and branch in `ThreadGitContext` when it
  is created (`chat_git_baseline`), so a split or a chat started after a commit
  has its own baseline. With no start commit (an older chat) it compares against
  `HEAD`, falling back to the index in a repo with no commits.
- Likely-secret files (`is_sensitive_path`) keep their name and counts but their
  body is replaced by `@@ sensitive file omitted @@`; an unparseable diff header
  is treated as sensitive. Untracked secret files are never read.
- The patch is capped at 2 MiB (`MAX_DISPLAY_DIFF_BYTES`, `truncated: true`);
  file list and counts stay complete.
- Not a git repo, git missing, or an unsafe base commit / ref returns an
  `unavailable` snapshot instead of an error. Commit ids must be 4-64 hex chars;
  refs cannot start with `-` or `.` or contain `..`.
- The branch strip appears above the composer only when there are changed files
  **and** non-zero +/- counts, no turn is running, and these exact counts were
  not dismissed. It shows the project name, the branch, the +/- counts and the
  linked pull request number when one is known. **Hide branch bar** hides it
  until the counts change. Its counts come from
  `zest_core::workspace_changes::diff_stats` (`git diff --numstat` since the
  chat's start commit). Clicking the branch strip opens Workbench > Changes.
- The counts refresh when a chat view opens and when each of its turns ends.
  Nothing polls in the background.
- **Workbench > Changes** (the header's Workbench button opens on it) reads the
  diff each time the tab is opened (`load_changes`). It shows the current branch,
  file count and +/- counts, Refresh and **Open in Editor** buttons, a clickable
  per-file list with status badges and per-file Open-in-Editor buttons, and the
  review (single file or All changed files, described below). Outside
  demo mode in a Git repository, it also provides **Stage & Commit**, **Push**,
  and **Create PR** actions backed by `zest_core::workspace_changes`, plus
  pull request title, description and branch fields with **Draft with AI** and
  **Commit, push & open PR** ([pull-requests](pull-requests.md)). Stage &
  Commit leaves likely secret files (`is_sensitive_path`) unstaged and names
  them. A clean
  tree shows "Working tree clean."; an unavailable snapshot shows "Git changes
  unavailable".
- A tool row that edited a file shows its diff when expanded in the transcript.
  A pull request's diff is shown on the Pull requests page; see
  [pull-requests](pull-requests.md).
- **The review** shows each file as a card (path, +/- counts and a ten-block
  diffstat) holding its hunks. A hunk header names Git's section (`ƒ name`) and
  its new-side lines ("Lines 12–16"). Changed lines are tinted, and inside a line
  edited in place only the changed span is marked. **Unified** / **Split**
  switches the layout for every hunk.
- Each hunk takes **Accept** or **Reject**; a decided hunk shows **Undo** and an
  Accepted / Rejected badge and folds to the text it leaves behind (the new side
  when accepted, the old side when rejected). A verdict moves the focus to the
  next undecided hunk, wrapping to the top. The toolbar shows one mark per hunk
  (up to 48), the counts ("1 accepted · 1 rejected · 2 to review"), **Accept
  rest**, **Reject rest**, and **Revert N rejected**. They cover the files shown
  (the selected file, or All changed files); verdicts on other files are kept
  but not counted or reverted.
- Accepting changes nothing on disk. **Revert N rejected** takes every rejected
  hunk back out of the working tree (`revert_hunks`, one `git apply -R` per
  file) and reloads the page; the other hunks of the file stay as they are. A
  rejected new file is deleted and a rejected deleted file comes back. A file
  that used only LF or only CRLF keeps that style. A failure shows under the
  commit actions and as a toast, and leaves that file untouched.
- Keys, once a hunk was clicked (context `ChangesReview`): A accept, R reject,
  U undo, J / Down next, K / Up previous, S split view, Enter revert rejected.
  The commit message field keeps its own keys.
- Verdicts are kept by hunk id (file, section and lines, not line numbers), so a
  reload keeps them for unchanged hunks, also after reverting an earlier hunk
  moves the later ones; an edited hunk comes back undecided. They are not saved
  to disk.
- A hunk cut off by the 2 MiB limit is shown but cannot be decided. Redacted and
  binary files have no hunks. Past 1,500 drawn lines, hunks show only their
  header until their file is selected in the list.
- No resizable diff panel and no Clean view. `reading_diff.rs` (a model-made
  plan that folds and hides lines for reading) stays in core, but no client
  calls it now.

## How it works
1. `Workspace::new_chat` (`crates/desktop/src/workspace.rs`) calls
   `zest_core::worktree_chat::chat_git_baseline` and stores the commit and branch
   with `Thread::ensure_git_context`.
2. `Root::refresh_git_stats` (`crates/desktop/src/native_view.rs`) runs
   `diff_stats(root, start_commit)` and reads the checkout's branch on the shared
   Tokio executor. `Root::open_chat` calls it, and so does the turn's `End` event
   in `main.rs`. `branch_strip` draws the strip and keeps the dismissed counts in
   `strip_hidden`.
3. `Workspace::page(Panel::Changes)` spawns
   `zest_core::workspace_changes::inspect(root, start_commit, base_branch)` and
   formats the result into `report`. A `report_epoch` counter drops a result that
   arrives after the user moved to another page.
4. `inspect` runs `git status --porcelain=v1 -z`, fingerprints HEAD, branch,
   status, index (`ls-files --stage`), and the full content of every reported
   path (`worktree_content_fingerprint`), and serves an 8-entry LRU cache keyed on
   that fingerprint; otherwise `git diff --binary <base>`, appends untracked files
   (`format_untracked_diff`), then `redact_diff`, `bounded_utf8`, summaries.
5. `review::Review::load` (`crates/desktop/src/workspace/review.rs`) splits the
   snapshot by file and parses hunks with `zest_core::diff_review::parse_file_patch`.
   `split_rows`, `edit_pairs` and `changed_span` lay out the split view and
   the in-line marks.
6. `Workspace::revert_rejected` calls
   `zest_core::workspace_changes::revert_hunks(root, start_commit, path, ids)` per
   file. It refuses likely-secret paths, re-reads the raw (unredacted) patch from
   Git, matches the ids again, builds the patch with `diff_review::revert_patch`
   and pipes it to `git apply -R`. Ids that no longer match fail with "changed
   since this review was loaded" before anything is written.

## Verify
`workspace_changes` tests include same-size content edits invalidating the cache
and an opt-in benchmark (`benchmark_repeated_inspection`, `--ignored`); see
plans/006-diff-refresh-results.md. `npm run gpui:test` (and the same scenario
under `cargo test ... -- workspace::`) checks a clean Changes report, commits an
approved edit, and checks that the first chat's Changes report still shows the
committed line, also after the chat is closed and reopened. The same scenario
edits `.gitignore`, rejects that hunk with the R key and reverts it with Enter,
and checks the file and the report are back as they were. A split opened after the commit reads "Working
tree clean.". `revert_hunks_takes_out_only_the_chosen_hunks` runs partial
reverts on a real repository (a file name with a space, an untracked file, a
stale id, a secret path); `review::tests` cover focus, bulk verdicts and
reloads. To look at it: `node scripts/gpui-control.mjs start --project DIR` on
a repository with edits, `click "View branch changes in Workbench"`, then
`click "Reject lines 19 to 34 of src/app.ts"` (hunk buttons are named by
spoken line range and path; file rows by path) and `click "Revert 1 rejected"`.

## Pitfalls
- Do not replace full-content hashing with size/mtime checks; same-size,
  same-timestamp edits would serve a stale diff (plans/006).
- Keep hunk ids free of `@@` line numbers and line endings: the display patch
  has lost its carriage returns, and a revert shifts the hunks after it.
- Build the revert patch from the raw Git output, never from the redacted,
  truncated display text.
- `git apply` rewrites the whole file through checkout conversion, so under
  `core.autocrlf` an LF file would come back CRLF; `revert_hunks` restores the
  file's own style afterwards (`LineEndings`).
- The Changes tab does not refresh itself. A turn that edits files while the tab
  is open is shown only after the tab is opened again.
- A chat without a recorded start commit compares against `HEAD`, so its Changes
  view empties after a commit. Only chats created by the desktop app (or another
  client that records a baseline) keep committed work visible.
