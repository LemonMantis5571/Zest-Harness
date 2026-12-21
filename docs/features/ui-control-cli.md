---
title: Desktop control CLI (gpui-control)
summary: One-line commands that launch the desktop app, drive it through UI Automation, and report its state and errors as JSON, so agents verify changes on Windows without writing throwaway scripts.
paths:
  - scripts/gpui-control.mjs
  - scripts/gpui-control.ps1
  - scripts/zest-uia.cs
tests:
  - scripts/gpui-control.test.mjs
verify:
  - node --test scripts/gpui-control.test.mjs
  - node scripts/gpui-control.mjs doctor
  - node scripts/gpui-control.mjs start
  - node scripts/gpui-control.mjs send "Demo: write"
  - node scripts/gpui-control.mjs stop
---

# Desktop control CLI (gpui-control)

## Behavior

- `node scripts/gpui-control.mjs <command>` (or `npm run gpui:control -- <command>`) prints JSON and exits 0 on success, 1 when the command failed, 2 for bad usage, 3 when no session is running.
- `doctor` reports the platform, whether the release binary is built (with the build command when it is not), and the running session.
- `start` launches the release build of `zest-desktop`: the offline `--demo` project unless `--project DIR` is given, and `--build` rebuilds first (it also builds when the binary is missing). The app runs with `--no-focus`, so its window opens behind the user's windows and never takes the foreground (see [app shell](app-shell.md)), and its output goes to a log under `<tmp>/zest-gpui-control/`. A second `start` reuses the running session.
- `inspect` returns the turn state, the transcript rows on screen (`messageCount`, `lastMessage`), the composer text and the page tabs; `messages` returns only the transcript rows on screen as screen readers hear them; `snapshot` lists every named control with its role and state.
- `click NAME [--nth N]` presses a button, tab, switch or radio by accessible name. `type TEXT [--into NAME]` puts text in the message box, or in the field whose accessible name is NAME (a settings form field, for example). `send TEXT [--timeout S]` types and sends, then waits until the reply finishes or an approval or question card appears. It returns in a chat of any length, also after the rows on screen stop growing. `wait-settle [--timeout S]` waits until no turn is running.
- Every action goes through UI Automation patterns (Invoke, SelectionItem, Toggle, ExpandCollapse, Value), never simulated keystrokes or mouse input, so nothing is typed into another window. Actions do not set focus first, so they leave the window in front where it is.
- Every command that reaches the window reports `foreground`: `kept` is true when the window in front never changed during the command, `changes` lists each window that came to the front (process, class, milliseconds into the command, and `app` when it belongs to Zest or a process Zest started), and `appInFront` says whether Zest's window covers the window in front. `start` watches from before the launch until 1.5 s after the window appears; `send`, `click` and `type` keep watching for 0.75 s after they finish. When Zest or its child took the foreground, the command fails (`ok: false`, exit 1). A change by any other app only sets `kept: false`, since the user may have switched windows.
- `errors [--clear]` lists panics and error lines from the app's log since start, or since the last `--clear`. Every reply also carries the newest of them under `newErrors`.
- `screenshot FILE` renders the app's window with `PrintWindow`, so other windows on top of Zest never appear in the image.
- `stop` ends the app and removes the session file.
- It is Windows-only. On Linux it says so and points to the desktop tests.

## How it works

1. `gpui-control.mjs` is the client. It keeps the session (process id, log path, arguments, error offset) in `<tmp>/zest-gpui-control/state.json`, launches the app detached with its output redirected to the log, and runs one `gpui-control.ps1` call per command. For `start` it runs the driver first, waits for its `watching` line, launches the app, and writes the app's process id to the driver's input.
2. `gpui-control.ps1` finds the app's main window by process id with `System.Windows.Automation`, walks its descendants, and implements each command: `Find-Named` matches controls by accessible name, `Activate` picks the pattern a control supports, `Get-Composer` reads and sets the message box through the Value pattern, and `Get-State` summarizes the window. It prints one JSON line, which the client parses. Reading uses the managed client. Actions go through `ZestUia`, which calls UI Automation's COM client (`CUIAutomation8`) with `IUIAutomation2::AutoSetFocus` off, finds the same element by its runtime id, and calls the pattern method through its vtable slot. The managed client cannot turn AutoSetFocus off, and by default every pattern method sets focus to its element first, which brings the element's window to the foreground. Before it looks for the window, it starts `ZestForeground`, a thread that polls `GetForegroundWindow` every 15 ms and records each new window with its process and parent process at once, since a window that is in front for a moment may be gone by the end. `Get-ForegroundReport` builds the `foreground` reply from it.
3. The transcript is a virtualized list, so UI Automation sees only the rows on screen: in a long chat `messageCount` stops at about 7. `send` therefore does not wait for the count to grow. `Test-TurnEnded` counts the turn as ended when no turn is running and either the last row changed or the turn was seen running. `gpui-control.test.mjs` dot-sources the driver to test that rule without a window. Dot-sourcing loads the functions and skips the commands.
4. The names it relies on come from the app's AccessKit tree: buttons, tabs, switches and the composer all carry accessible names (see [gpui-workspace](gpui-workspace.md)).

## Verify

- `node scripts/gpui-control.mjs start`, then `send "Demo: write"`: the reply stops at the approval card; `click "Allow once"` finishes the turn, and `errors` reports none.
- `inspect` after `click "Customize"` lists the Customize tabs.
- `send` 8 or more different messages in one chat: each returns `ok: true` in about 2 s, also after `messageCount` stops growing.
- With another app in front, `start`, `send "Demo: write"` and `click "Allow once"` each reply with `foreground.kept: true` and `foreground.appInFront: false`.

## Pitfalls

- It drives the release build in `crates/desktop/target/release`. After changing the app, pass `--build` or rebuild before `start`, or you test the old binary.
- A control without an accessible name cannot be clicked. Name new controls (the Windows CI accessibility check fails on unnamed buttons anyway).
- One session at a time per machine: the session file is not per checkout.
- `messageCount` and `messages` cover only the rows on screen, not the whole chat. Do not use them to count the turns in a chat.
- In about 1 of 36 sends, the press on Send was lost: the text stayed in the composer and no turn started. `send` then reports a timeout, and the reply's `composer` still holds the text. The cause is not known yet.
- Do not call pattern methods through `System.Windows.Automation` (`InvokePattern.Invoke`, `ValuePattern.SetValue` and the rest). They set focus first and bring Zest to the foreground even with `--no-focus`. That is how a key pressed in a game reached a Zest form field during `type --into`. Use `Invoke-Pattern` or `Set-Value`. If `foreground.changes` lists a console window (`CASCADIA_HOSTING_WINDOW_CLASS` or `ConsoleWindowClass`), a child process was started without `CREATE_NO_WINDOW`; see [shell commands and jobs](shell-commands-and-jobs.md).
- If you find yourself scripting the same interaction twice, add a command to both scripts instead.

## Computer use test

In an empty test project with a configured API model, run `computer-fixture`, `click "Computer use"`, then `computer-connect` through the same CLI. This selects only the session's disposable window in Background mode. `computer-screenshot FILE` captures the companion. Use `computer-send "PROMPT"` to send through the companion. Ask the model to copy the random challenge into Answer and click Apply using only the computer tool. Inspect each card with `computer-permission`. To decide in the bar, use `computer-permission "Allow once" PREVIEW` or `computer-permission Deny PREVIEW` with the exact preview string including newlines. A changed preview fails the command. `computer-state` reads the native controls independently. The field and Applied label must match the challenge. Stopping the app closes the fixture. This test uses provider quota.

Use `computer-voice` to check the shortcut, connection, auto-send, recognition state and whether a draft exists. It does not return the actual draft.

Before connecting, `computer-monitors` selects Monitor and reports the display choices without capturing any pixels. `computer-connect` switches back to Window for the fixture. After sending, `computer-answer` returns the visible reply from the floating companion.

The same fixture includes a drawing surface with two colored circles. Ask a vision model to click the coral circle, then drag from coral to blue using the screenshot. For the manual path, approve each operation separately. To test without any prompts, use `computer-connect-live` instead of `computer-connect`. Both commands select only the disposable fixture in Background mode. `computer-state` reports the actual client coordinates on mouse down and up, move count and whether the system pointer stayed in place between those events, and whether it was inside the pad at any sampled event. Keep the mouse still for that check.
