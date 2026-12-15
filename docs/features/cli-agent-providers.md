---
title: CLI agent providers
summary: Use Claude Code, the Codex CLI, or Cursor as the main chat provider, with their own sign-in and agent loop and Zest's approval cards.
paths:
  - crates/core/src/provider/claude_aliases.rs
  - crates/core/src/provider/claude_cli_version.rs
  - crates/core/src/provider/claude_code.rs
  - crates/core/src/provider/claude_control.rs
  - crates/core/src/provider/claude_stream.rs
  - crates/core/src/provider/codex_app_server.rs
  - crates/core/src/provider/codex_models.rs
  - crates/core/src/provider/cursor_acp.rs
  - crates/core/src/provider/cursor_models.rs
  - crates/core/src/provider/session.rs
  - crates/core/src/provider/stream_contract.rs
  - crates/core/src/provider/turn_spec.rs
  - crates/core/src/secret_guard.rs
  - scripts/acp-probe.mjs
  - scripts/acp-timing-report.mjs
  - scripts/record-cli-traffic.mjs
verify:
  - cargo test -p zest-core --lib provider::claude_aliases
  - cargo test -p zest-core --lib provider::claude_cli_version
  - cargo test -p zest-core --lib provider::claude_code
  - cargo test -p zest-core --lib provider::claude_control
  - cargo test -p zest-core --lib provider::claude_stream
  - cargo test -p zest-core --lib provider::codex_app_server
  - cargo test -p zest-core --lib provider::codex_models
  - cargo test -p zest-core --lib provider::cursor_acp
  - cargo test -p zest-core --lib provider::cursor_models
  - cargo test -p zest-core --lib provider::stream_contract
  - cargo test -p zest-core --lib provider::turn_spec
  - cargo test -p zest-core --lib secret_guard
---

# CLI agent providers

The `Provider` trait and native API clients are in
[provider-runtime](provider-runtime.md). Enabling these providers and CLI
sign-in are in [providers-and-sign-in](providers-and-sign-in.md).

## Behavior
- Desktop chats accept complete `zest-html` assistant fences as offline interactive cards. These CLI-owned loops do not receive Zest's native screenshot-preview tools and must not claim automatic preview feedback. See [Interactive HTML artifacts](html-artifacts.md).

- Recorded CLI traffic is replayed in tests. `npm run cli:record -- codex --model <id> --out <file>`
  (`scripts/record-cli-traffic.mjs`) runs one short read-only, `ephemeral` Codex
  turn, sending Zest's requests in Zest's order (including the `account/read`
  sign-in check), and writes `{"expect":…}` / `{"send":…}` steps. Project,
  home and user names, emails and ids are scrubbed, every string in the
  `account/read` answer except the account's `type` becomes a placeholder, and
  `account/*`, `mcpServer/*` and `remoteControl/*` notifications are left out. The fixture CLI replays a `zest-replay.jsonl` it
  finds in its working directory. Requests outside the recording are answered
  "method not found", and recorded response ids are mapped to Zest's.
  `a_recorded_codex_turn_replays_into_an_answer_usage_and_a_thread` runs
  `crates/core/tests/fixtures/replay/codex-turn.jsonl` (codex-cli 0.172.0). Re-record
  after a Codex update. Cursor traffic is not recorded in this format yet.
- All three return `owns_agent_loop() = true`: the vendor CLI owns the session,
  model and tool loop, so Zest registers no local tools for them and never offers
  them as native delegated workers. Zest never reads their credentials.
- Claude Code (`claude_code`): runs `claude --print --output-format stream-json
  --input-format stream-json --permission-prompt-tool stdio`, prompt as a stdin
  JSON message. Tools are narrowed with `--tools` to `ZEST_TOOL_SCOPE` (never
  `--allowedTools`). `--permission-mode` follows the chat's approval mode
  (`permission_mode_for`): Manual runs `manual`, Accept edits `acceptEdits`,
  Plan `plan`, Auto `auto` and Bypass `bypassPermissions`, so a chat in Manual
  or Plan is not left to the `auto` classifier, which approves ordinary edits
  before Zest is asked. A turn with no approval host (delegated workers,
  maintenance) keeps the configured `permission_mode`; there the legacy
  `default` maps to `auto`. `--effort`
  is sent for explicit Haiku 5.5 as well as the larger models, but not legacy
  Haiku ids or the deployment-dependent `haiku` alias. A stored session is resumed with `--resume` only if
  it was created for the same model; `/btw` side turns use `--fork-session`.
- With `Task` in scope Claude Code also gets `--forward-subagent-text`, so
  subagent records (tagged `parent_tool_use_id`) reach the stream. They never
  join the answer or open rows of their own: the subagent's latest message or
  tool (`Agent <description>: Grep cacheKey in scripts`) and any failed tool
  show on the parent `Agent` row, which completes with its own title when its
  own result arrives. A subagent's successful edit still reports its file. The
  contract counts them as `assistant:subagent` and `user:subagent`.
- Claude Code models: with no `models` in the config, Zest offers only explicit
  ids (`BUILTIN_MODELS`: Opus 5.5, Fable 5.2, Sonnet 5.5, Haiku 5.5, Mythos 5.2,
  Fable 5.1) and the default is `claude-sonnet-5-5`. The CLI's bare aliases
  (`opus`, `sonnet`, `haiku`, `fable`, `mythos`) are no longer offered: the CLI
  resolves them to older models (on 2.1.220, `opus` ran as `claude-opus-5` and
  `haiku` as Haiku 4.5).
  An alias the config names is still offered and accepted. The model it ran
  as is read from `system:init` (`ClaudeNormalizer::model`), saved by
  `claude_aliases` to `<data dir>/zest/claude-code-aliases.json`, and sent as
  `ModelSpec.resolves_to` so the picker reads "opus → Opus 5". A remembered
  alias the catalogue no longer lists moves to its explicit successor
  (`Provider::successor_model`) instead of to the default. The same migration
  applies to an alias in `[default].model`; aliases explicitly offered by the
  provider configuration are kept. "Enable Claude
  Code" writes no `models` list, so the built-in catalogue applies.
- Claude Code CLI version: an explicit model the installed CLI is too old for
  is marked in the catalogue (`ModelSpec.needs_cli`: CLI name, minimum,
  installed version, `claude update`) and stays selectable; if the turn is
  refused anyway, the API's error reaches the chat as before. Minimums are
  `MIN_CLI_VERSIONS` beside `BUILTIN_MODELS` (Opus 5.5 2.1.280, Fable 5.1
  2.1.251); a model not listed there, an alias, or an unknown CLI version is
  never marked. Passive discovery never executes the configured command,
  including bare `claude`, and never reads CLI-version environment overrides.
  Only the exact bare default command `claude` is discovered, using absolute
  entries in the parent process's PATH (and its extension order on Windows).
  An empty or relative entry before the selected absolute candidate makes the
  version unknown without inspecting the current directory; later entries do not
  affect an already selected candidate. The first matching
  candidate decides the result: an opaque wrapper stays unknown even if a later
  PATH entry has readable metadata. Canonical npm `cli.js` links and an exact
  supported npm Windows `.cmd` launcher template (LF or CRLF) use a
  bounded regular `package.json` whose name is `@anthropic-ai/claude-code` and
  whose version is an exact release. Shell wrappers, altered launchers, and
  comments merely mentioning that package stay unknown; arbitrary shell syntax
  is not parsed. Evident native `claude/versions` layouts
  can supply the version from their canonical path. Windows standalone executables
  also use bounded version resources, requiring ProductName `Claude Code` and a
  valid fixed file-version record. Custom commands and explicit paths remain
  unknown. Unit fixtures can still `seed` a version to exercise the warning contract.
- A Claude Code error `result` with no `result` text is reported by its
  `errors` list (joined with "; "), or else by its `subtype`
  (`error_max_turns`: "it reached its turn limit"; `error_during_execution`;
  `error_max_budget_usd`; any other subtype named in brackets)
  (`error_result_reason` in `claude_stream.rs`). A `--resume` of a session the
  CLI no longer has arrives this way, as "No conversation found with session
  ID: …".
- `timeout_secs` (default 900) is a limit on silence for all three CLIs: the
  turn is stopped when the CLI prints nothing for that long, and a turn that
  keeps reporting has no overall limit. For Claude Code it used to be a clock
  on the whole turn, which stopped long turns still at work; the reader
  (`read_headless_with_session`) now waits up to `timeout_secs` for each line
  and says "The CLI printed nothing for N seconds, so Zest stopped the turn."
  Time spent waiting on an approval card is between reads and never counts.
- Every request a CLI sends gets an answer in its method's shape, because the
  CLI waits for one. Codex (`answer_server_request`):
  - `mcpServer/elicitation/request` is cancelled (`{"action":"cancel"}`), with
    a failed row naming the MCP server;
  - the pre-v2 `execCommandApproval` and `applyPatchApproval` are declined as
    `{"decision":{"denied":{"rejection":…}}}`;
  - `item/tool/call` fails with `success: false`;
  - anything else gets JSON-RPC error -32601 (`method_not_found`).

  Cursor answers -32601 for anything other than `session/request_permission`,
  `cursor/ask_question` and `cursor/create_plan`. Claude Code answers a
  `control_request` subtype other than `initialize` and `can_use_tool` with an
  error `control_response` (`unhandled_request_response`).
- A Codex `item/tool/requestUserInput` can hold several questions. Each one is
  asked on its own card, titled "(1/3) …" when there is more than one, and
  answered under its own id (`parse_question_requests`). A dismissed card
  ends the round, so the questions after it get no answer. A question marked
  `isSecret` is never put on a card, because the answer would stay in the
  chat transcript: it gets no answer and a failed row instead.
- A Stop on a Claude Code turn sends the `interrupt` control request
  (`ControlResponder::interrupt`, `stop_gracefully` in `external_agent.rs`).
  The runner then waits up to 10 s (`STOP_GRACE`) for the CLI's `result`,
  denying any tool request meanwhile with "The user stopped the turn."
  (`answer_unattended`). Then it closes stdin and gives the CLI 5 s to exit
  before killing it. A CLI that does not answer the interrupt is killed after
  the 10 s.
- After a user Stop, the agent keeps the CLI provider's session (`keeps_session_after` in `agent.rs`), and the next turn resumes the same Codex thread, Claude Code session or Cursor session. Any other failure still starts a fresh one.
- When Claude Code no longer has the saved session, `--resume` fails with "No conversation found with session ID: …" before the model runs (2.1.302 exits 1). `stream_turn` then runs once more without `--resume`, with the transcript in the prompt (`is_missing_session`), and shows a "restarted" row: "Started a new Claude Code session: the saved one was not found". The new session id is carried forward.
- Claude permission requests (`can_use_tool`) become Zest approval cards; every
  path that cannot reach a human answers deny. A file the user allows on a card
  is remembered for the turn, so the secret guard does not ask about it again.
- A Codex turn reads only its own notifications (`TurnScope`). It remembers
  the `threadId` and the turn id from `turn/start`, and records subagent
  threads from `thread/started` whose `parentThreadId` (or
  `source.subAgent.thread_spawn.parent_thread_id`) is this thread or one of
  its subagents. A subagent's items still show as activity rows, but its text,
  usage, errors and `turn/completed` are ignored. Anything from another thread
  or an earlier turn is ignored. Server requests (approvals, questions) are
  answered whatever thread sends them.
- Codex CLI (`codex_app_server`): JSON-RPC over `codex app-server --listen
  stdio://` (`initialize`, `thread/start|resume|fork`, `turn/start`), keeping a
- Codex CLI (`codex_app_server`): JSON-RPC over `codex app-server` on stdio,
  the default transport, started the same way for turns and model discovery
  (`APP_SERVER_ARGS`, no `--listen`) (`initialize`, `thread/start|resume|fork`, `turn/start`), keeping a
  warm app-server connection across turns and discarding/respawning on cancel or
  transport EOF. Zest supplies project guidance via `developerInstructions`
  warm app-server connection across turns and respawning after transport EOF.
  A Stop sends `turn/interrupt` (`interrupt_turn`) and waits up to 10 s
  (`INTERRUPT_GRACE`) for that turn's `turn/completed`. Meanwhile every
  request is answered as if nobody is there, so approvals are declined without
  a card. If the turn ends in time, the process is kept warm; otherwise it is
  killed. Zest supplies project guidance via `developerInstructions`
  (using `PROVIDER_OWNED_PARENT_SYSTEM`, never Claude Code wording) instead of
  overwriting Codex's native cached `baseInstructions`, and `JsonlProcess`
  drains child `stderr` to EOF while keeping only its last 64 KiB, so chatty
  MCP/CLI logs cannot back-pressure or stall the transport pipe. The sandbox
  follows the chat's approval mode (`launch_policy`): Bypass gets `never` +
  `workspace-write`; Auto and Accept edits get `on-request` + `workspace-write`,
  Codex's own Auto, so edits and builds inside the project run without a card;
  Manual and Plan stay `on-request` + read-only so every write asks. Hostless
  tool turns get `never` + `workspace-write`; hostless maintenance turns stay
  read-only. A command escalation Codex asks about is auto-approved in Auto when
  it is on the verification allowlist (`cargo test`, `npm test`, ...), also when
  Codex wraps it as `powershell -NoProfile -Command '...'`, `bash -lc '...'` or
  `cmd /c ...` (`unwrap_shell` in `tools/bash.rs`). "Allow for session" is
  remembered per command / per path. A decided card is closed with a
  `ToolCallResult` (`settle_card`), since no later Codex item reuses the
  approval id. Accessible Codex models are discovered via `model/list`
  (`codex_models`), cached 24 h in `<data dir>/zest/codex-models.json` and
  invalidated whenever the CLI binary changes on disk, falling back to
  `CODEX_KNOWN_MODELS`. The discovery app-server starts in a job (Windows) or
  its own process group (Unix), and `run_discovery` stops that whole tree when
  it answers or after 4 s, so the real `codex.exe` behind an npm shim does not
  outlive a timeout; upstream JSON error envelopes inside `error.message` are
  unwrapped to their human-readable `error.message`. Live tool items
  (`commandExecution`, `fileChange`, `mcpToolCall`, `webSearch`) open a
  human-readable `ProviderActivity` row on `item/started` and settle to `done` /
  `failed` on `item/completed`.
- In both bridges a file change to a likely secret (`.env`, keys) is `Sensitive`
  (`write_risk`), not `Write`, so Auto and Accept edits still ask, session
  grants (`AllowSession`) never cover it, and the card omits its diff
  (`risk_for` in `claude_control.rs`, the `item/fileChange` handler in
  `codex_app_server.rs`).
- Secret guard (`secret_guard.rs`): an agent that writes without asking Zest
  can write `.env`: Codex in its writable sandbox, Claude Code when its own
  classifier (`auto`, `acceptEdits`) approves the edit, and Cursor, which never
  asks before an edit. Before such a turn (any mode but Bypass; for Cursor only
  in `agent`) Zest snapshots the project's likely secret files
  (`is_sensitive_path`, at most 6 levels deep, 1 MiB each, build and dependency
  folders skipped). After the turn each changed, created or deleted secret is
  put to the session policy: allowed on a card during the turn or by the policy
  is kept, blocked is undone, and otherwise a card asks "Keep it?" with Deny
  restoring the file. A cancelled or failed turn undoes every change. Each
  outcome shows as a `secret-guard-N` activity row ("Kept: Claude Code changed
  .env" or "Undone: ...").
- Cursor (`cursor_acp`): `cursor-agent acp` over JSON-RPC. A chat in Plan runs
  Cursor's `plan` (`mode_for`, sent with `session/set_mode` whenever the warm
  session's mode differs); other chat modes keep the configured mode, because
  Cursor has no mode that asks before an edit. A decided command card is closed
  with a `ToolCallResult` (`settle_card`). Cursor asks permission
  only for shell commands; file edits are never gated, so `mode = "plan"` or
  `ask` is the only way to stop edits. Answers are always `allow-once` /
  `reject-once`, never `allow-always`. No host means deny.
- Codex's and Cursor's `initialize` handshake waits at most
  `CLI_STARTUP_LIMIT` (60 s, or `timeout_secs` if shorter) instead of the full
  `timeout_secs`, so a CLI that hangs while starting fails in a minute with
  "Codex did not finish starting within 60 seconds." (`cli_startup_error`).
  Everything after the handshake keeps `timeout_secs`.
  `ask` is the only way to stop edits. Answers pick the offered option whose ACP
  `kind` is `allow_once` / `reject_once` (`pick_option`), or, for an option
  with no `kind`, the id `allow-once` / `reject-once`. An `*_always` option is
  never picked, and with no match the request is answered `cancelled`, so no
  id Cursor did not offer is ever sent. No host means deny.
- Cursor models are discovered from `cursor-agent models`, cached 24 h in
  `<data dir>/zest/cursor-models.json`, falling back to the cache then
  `BUILTIN_MODELS`. Effort suffixes are split off into Zest's effort axis and
  rejoined by `wire_model`; `-fast` stays part of the model id. A configured
  `models` list is taken literally with no effort ladder.
- Cursor's fallback shortlist includes Composer 2.5, Opus 5.5, Fable 5.2,
  Sonnet 5.5, Haiku 5.5 Thinking, Mythos 5.2, Grok 4.7, GPT-6.1 Sol, GPT-6.2
  Astra, Gemini 4 Argon, Gemini 3.8 Flash, and Gemini 3.1 Pro. `none` is
  discovered as an effort, not a separate GPT model, and round-trips through
  fast variants. Composer and Gemini fallback choices have no invented effort
  control.
- A stored Cursor session that the warm process does not hold (after a restart, a model change, a Stop or another chat's turn) is loaded with `session/load` when `initialize` advertises `agentCapabilities.loadSession`. While it loads, the history Cursor replays is dropped (`TurnState::replaying`). The mode is then always set, and the prompt carries only the newest message. If the load fails, Zest opens `session/new` and replays the transcript as before, with a "restarted" row.
- Cursor reuses one warm process per provider while the wire model is unchanged;
  an error discards it. A Stop sends `session/cancel` (`cancel_prompt`) and
  waits up to 10 s (`CANCEL_GRACE`) for the prompt's own response,
  answering a permission request meanwhile with `cancelled`. If the prompt
  ends in time, the process and its session are kept; otherwise they are
  dropped. Side conversations get a separate `Ask`-mode
  instance so they do not evict the parent session.
- A CLI that stops mid-turn is named with its cause. When Codex's or Cursor's
  stdout ends before the protocol finished, `JsonlProcess::exited_error` waits
  up to 500 ms for the exit code and reports it with the last line of stderr
  that reads as an error (ANSI colour removed; stack frames, Node's version
  banner and Rust's backtrace hint skipped; at most 400 characters):
  "`codex` exited with code 3 before the turn finished: Error: ...". The error is
  tagged as provider text, so the chat shows it instead of a generic sentence,
  and Codex still treats it as a dead warm connection and respawns. A program
  that cannot be started at all (any of the three CLIs) says it is not
  installed or not on PATH and how to fix that.
- A request Codex or Cursor rejects is reported in the CLI's own words,
  tagged as provider text (`cli_failure` in `provider/mod.rs`): "Codex
  rejected `turn/start`: ..." or "Cursor rejected `session/new`: ...",
  clipped to 400 characters because Codex answers an unknown method with its
  whole method list. Cursor's sign-in hint and an empty Codex or Cursor answer
  are tagged the same way, so none of them turns into "Try again."
- Codex answers a method, field or value it does not know with -32600
  "Invalid request: unknown variant …" or "missing field …". That means Zest
  and the installed Codex are out of step, so the message leads with the
  version from `initialize`'s `userAgent` (`cli_version`) and says that
  updating the Codex CLI (or Zest) usually fixes it: "Codex 0.140.0 did not
  understand `turn/start` as Zest sent it, …". Zest refuses no version up
  front; no floor has been verified.
- How a Cursor turn ends is decided by `turn_ending` in `cursor_acp.rs`:
  - An answer that is only Cursor's lost-connection lines (`Error: ConnectError: [`, `Error: RetriableError:`, "Something went wrong communicating with the server") fails the turn with that text and is not saved as the reply.
  - `refusal` and `max_tokens` go to the agent loop, with or without text.
  - `max_turn_requests`, `cancelled` and any other stop end the turn with what Cursor wrote and a "stopped" row, instead of the loop asking for more on its own. With no text they fail with the same reason.
- Sign-in comes from the CLI, not only from Zest's start-up look at its files:
  - A fresh Codex app-server is asked `account/read` after `initialize`. `account: null` with `requiresOpenaiAuth: true` fails the turn before any thread starts: "Codex is not signed in. Run `codex login`, …" (`is_signed_out`). Only those two fields are read. An older Codex without the method goes on as before.
  - Any Cursor request answered with ACP's -32000 or "Authentication required" gives "Cursor is not signed in. Run `cursor-agent login`, …", on `session/prompt` and `session/load` too.
- Claude Code and Codex report token usage into `Completion.usage`; Cursor ACP
  carries none (`usage_available: false`). Claude Code rate-limit events become
  `Completion.limits`.

## How it works

1. `driver_for` builds `ClaudeCodeProvider`, `CodexAppServerProvider` or
   `CursorAcpProvider`; `auth_status` comes from `detect_claude_code`,
   `detect_codex_cli`, `detect_cursor_cli` (`auth.rs`).
2. Claude Code: `stream_turn` → `turn_spec::compose` (instructions, tool scope,
   delivery; transcript sent once, then carried by `--resume`) → `args` →
   `tools::external_agent::run_headless_command_streaming` with
   `ClaudePermissions` (a `ControlResponder` built on `claude_control`) and
   `ClaudeNormalizer` (`claude_stream.rs`, a `StreamNormalizer`).
3. `stream_contract.rs` checks each stream against `CLAUDE_CODE_CONTRACT` and
   reports Ok / Degraded / Violated (`report_stream_health`); drift is a report,
   not a failure.
4. Codex and Cursor spawn through `session::JsonlProcess` (piped stdio, bounded
   stderr, Windows job object, kill on drop) and pump `rpc_request`, answering
   every server-initiated request through `ProviderInteractionHost`.
   `JsonlProcess::next` skips stdout lines that are not JSON objects (a shim's
   warning, a blank line). It fails only after 100 such lines in a row
   (`MAX_STRAY_LINES`), and the error quotes the last one.
   `JsonlProcess::next_line` keeps the start of an unfinished line in the
   process (`partial`, filled through `fill_buf`). A read that times out or is
   cancelled loses no bytes, and the next read carries on from the same place.
   A line still growing past 64 MiB (`MAX_LINE_BYTES`) is a `line_too_long`
   error. A last line with no newline is still read.
5. Cursor timing: `ZEST_ACP_TIMING_FILE` makes `AcpTiming` append one JSON row
   per turn (no prompts or output); summarize with
   `node scripts/acp-timing-report.mjs <file>`. See
   [LATENCY_BENCHMARK.md](../LATENCY_BENCHMARK.md).

## Verify

- Unit tests above use recorded shapes and fake hosts; no CLI needed.
- `provider::claude_cli_version` exercises the production metadata lookup with
  disposable npm/native-layout files and rejects malformed or oversized metadata,
  earlier empty/relative PATH entries, misleading wrapper comments, and altered
  npm launchers. Its Windows-only ignored
  `installed_windows_resource_metadata` test accepts an absolute executable path
  in `ZEST_TEST_CLAUDE_EXE` and an expected exact release in
  `ZEST_TEST_CLAUDE_VERSION`. It reads that file's actual resources without
  executing it; this separate host check is not CI coverage of every installer.
- Live (spends account usage): `live_claude_code_session_survives_a_second_turn`
  and `live_cursor_latency` are ignored tests, e.g.
  `cargo test -p zest-core live_cursor_latency --lib -- --ignored --nocapture`.
- `npm run acp:probe` records Cursor ACP wire frames to
  `outputs/acp-probe/<stamp>.jsonl`; permissions are refused unless
  `ZEST_ACP_ALLOW=1`.

## Pitfalls

- Claude Code closes all pending permission requests when stdin closes; stdin
  must stay open until the turn's terminal event.
- `--input-format stream-json` ignores an argv prompt; the prompt must be the
  stdin message, and the `initialize` control request must be acknowledged.
- The CLI names the subagent tool `Task` in `--tools` but `Agent` in stream
  `tool_use` records.
- Codex `thread/start.sandbox` is kebab-case, `turn/start.sandboxPolicy.type` is
  camelCase.
- Cursor's `toolCallId` contains a newline; approval ids are Zest-minted instead.
- `CodexAppServerProvider::discover_models` has no caller today.
- Some explicit Claude ids need a newer Claude Code client, and the API says
  so in the turn's error. Checked on 2026-10-17 with 2.1.220: Sonnet 5.5 and
  Haiku 5.5 ran; Opus 5.5 was refused ("2.1.280 or newer is required") and
  so was Fable 5.1 (2.1.251). The official [model configuration](https://code.claude.com/docs/en/model-config)
  page names later releases (Sonnet 5.5 2.1.284, Haiku 5.5 2.1.293, Fable 5.1
  2.1.257), which the API did not enforce on 2.1.220. `MIN_CLI_VERSIONS` follows
  the API's refusals, so Sonnet and Haiku are not marked.
- The former automatic `--version` probe was removed. Project commands are
  untrusted during passive metadata discovery, and waiting for a wrapper's
  exit did not bound stdout collection when a descendant retained the pipe.
  There are now no probe children, reader threads, output joins, or inherited
  credentials to clean up. Metadata discovery never follows arbitrary wrapper
  instructions. Windows resources are read from an absolute canonical filename
  with [GetFileVersionInfoW](https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-getfileversioninfow)
  and [VerQueryValueW](https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-verqueryvaluew);
  returned subblock ranges and lengths are checked before reading them. Metadata
  is an advisory label, not executable authentication, and an unrecognized
  installation stays unknown.
- Cursor choices stay account-specific. Zest does not add API-only GPT ids to
  Cursor when `cursor-agent models` does not offer them. See Cursor's
  [model discovery command](https://cursor.com/docs/cli/reference/parameters).
