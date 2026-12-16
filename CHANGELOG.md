# Changelog

Notable user-facing changes are recorded here. This is a release summary, not
a replacement for the commit history.

## Unreleased

## 0.7.0 stable - 2026-12-16

### Added

- Zest updates itself. When a newer release is out, a row above your profile
  offers it; Update downloads the installer, checks its SHA256 against the
  release, installs, and restarts Zest. The per-machine MSI asks Windows for
  permission. On Linux the AppImage replaces itself, and the .deb and .rpm ask
  for your password and install through apt, dnf, zypper or rpm. The check is
  one anonymous request to GitHub, at launch and every 12 hours.
- Auto on an OpenAI-compatible provider such as DeepSeek now works like
  Claude's Auto: the chat's model reviews each command or browser action that
  would ask, runs the safe steps toward what you asked without a card, and still
  asks about deletions, uploads, credentials, system settings, logins and
  router changes. If the review fails or is unsure, you get the card as before.
- On Windows the Zest Browser shows inside the Zest window, in a Browser tab
  beside the chat, instead of a window of its own. It opens there when the
  agent starts browsing, and you can click and type in it.
- Web links in a chat open in the Zest Browser; Ctrl+click opens them in your
  own browser. Pointing at a link shows where it goes.
- The Zest Browser has back, forward, reload, an address field that also
  searches, copy link and open in your browser. Links that open a new tab load
  in the same browser, and the right-click menu works.

### Changed

- The background image is built in: Customize > Appearance > Background image,
  with the same looks. It no longer needs the Wallpaper add-on, and a picture
  set with the add-on carries over.
- The sidebar is narrower (224 px), and the chat keeps at least 420 px beside
  the Workbench, so the composer and the browser both have room.

### Fixed

- Dragging files or images from the file explorer onto a chat attaches them,
  as the attach button does. Before, the drop did nothing.
- Zest's taskbar icon stays after an upgrade. The MSI's shortcuts kept their
  icon in a folder the next release deleted, so a pinned Zest showed a blank
  page. Both installers now tag their shortcuts with the ID Zest's windows use,
  and the MSI's shortcuts take their icon from the installed app. A pin that
  is already blank needs to be unpinned and pinned again once.
- A long question from the model wraps inside its card. It ran past the
  card's edge on one line, and so could a long choice.
- A running turn folds its finished steps behind one "N steps" row as it
  goes. A turn that ran 30 commands showed 30 rows until it ended.
- On Windows, accented letters in command output read correctly. `ipconfig` on
  a Spanish Windows showed "Configuraci�n"; it now shows "Configuración". Output from
  programs that write in the ANSI code page, such as `chcp`, reads right too.
- Command and browser steps in a chat say what they did. A command's row
  showed `cwd: C:\Users\...` and its whole output on one line; it now shows the
  command. A browser step showed the clicked element as JSON, and each page
  read showed "sensitive content (hidden)"; they now read "Clicked “LAN”" and
  "Read the page". An approved command opened onto an empty "DIFF" box; it
  now shows its output.
- A chat with a pasted photo no longer compacts itself at the next message.
  Zest counted an image by its file size, so a 4 MB phone photo looked like a
  million tokens and filled a 1M window such as DeepSeek's. An image now counts
  about what a model reads from it.

## 0.6.0 stable - 2026-12-15

### Fixed

- Starting Zest on Windows no longer opens a console window. From the Start
  menu, a desktop shortcut or Explorer it showed one that stayed open beside
  Zest, and it could take the foreground from the app you were in before Zest
  opened.
- Codex CLI replies come sooner. Every message took about 7 s, and a chat's
  first one about 10; now a short reply takes about 3–4 s for a chat's first
  message and 2–3 s after that. Zest started Codex again for every message and
  reopened the chat's thread. It now keeps Codex running while the project is
  open, and starts it and opens the chat's thread when you open the chat.
- The model picker and the model chip say whether a model runs through the
  Codex CLI or your ChatGPT account. Both list the same GPT models, and the
  rows looked the same once their heading scrolled away.
- The project a window has open can be removed from Zest too. Its row in the
  sidebar has the same **Remove from Zest** button as the other projects; the
  window then opens your next recent project, or the start screen.
- Claude Code replies come sooner. A short reply took 7–9 s; in a timed run it
  now took 3.4 s for a chat's first message and 1.5 s for the next. Zest
  started Claude Code again for every message and had it reload the session.
  It now keeps Claude Code running for each open chat, and starts it when you
  open the chat.
- A Claude Code chat whose saved session is gone could still fail with
  "provider stdin failed: Broken pipe" instead of starting a new session, when
  the CLI exited before Zest sent the message.
- Customize > Models no longer shows **Sign in** for ChatGPT, the Codex CLI or
  Claude Code when you are already signed in.
- The wallpaper add-on is visible again in the desktop app. With a wallpaper
  set, the chat header and chat canvas are see-through over the image, with a
  scrim weighted per look, and their muted text and borders are lifted so they
  stay readable in light and dark themes. The sidebar stays as it is. Before, the image showed
  only in the header strip and the thin margins. With no wallpaper, nothing
  changes.

### Added

- Workbench > Activity can remove a project action. One written in
  `.zest/actions.toml` is deleted from it; a detected one (Cargo, npm, pytest,
  go) is hidden through a new `hidden` list in that file.
- Recent projects in the sidebar have a **Remove from Zest** button. It takes
  the project out of Zest's list and leaves its folder and chats on disk.
- Workbench > Worktrees can delete a worktree chat. It asks first, refuses
  while the checkout has uncommitted changes, deletes the folder with the chats
  saved in it, and keeps the branch and its commits.
- Saved split views in the sidebar have a **Remove split view** button. Their
  chats stay in the list.
- Chats in the desktop sidebar have Pin and Delete buttons again, shown when
  you hover a row and always on the open chat. They work on any chat in the
  project without opening it. Delete asks first ("Delete chat?") and, like
  the header's Delete, is refused while that chat's turn runs.

## 0.5.0 stable - 2026-12-15

### Changed

- Fewer extra rounds per turn. The system prompt no longer orders the model to
  verify every edit, and on the Claude Opus 5 line Zest no longer sends its
  "run a check" reminder before a turn ends; other models still get it, once
  per turn, and a `/goal` round no longer re-arms it. Unfinished `todo_write`
  items hold a turn open only while a `/goal` is active.
- The advisor's "Consult on its own" (`[advisor] auto_review`) is now off unless
  you turn it on. The model is no longer told to consult before declaring a
  task done.
- The model is told its real limits: the step limit in the system prompt, and
  a delegated worker's or reviewer's time limits in its prompt.
- Delegated reviewers are told the acceptance checks already ran, and an
  unattended worker whose command was refused is told the run is unattended,
  not that a user said no.
- Codex's default model is now GPT-6.3 Astra, the Codex CLI's current default.
  It is offered on both Codex transports, with `ultra` effort. GPT-5.6 Sol and
  Terra leave the built-in list; the Codex CLI hides them and moves them to
  GPT-6.2 Sol and GPT-6.1 Terra.
- The starter config's DeepSeek example lists `deepseek-flash` and
  `deepseek-v4-pro`, the two ids DeepSeek's API currently names.
- Starting a CLI on Windows reads your `PATH` through the registry API
  instead of running `reg.exe` twice, which took about 35 ms per launch.

### Fixed

- Stop on a Codex or Claude Code turn asks the CLI to interrupt the turn
  instead of killing it, and the chat keeps the CLI's session, so the next
  message resumes it rather than replaying the transcript into a new one.
- A Codex turn finishes only on its own `turn/completed`. A Codex subagent
  that finished no longer ended the parent turn early or put its words into
  the answer.
- Every question in a Codex request is asked, each on its own card. Questions
  marked secret are not asked in the chat.
- Zest answers every request a CLI sends in the shape that CLI expects, so a
  CLI no longer waits on a request Zest does not handle.
- A Claude Code chat whose saved session is gone (deleted, expired, or made on
  another machine) starts a new session with the transcript instead of
  failing every turn.
- A line on a CLI's output that is not JSON, such as a wrapper's warning or an
  npm notice, no longer ends a Codex turn, and a line read in part before a
  timeout or Stop is kept.
- Claude Code turns end after a period of silence, not on a fixed 15-minute
  clock, and a CLI that does not finish starting within a minute says so.
- When a CLI refuses a request, exits, or ends a turn with an error, the chat
  shows the CLI's reason. A Codex CLI too old for a request is named with its
  version.
- Codex sign-in is read from the CLI (`account/read`) when it starts, so a
  signed-out Codex fails the turn with "run `codex login`" before a thread
  starts.
- Model discovery stops the whole Codex process tree when it ends, so no
  app-server is left running after a timeout.
- DeepSeek V4 Pro is no longer treated as taking images.

### Added

- Requests for the Claude Opus 5 line opt in to Anthropic's server-side
  refusal fallback (`fallbacks: "default"`): a request the safety classifiers
  decline is re-run on Anthropic's recommended fallback model.
- Task traces record why each agent-loop round ran (`trigger`) and how it
  ended (`stopReason`).

### Removed

- Cursor is no longer a provider: the `cursor_acp` kind, the Cursor row in
  Customize > Providers and `zest auth`, the Cursor model catalogue, the
  built-in Cursor delegation worker preset, and the `npm run acp:probe`
  script are gone. A `zest.toml` that still has a `kind = "cursor_acp"` entry
  loads with a notice that Cursor support was removed; the entry is skipped,
  and a `[default]` that named it falls back as if none were set. Chats saved
  on Cursor still open with their history, and can continue on another
  provider.

## 0.4.0 stable - 2026-12-09

### Added

- The Workbench opens beside the chat. Review the Changes diff one hunk at a
  time, then commit, push and open a pull request with text the chat's model
  drafts. Activity, Outline, Checkpoints and Jobs live there too.
- Project actions: Cargo, npm, pytest and Go checks are detected, more can be
  declared in `.zest/actions.toml`, and each runs as a job with a live log and
  Stop.
- Persistent worktree chats, rewinding a chat to a checkpoint in place,
  editing sent messages, deleting chats and marking them unread.
- Steering a running turn with Ctrl+Enter, `@file` autocomplete, file paste,
  prompt history and a command palette on Ctrl+K.
- Markdown images, Mermaid diagrams and math in the transcript.
- Provider setup, per-chat provider switching, a searchable model picker, MCP
  server management and the advisor choice in the desktop app.
- Toasts for finished jobs and for delegations that need you.
- `apply_patch` for atomic multi-file edits, `todo_write` checklists, and
  `/goal`, which keeps a turn working toward acceptance criteria, in the
  desktop and the CLI.
- Delegated native workers can run allowlisted verification commands.

### Changed

- Desktop project chats start in Auto: writes and allowlisted inspection and
  verification commands run without asking, other commands and secret files
  still ask. The mode is chosen under Customize > Models and saved per
  project.
- Claude Code and Cursor follow the chat's approval mode and secret guard, as
  Codex does. Codex in Auto uses its own workspace-write sandbox and no longer
  opens a console window per command on Windows.
- Provider model lists are updated and the Codex catalog is discovered.
- A turn survives provider hiccups instead of ending and losing its history.
  A request or stream that fails before any text reached you is retried with
  backoff (2 s doubling to 30 s, up to 10 tries, 15 when the provider is
  unreachable, a server's `retry-after` honored), shown as an activity row
  that Stop ends. A stream that breaks after text keeps the text and the model
  continues. This covers Anthropic, OpenAI-compatible endpoints and ChatGPT
  Codex.
- A failed or stopped turn keeps its completed work in the model's history,
  marked as interrupted, so the next message knows which files were changed.
- Malformed tool-call arguments go back to the model as an error for that call;
  unambiguous mistakes (stringified JSON, quoted numbers) are repaired.
- A response cut off at the output limit, an empty response, or an unknown
  stop reason is continued, up to three times in a row.
- `[tools] max_steps` (default 200, `0` = no limit) caps provider rounds per
  turn; at the limit the model summarizes without tools. The same tool called
  with identical input three rounds in a row asks whether to keep going.
- The conversation is compacted inside a turn when it nears the context window,
  and when the provider rejects a request as too long, including in the CLI.

### Fixed

- A stopped or failed turn in the desktop app keeps its completed work in the
  model's history, so the next message knows which tools already ran. The
  agent recorded it, but the desktop saved the history only after a turn that
  succeeded.

### Removed

- The Tauri desktop app and its React UI. The native GPUI app, which releases
  already shipped, is now the only desktop app and lives in `crates/desktop`.
  Installers keep the same package names, MSI upgrade code and executable name,
  so installed builds upgrade in place. The browser fixture UI, its Playwright
  tests and `zest-control` went with it; on Windows, `scripts/gpui-control.mjs`
  drives the native app instead.

## 0.3.0 stable - 2026-10-18

### Added

- `zest usage --tasks` lists the last 30 days of tasks: provider rounds,
  latency, request and tool errors, an API-equivalent cost estimate with its
  pricing coverage, and estimated prompt sections. Traces hold no prompt text,
  tool arguments or results, or project paths, stay on this machine, and expire
  after 30 days. They are off until you set `task_traces = true` under
  `[usage]`. Unknown usage and unpriced models are shown as gaps, never as
  zero.
- `[tools] mcp_discovery = true` offers MCP tools on demand through
  `mcp_discover_tools` and `mcp_call_tool` instead of sending every server's
  schemas with each request. See [docs/MCP.md](docs/MCP.md).

### Changed

- `read_file` pages to any line of a file, not only its first 256 KiB. A page
  is still capped at 256 KiB; its footer names the lines actually shown and the
  offset to continue from, and a single longer line is shown as a prefix.
- `grep` searches up to 8 MiB of each file instead of 256 KiB, names any file it
  cut, and clips long matching lines around the match.
- OpenAI-compatible requests retry when no response arrives within 2 minutes,
  or 10 minutes for a server on this machine or the local network, where a
  model may still be loading.
- With **Stream complete blocks** off, code blocks are syntax-coloured as they
  stream instead of after the stream pauses. Each chunk tokenizes only its new
  lines.
- The native Anthropic provider offers Claude Opus 5, Opus 5.5, Fable 5.1 and
  Sonnet 5 without a `models` list. Requests ask the API to drop, rather than
  reject, thinking blocks after Zest edits the history, which Opus 5.5 and
  Fable 5.1 enforce for accounts created from 2026-08-31.
- DeepSeek presets use `deepseek-flash` (V4.1 Flash). DeepSeek retired V4 Flash
  and routes `deepseek-v4-flash` to it, so existing configs keep working.
- Cursor's fallback model list, used before the CLI has been asked, names Claude
  Opus 5.5 and Grok 4.7.

### Fixed

- Two MCP tools whose names collapse to the same qualified name no longer make
  every request fail.
- A `usage.json` that cannot be parsed is renamed aside rather than overwritten
  by the next save.
- Syntax highlighting in the desktop app on Windows is about 3x faster for a
  code block in a reply whose prose contains an em dash or another character
  outside Latin-1.

## 0.2.1 beta - 2026-09-10

### Added

- `/btw [question]` opens a temporary side conversation using the main chat's
  completed context, with follow-ups and independent cancellation. Close the
  desktop panel with Esc, or use `/back` in the terminal, to return without
  adding the side exchange to the main history.
- `zest serve --project PATH`, a windowless coordinator daemon with authenticated
  loopback MCP. Default policy is gated: create, then `delegation_approve` and
  `delegation_apply` after confirmation. `--policy trusted` lets a token holder
  run a card through worker, review, and apply without those extra calls.
  `--init` creates a missing directory, `git init`, and an empty HEAD commit so
  a bot can serve a project that does not exist yet. See
  [docs/SERVE.md](docs/SERVE.md).
- Standalone `zest` CLI artifacts on Linux and Windows releases, so a VM does
  not need the WebKit desktop bundle.
- Enabled MCP servers are slash commands. `/haiku` (or any server id) tells the
  model to use that server for the rest of the message, and the composer list
  matches by prefix the same way skills already did.
- Customize always shows GitHub as the starter MCP. Turn it on and paste a
  personal access token; fresh installs already have the official remote entry
  waiting, off.

### Changed

- A Claude Code chat keeps one CLI session for its whole life. The first turn
  sends the operating context and the transcript; every turn after it resumes
  that session and sends only the new message. Changing model opens a fresh
  session rather than answering from a conversation the new model never had.
- Claude Code runs with an effort selector (`low` through `max`), which the CLI
  has accepted for some time and Zest was still declaring unsupported. Haiku is
  the exception and keeps no selector, because it rejects the flag. `fable` is
  now offered alongside `sonnet`, `opus`, and `haiku`.
- Claude Code is narrowed to the tools that mean something inside a Zest turn.
  Cron, scheduled wakeups, remote triggers, push notifications, cross-session
  messages, its own git worktrees, and multi-agent workflows are out of scope.
  Its subagents stay in: they run in the same session, the same tool scope, and
  behind the same approval card. This is a scope boundary, not an auto-approval
  list, so nothing gained the right to run unasked.
- Claude Code's permission mode now means what it says. Every configured value
  except `plan` used to be silently rewritten, because the modes that existed
  then approved edits before Zest was consulted. The default is `auto`, which
  approves routine work and still refers everything else to the approval card;
  `manual`, `accept_edits`, `plan`, `dont_ask`, and `bypass_permissions` are
  passed through. A new `disallowed_tools` list takes more away when a project
  wants it. Verified against Claude Code CLI 2.1.220.
- Claude Code tool rows carry the tool's real name and target, such as
  `Read src/provider/mod.rs`, instead of `External tool`. A completed edit
  reports the file it changed, and a subagent reports progress on the row of the
  `Task` that started it.
- Hovering a dash on the chat turn rail lengthens the mark and shows that
  turn's preview beside it.
- The README states what Zest does and drops the "what it is not" asides.
- Clicking a pull-request chip opens the review pane on that patch. Cmd/Ctrl-click,
  Shift-click, or middle-click still opens the host page.
- The desktop app icon is a rounded dark tile with transparent corners, so
  Windows shows a rounded square instead of a sharp black box. The chameleon
  used to sit on a full-bleed square.
- An empty chat is just the composer. The centered paragraph and Plan /
  Explain / Review / commands / Open folder chips repeated the placeholder
  and made a project chat look like onboarding.
- The native title bar follows the selected colour theme. Windows 11 tints
  the caption, text, and border; other platforms switch light/dark chrome.

### Removed

- The bundled CLIProxyAPI sidecar, and with it about 349 MiB from the desktop
  installer. Codex and Claude subscriptions are now reached through their own
  CLIs (`codex`, `claude`) instead of a local translating proxy. Zest bundles
  no third-party executable and starts no background server.
- The `kind = "gateway"` provider entry, and the `ZEST_BASE_URL` /
  `ZEST_GATEWAY_KEY` environment override that built one.

### Fixed

- Reviewers that wrap the verdict in prose, a markdown fence, or code samples
  before the JSON still count as a parseable report. DeepSeek-style
  "here is JSON" replies no longer block apply when the object itself is valid.
- Opening a long chat shipped the whole transcript into the window. The
  first paint is now the last ten user turns; earlier turns load on scroll
  up. Search opens on the page that contains the match instead of the
  latest turns.

- Links in chat, including Wikimedia attributions and pull-request chips,
  open in the system browser. The webview used to swallow `target=_blank`.
- Pictures in assistant replies open a zoom overlay. Click the image, then
  use + / − or Ctrl/Cmd + wheel.

- A timed-out command on Windows could keep running after Zest stopped
  waiting. The process is now put in a job object so the whole tree dies.

- `~/.zest/env` is loaded next to `~/.zest/.env`, so a DeepSeek key kept in
  the undotted Linux file is visible to `zest auth` and the desktop.
- Debug desktop now points Vite and Tauri at `127.0.0.1:1420`, so a Linux
  `localhost` that resolves to IPv4 is not a white window.
- Clicking a project in the sidebar opens it, and a remembered last folder
  is restored on launch instead of leaving the main chat on No workspace.
- Grep in a folder that is not a git work tree no longer inherits a parent
  or global gitignore, and the walk no longer turns on git ignore rules
  just to skip them at match time.
- Linux CI and the release gate run `scripts/release-verify.sh` instead of
  requiring PowerShell. A failed `cargo test` now fails the script; the
  previous `if` wrapper swallowed the exit code.
- Spill pruning no longer depends on distinct filesystem mtimes, which
  made `an_over_budget_directory_is_pruned_oldest_first` flake on Linux.

- A failed Sign in with ChatGPT turn said only "The provider could not
  complete the request. Try again." The chat now shows ChatGPT's own error,
  or that the stream died, instead of that sentence.
- After ChatGPT tools ran, the next request could send an empty `call_id`.
  Argument deltas arrive under an item id; the real call id comes later.
  Those are now one tool, and a blank id is not sent back.
- A collapsed tool run no longer swaps in a warning icon or yellow "failed"
  text. The line stays the same muted summary, with +/− on edits only.
- Sign in with ChatGPT failed on Windows once the session JSON exceeded
  Credential Manager's 2560-character UTF-16 password cap. Oversized secrets
  are now split across entries and read back as one.
- Escape on Customize, Profile, or Usage cancelled a running turn. It now
  only closes the panel; Escape from the transcript still stops the turn.
- Tool rows flashed mid-turn as the list collapsed and then grew new cards
  under the fold. The group stays folded; later calls join it until you
  click. A cancelled tool no longer repeats "interrupted" as both the chip
  and the body.
- A narrow window squeezed the conversation into a ~300px column: the sidebar
  held its full width and the transcript kept the left gutter that exists only
  to clear the checkpoint rail. Below 768px the sidebar now collapses (restoring
  your own choice when the window grows again), the rail steps aside, and the
  transcript takes the width with even margins.
- The desktop system prompt began with a stray `\` on its own line, which the
  model read as content and the prompt preview showed verbatim. A `"\\` where
  every neighbouring block used `"\`.
- The default-instructions preview in the prompt editor rendered the whole base
  prompt, pushing the box you came to type in off the bottom of the page. It is
  now collapsed by default and scrolls when opened.
- The model picker could offer a different set of models than the provider
  actually accepted. An Anthropic entry with an explicit model showed one
  model in the picker and accepted two at runtime.
- A Codex turn that failed now reports why. "You've hit your usage limit… try
  again at <date>" used to be replaced by "The provider could not complete the
  request. Try again."
- MCP approval cards showed the model-facing `mcp__Haiku__manifest` name, an
  empty `{}` body, and a second "needs your approval" banner. They now ask
  "Run manifest on Haiku?" and skip an empty argument object.
- After a tool run collapsed to "Ran N lookups", later calls opened a new stack
  of cards under that line. They now stay inside the same collapsed group.
  Approvals still break out.
- Opening a new chat wrote an "Untitled chat" to history before anything was
  sent. Empty chats stay off the sidebar until you talk to the model.

### Changed

- Release desktop builds use thin LTO and strip symbols, so the shipped binary
  is smaller without dropping features.
- Switching ChatGPT sign-in or API-key providers keeps this chat. Switching
  to or from a vendor CLI copies the transcript so the original session stays
  put. `/model` opens the model picker, which lists every ready provider.
- MCP connections now use a generic access-token field, with advanced header
  mappings kept out of the main setup path.
- Provider construction moved behind a driver per `kind`
  ([ADR 0005](docs/adr/0005-provider-driver-spi.md)). One visible effect: a
  `codex_cli` provider under any id now gets the built-in Codex model list,
  where previously only an entry literally named `codex` did.
- An existing `kind = "gateway"` config still starts. On load, `codex` becomes
  `codex_cli` (keeping its model and effort lists) and `claude` becomes
  `claude_code` (its model list is dropped, because gateway model ids are not
  CLI aliases); anything else is skipped with a reason. A warning explains each
  change and **`zest.toml` is never rewritten**.
- Both subscription providers run their own agent loop, so Zest's file, shell,
  browser, and delegation tools are not registered on them. A migrated Codex
  provider therefore loses the tool layer it had through the gateway. Use an
  API-key provider (`anthropic`, `openai_compatible`) for Zest's own loop.
  See [ADR 0004](docs/adr/0004-remove-the-bundled-cliproxyapi-gateway.md).
- Claude Code now raises Zest approval cards, with a rendered diff for edits,
  instead of applying changes under `--permission-mode accept_edits`.

## 0.1.0 beta - 2026-08-13

### Added

- Customize panel (`Ctrl+Shift+,`, or Customize in the sidebar) holding MCP
  servers, skills, extras, this project's instructions, and keyboard shortcuts.
  Those last four moved out of Settings, which keeps User, Typography, Provider,
  CLI delegation, and Usage and links across. Customize opens in the
  transcript's place, so the sidebar and header stay put.
- Your profile moved from the chat header to the bottom of the sidebar, and the
  Profile and Usage pages now open inside the chat shell as well. The header is
  free to lead with the project instead of your name.
- A folder button in the chat header shows the active project in the operating
  system's file manager. Hidden for a chat with no project, since Zest's own
  free-chat store is not somewhere you put anything.
- Zest's own MCP servers, configured under `[mcp.<id>]` in `zest.toml` or from
  Customize > MCPs. This is separate from the existing `allow_mcp` switch, which
  lets a CLI use servers Zest never sees: a Claude Code or Codex parent runs its
  own agent loop and keeps using that path, while an API provider — an Anthropic
  key, or an OpenAI-compatible endpoint such as DeepSeek — previously had no way
  to reach an MCP server at all. Tools appear as `mcp__<server>__<tool>`, every
  call is approval-gated as an exec-risk tool, and a server process is started
  only when a chat calls one of its tools. `env_vars` names the environment
  variables a server may keep; values stay out of `zest.toml`.
- Windows-first Tauri desktop app and terminal front-end sharing one Rust core.
- Linux x64 packages for the beta release.
- Approval cards for file writes and shell commands, with diff previews.
- Bundled, pinned CLIProxyAPI sidecar with gateway verification and installer
  checksums.
- OS credential-manager setup for OpenAI-compatible API endpoints, including
  DeepSeek, OpenAI, and local servers; native Anthropic keeps its environment
  variable configuration.
- ACP/headless delegation to already-authenticated Claude Code and Gemini CLI
  workers, with isolated Git worktrees and approval boundaries.
- Workbench activity and outline views, forked conversations, checkpoints, and
  automatic context compaction.
- Usage screen (`Ctrl+Shift+U`, or "Full report" on the profile) with a 7/30/90
  day window, daily spend stacked by provider, and a per-model breakdown.
- Local price book at `<data dir>/zest/prices.toml`, seeded once and never
  rewritten by Zest. Models with no rate are reported as unpriced rather than
  free.
- Usage read back from Claude Code's and Codex's on-disk transcripts, so turns
  run in those CLIs directly are counted even though Zest never sent them.
- JSONL/headless protocol for editor and CI integrations.
- Optional plugins, personal skills, free chats, workspace folders, and
  project-scoped conversations.

### Notes

- Cost figures are estimates at list API rates, not a bill. Zest has no billing
  relationship with any provider, and a subscription does not charge at these
  rates.
- Provider quota is shown only when the provider reports it. Local usage is not
  a subscription balance, and Zest never invents a remaining number.
- Refreshing rates is an unauthenticated GET of one public file. Nothing about
  your usage is sent anywhere, and transcripts are only ever read from disk.
- Official packages do not include optional plugins. Install add-ons separately
  from a trusted source and review their permissions.

### Beta limitations

- Windows and Linux x64 are the packaged targets. macOS and ARM packages are
  not part of this beta release.
- Approved shell commands are not OS-sandboxed.
- Provider usage may be estimated or unavailable when an endpoint does not
  report token counts or quota.
- Configuration and headless protocol details may change before 1.0.
