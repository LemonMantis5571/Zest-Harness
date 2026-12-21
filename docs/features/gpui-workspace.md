---
title: Desktop app (GPUI)
summary: The native Zest window for Windows and Linux in crates/desktop. Open a project, run agent turns, review changes and delegations, and build installers.
paths:
  - crates/desktop/Cargo.toml
  - crates/desktop/Cargo.lock
  - crates/desktop/build.rs
  - crates/desktop/zest.rc
  - crates/desktop/src/**
  - crates/desktop/assets/**
  - crates/desktop/icons/**
  - crates/desktop/examples/workbench_io.rs
  - .github/workflows/gpui-windows.yml
  - scripts/check-desktop-accessibility.ps1
  - docs/gpui-spike/**
tests:
  - crates/desktop/src/workspace/board/selftest.rs
  - crates/desktop/src/workspace_test.rs
  - crates/desktop/src/selftest.rs
  - crates/desktop/src/selftest_trace.rs
verify:
  - npm run gpui:test
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml
---

# Desktop app (GPUI)

Zest's desktop app is a native [GPUI](https://github.com/zed-industries/zed) window in `crates/desktop`. That crate is its own Cargo workspace with its own `Cargo.lock`: GPUI is pinned to a Zed git revision, and its dependency tree must not constrain the CLI and core crates. The app reads Zest's provider configuration, project chat store and usage ledger through `zest-core`.

From this checkout, run `npm run dev` or `npm run gpui -- --project "D:\Code\MyProject"` to open a project. With no arguments, the window opens a folder picker. Building needs the Rust toolchain. On Windows it also needs MSVC and the Windows SDK shader compiler. On Linux it needs the packages that `.github/workflows/gpui-windows.yml` installs: GPUI's X11, Wayland and Vulkan headers, plus WebKitGTK 4.1 for the `wry` web views. [The rendering spike](../gpui-spike/FINDINGS.md) records why GPUI replaced the former Tauri and React app.

Run `npm run gpui -- --demo` for a temporary offline workspace. Send `Demo: write` to review an actual file-write request or `Demo: question` to answer a choice. Files and chats live in the temporary project for the duration of the demo.

## Native workflows

| Area | Available in the native window |
| --- | --- |
| Workspace and history | Open a project, start or rename chats, pin or delete any chat from its sidebar row, split the workspace and switch between independent sessions. Ctrl+K opens a command palette over actions, pages and chats; Search finds saved message text. A transcript result opens the matching message. |
| Agent conversation | Send, stream, stop, and reopen a conversation with saved provider context. Markdown, code, thinking, tool results, and provider activity render in the transcript. Follow-ups queue in order and can be edited or removed. After stop, error or reopen, use **Resume queued** to send the oldest pending input. |
| Files and interaction | Attach files or paste images, inspect proposed tool inputs, approve or deny individual requests and answer agent questions. The agent uses Zest's shared tools and approval policy. |
| Provider and commands | Choose a configured provider, model, effort and permission mode. The settings panel exposes supported sign-in flows. Use skills, MCP slash commands, plan mode and the independent `/btw` conversation. |
| Context and history | Fork a thread or checkpoint, inspect context usage, and compact agent history. The usage panel reads the shared ledger and can request provider quota. |
| Project inspection | Browse project files, preview bounded text content, read the Git diff, and inspect the current chat's background jobs and the project's saved delegations. Each new chat, including a split, records the project's current commit. Changes shows edits since that commit even after committing and reopening the chat. A legacy chat without a saved starting commit shows working tree changes. |
| Delegation | Create a scoped card, select worker and reviewer targets, approve dispatch, review acceptance evidence, page through the diff, then apply, cancel or prepare a retry. A blocked or failed card whose review never finished also offers Review again, which reviews the saved worker diff without a new worker run. The artifact buttons follow `ALLOWED_ARTIFACTS`, so the worker transcript and a failed worker's partial diff are readable too. Changes appear in the board while the worker and reviewer run. |

## Implementation and verification

`workspace.rs` owns navigation. Each open chat owns a `Root` view and its own command channel. `native.rs` sends work to the shared Rust agent on Tokio, checkpoints before turns and writes the transcript, provider history and run status. Each approval or question has an individual response channel. `side.rs` keeps side questions out of the main transcript.

The sidebar reads saved summaries in the background at startup and when opening Find chats. Turn events update the affected chat directly, and pinned chats appear first. Each saved chat's row shows Pin and Delete on hover (always on the open chat), drawn by `chat_row` in `workspace/chrome.rs`; Delete asks in a "Delete chat?" dialog first ([threads-and-history](threads-and-history.md)). Find chats uses the [shared local transcript index](threads-and-history.md), including for older histories over 8 MiB. A transcript result opens the answer's rendered row below that turn's reasoning and tool trace.

`npm run gpui:test` drives a native window, the real agent loop, the thread store and an offline provider in a temporary Git repository. Windows CI runs the same scenario in a GPUI test window through `cargo test`, including an approved edit that is committed and reviewed after reopening, then the delegation board's worker, reviewer and apply sequence. The original rendering fixtures remain available with `--selftest-queue` and `--agent --history=500`.

### Look and controls

`crates/desktop/src/theme.rs` holds the theme palettes, embeds the Geist font, and serves the Lucide icons in `crates/desktop/assets/icons`. To add an icon, install `lucide-react` without saving it, add the name to `crates/desktop/assets/generate-icons.mjs`, and run that script; it also regenerates `icons_generated.rs`. `ui.rs` has the shared controls. `workspace/chrome.rs` draws the 224 px sidebar (`theme::SIDEBAR_WIDTH`; back and forward, New chat, Search, Pull requests, Customize, the project's chats and the account row), the chat header and the page frame. Settings-type panels are tabs under Customize, and project tools (Browser, Changes, Files, Jobs, Checkpoints, Delegation, Worktrees) are tabs under Workbench, opened from the header. Chats sit in a rounded canvas with a centered 720 px transcript and the composer card, toolbar and status line below it. Finished replies have Copy and Download (save as Markdown). With changed lines since the chat's start commit, a strip above the composer shows the project, branch, +/- counts from `zest_core::workspace_changes::diff_stats` and any linked pull request; it hides during a turn, and dismissing it lasts until the counts change.

Customize also has a Chat view tab (Project tree or Compact list history, and "Stream complete blocks"), and the footer account row opens Your profile. The sidebar's Recent section lists chats started outside a project. In the Project tree view it also lists up to 8 recent projects from `known-workspaces.json` with their latest chats. Each has **New chat in <name>** and **Remove <name> from Zest** (`launcher::forget_recent_project`), which takes the project out of that list, and so out of the sidebar and the Pull requests page, hides it from Workbench > Worktrees when it is a Zest worktree, and leaves its folder and chats on disk. Opening it again brings it back. The project the window has open has the same **Remove <name> from Zest** button on its own row (`project-forget`, not in Quick chats or the offline demo). It takes the project out the same way (`launcher::forget_open_project`), then opens the most recent project left in the window, or the start screen when none is left, with a toast naming what was removed. Page tabs follow UI SDK's tabs behavior (only the selected tab is a tab stop; arrow keys, Home and End move selection and focus), and switches use its switch semantics. `node scripts/gpui-control.mjs` drives the app for agents (see [ui-control-cli](ui-control-cli.md)).

Customize > Appearance offers the Zest, Nights and Oceanic themes and these fonts: Geist and System UI always, Inter, Plus Jakarta Sans, JetBrains Mono and Fira Code when installed. A choice applies at once and is saved in `<config dir>/zest/gpui-appearance.json`. Code colors follow the theme's brightness for newly rendered messages; chats already on screen keep theirs until reopened.

The default source launcher, `npm run dev`, opens GPUI. Split right and Split down add independently running chats. A divider supports dragging, arrow keys, Home, End and double-click to reset. Single view keeps the split group in the sidebar so its chats and drafts can be reopened during the session.

Worktrees, Pull requests and Add-ons have native sidebar entries. Browser actions use a private system webview for each chat. HTML cards expose source and export, and on Windows they can open an isolated interactive document. Run `node docs/gpui-spike/benchmark/web-windows.mjs PATH_TO_BINARY` to drive the real web windows against a local fixture.

Buttons have accessible names. The composer exposes its text as AccessKit text runs with the caret and selection, so Windows UI Automation offers TextPattern as well as ValuePattern. Windows CI launches the demo and runs `scripts/check-desktop-accessibility.ps1 -Check` to fail on an unnamed button or an unreadable composer.

`npm run gpui:package` builds local x64 installers (MSI and NSIS on Windows, DEB, RPM and AppImage on Linux). The Linux AppImage uses the host GTK 3, WebKitGTK 4.1 and Vulkan runtime. Tagged releases ship these installers. `crates/desktop/build.rs` embeds Zest's icon and version into the Windows executable (`zest.rc`); GPUI also uses that icon for its windows.

### Testing pitfall

A test that opens a `Workspace` window ends with `quit_after_bridges_end` (`workspace_test.rs`), which closes the windows and keeps running the app for 2 s of real time before `quit`. Each chat's bridge task wakes the window from a Tokio thread when it ends, and if that happens while GPUI's test scheduler is shutting down the two deadlock. It hung the Linux job until #74, and again on 16 Dec 2026 in `sidebar_row_pins_and_deletes_a_chat_that_is_not_open`, which quit after a single `run_until_parked`: the Tokio task ends in real time, so one pass can finish before it does.

## History

`docs/gpui-spike/` keeps the rendering spike's findings and the [Windows desktop comparison](../gpui-spike/benchmark/README.md), which measured GPUI against the former WebView frontend on matched offline transcripts. Its WebView runner needed the removed React UI and no longer runs.

The Windows composer eye button opens [Computer use](computer-use.md) for the current chat.
