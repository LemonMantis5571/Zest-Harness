---
title: Workbench panel
summary: Project tools beside the chat, or on their own page, with Activity, Outline, Changes, Files, Jobs, Checkpoints, Delegation, and Worktrees tabs, including checkpoint forks and rewind and a read-only file browser.
paths:
  - crates/desktop/src/workspace.rs
  - crates/desktop/src/workspace/chrome.rs
  - crates/desktop/src/workspace/dock.rs
  - crates/desktop/src/workspace_files.rs
  - crates/desktop/src/workspace/activity.rs
tests:
  - crates/desktop/src/workspace_test.rs
verify:
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- workspace_files::
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- workspace::
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- workspace::activity::
  - npm run gpui:test
---

# Workbench panel

## Behavior
- The **Workbench** button in the chat header (or Ctrl+Alt+B, or **Toggle
  Workbench** in the command palette) opens it beside the chat: a resizable
  panel on the right with the tool's name, an icon tab per tool, **Open as page**
  and **Close Workbench panel**. The chat stays usable next to it. The button
  closes it again, and reopens it on the tool shown last (Changes the first
  time). The panel is 520 px wide to start; dragging its left edge (or Left and
  Right on the focused edge, Home and End for the extremes, a double-click to
  reset) resizes it between 340 px and the width that leaves the chat 380 px.
- Things that point at the work open the panel instead of leaving the chat: the
  branch strip above the composer opens Changes, a file link in the transcript
  opens Files at that file, running a project action opens Jobs, and the header's
  pull request button opens Changes and drafts the commit.
- **Open as page** shows the same tool as a full page titled "Workbench" with
  text tabs; **Show beside chat** (or the Workbench button) moves it back. Moving
  between the two keeps what the tool shows, such as an open file. **Back to
  chat** or Esc leaves the page; Esc in the chat does not close the panel. Other
  pages (Settings, Profile and so on) hide the panel, and it comes back,
  reloaded, with the chat. Every window has a project, so it is available for
  every chat. Back and Forward in the sidebar step through Workbench pages, not
  the panel's tools.
- Tabs, in order: Activity, Outline, Changes, Files, Jobs, Checkpoints, Delegation, Worktrees. Each
  tab reads its data when it is opened; nothing refreshes while it stays open,
  except Jobs, Delegation and Worktrees, which redraw when their data changes
  whether they are a page or in the panel.
- Changes shows the active chat's Git changes since its start commit; see
  [workspace-changes-and-review](workspace-changes-and-review.md).
- Files is a read-only, shallow browser rooted at the project: directories first
  (shown with a trailing `/`), then files, max 400 entries per folder. Clicking a
  folder opens it, clicking a file shows its text, and **Up** goes back. A text
  preview is limited to 200000 bytes and then reads "Preview truncated (<n>
  bytes on disk)". A binary file shows "binary files do not have a text
  preview".
- The file browser hides `.git`, `.zest`, `target`, `node_modules`, `.venv`,
  `dist`, symlinks, and likely-secret files; asking for a sensitive file directly
  errors with "sensitive files are hidden from the workspace preview".
- No path can leave the project: `..`, absolute, and prefix components are
  refused before canonicalizing, and the canonical path must stay under the root.
- Jobs lists the active chat's background jobs with status indicators, live
  streaming output logs (`read_sync` refreshed on `JobEvent`), a Copy logs
  button, a **Stop** button for running jobs, and quick-run buttons for
  project actions.
- Checkpoints lists the active chat's checkpoints newest first, each with
  **Fork** (opens a new chat from that point) and **Rewind** (restores this chat
  to that point after a confirmation; see [threads-and-history](threads-and-history.md)). **Compact
  context** appears when the chat is idle and has agent history; it starts a
  compaction and returns to the chat. See
  [threads-and-history](threads-and-history.md).
- Delegation is the agent board for delegation jobs (create, approve, cancel,
  retry, apply); its behavior belongs to the delegation feature.
- Worktrees creates and lists worktree chats; see
  [worktree-chats](worktree-chats.md).
- Activity shows the session (provider, model and effort, with Working,
  Compacting or Ready), the chat's last 30 tool calls newest first (name, first
  line of the summary, status), configurable/auto-detected **Project actions**
  (`.zest/actions.toml`, `Cargo.toml`, `package.json`, `pyproject.toml`,
  `go.mod` — launching straight into Jobs with live logs and Stop), and
  **Run git whitespace check** (`git diff --check HEAD`). Each action has a
  **Remove <name>** button that asks first: an action written in
  `.zest/actions.toml` is deleted from it, and a detected one is hidden by adding
  its name to the file's `hidden` list (`jobs::remove_project_action`).
- Outline lists your prompts and the first line of each reply ("N tool calls" for a
  reply that only used tools). A row in Activity or Outline opens the chat at that
  message.
- The desktop app does not have the old subagent list, or jumping from a
  delegation job in the sidebar to its card.

## How it works
1. `chrome.rs` defines the tabs in `WORKBENCH` and draws the full page in
   `page_frame`. `dock.rs` draws the panel (`with_dock`, `dock_view`) when
   `Workspace::dock` is `Some(tool)` and the panel is `Panel::Chat`. The header
   button and `ToggleWorkbench` call `toggle_dock`; `open_dock` loads a tool
   beside the chat, `reveal_tool` shows one where the user already is, and
   `shows(panel)` is true for a tool on its page or in the panel. Esc is the
   `ClosePanel` action, which returns a page to `Panel::Chat`.
2. `Workspace::load_panel` (`crates/desktop/src/workspace.rs`), called by
   `page` and `open_dock`, loads each tab:
   Changes spawns `workspace_changes::inspect`, Files calls `browse`, Jobs reads
   `JobRegistry::list(Some(thread))`, Delegation calls `load_board`, and
   Worktrees calls `load_worktrees`. `panel_body_for(panel, id)` draws the
   result in either place. Each load
   bumps `report_epoch`, and a result for an older epoch is dropped.
3. `browse` runs `workspace_files::list` or `read` on the background executor
   (`resolve_path`, `contains_noise_directory`, `is_sensitive_path`,
   `decode_preview`).
4. A checkpoint button calls `Workspace::fork(Some(id))`; Compact context sends
   `Cmd::Compact` to the chat's command channel.

## Verify
`workspace_files::` tests cover parent paths, ordering and hidden folders, and
truncation at the byte limit and at a UTF-8 boundary. `npm run gpui:test` (and
the same scenario under `cargo test ... -- workspace::`) opens the Settings,
Search, Usage, Commands, Checkpoints and Jobs pages, forks from a checkpoint,
reads Changes before and after a commit, and in Files lists `demo.txt` and
previews its contents. It then moves Files beside the chat (the preview stays),
switches the panel to Jobs, hides it behind Settings and gets it back with the
chat, and toggles it closed and open on its last tool. `dock::tests` cover the
panel's width limits.

## Pitfalls
- The file browser's hidden-directory list (adds `.venv`, `dist`) differs from
  the agent tools' walk skip list (`.git`, `.zest`, `target`, `node_modules`).
- A UTF-8 character cut by the 200000-byte preview limit is trimmed rather than
  reported as binary; invalid UTF-8 elsewhere means "binary".
- The panel and the page share the same state (one `report`, one Files
  location), so only one of them is drawn at a time: the panel only with the
  chat. Moving between them must not reload, or Files loses its open file.
- Tabs share one `report` string and `report_epoch`. A new background load must
  check the epoch (and the panel) before writing, or a slow result from one tab
  can appear on another.
