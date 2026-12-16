---
title: App shell and desktop plumbing
summary: How the desktop process starts, which command-line modes it has, how it is stamped and packaged, and the core plumbing every feature shares.
paths:
  - crates/desktop/src/main.rs
  - crates/desktop/src/console.rs
  - crates/desktop/src/workspace.rs
  - crates/desktop/src/workspace/no_focus.rs
  - crates/desktop/src/web_window.rs
  - crates/desktop/src/scratch_dir.rs
  - crates/desktop/build.rs
  - crates/desktop/zest.rc
  - crates/core/src/lib.rs
  - crates/core/src/error.rs
  - crates/core/src/fsutil.rs
tests:
  - crates/desktop/src/workspace_test.rs
  - crates/desktop/tests/windows_subsystem.rs
verify:
  - cargo test -p zest-core --lib -- error::
  - cargo test -p zest-core --lib -- fsutil
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml
  - npm run gpui -- --help
---

# App shell and desktop plumbing

## Behavior
- `zest-desktop` opens one window per project. With `--project DIR` it opens that folder; with no arguments (or `--launcher`, which installers pass) it reopens the most recent project directly when one exists with a ready provider, and shows the onboarding picker only on first launch or when no provider is ready.
- `--demo` opens a temporary offline project with a built-in provider (see [offline demo mode](offline-fixture-mode.md)). `--selftest-workspace` runs the same project through the scripted workspace check that `npm run gpui:test` uses.
- Outside the demo, startup loads `.env`, `~/.zest/.env` and `~/.zest/env`, then creates `~/.zest/zest.toml` from the embedded starter config if it is missing. An existing config is never overwritten; a failure is printed and the window still opens.
- `--no-focus` is for automation such as `scripts/gpui-control.mjs`. The window opens without focus and the app does not bring itself forward. On Windows the window also opens behind the user's windows, and Windows never activates it: not when the window in front closes or minimizes, and not when it is clicked. UI Automation and `PrintWindow` still reach it, but the keyboard does not, so open the app without `--no-focus` to use it by hand.
- `--help` lists the workspace options. The rendering-spike modes (`--selftest`, `--selftest-queue`, `--bench`, `--scroll`, `--langs`, `--agent` and friends) still run the original stream fixtures and cannot be combined with `--project` or `--demo`.
- Notification clicks reopen the chat they belong to and bring its window forward.
- Keyboard shortcuts bound at startup: Ctrl+N new chat, Ctrl+K command palette, Ctrl+O open folder, Ctrl+\ toggle split, Ctrl+Shift+Enter zoom pane, Ctrl+Shift+H minimize pane, Escape close panel.
- On Windows Zest starts without a console window, however it is started: from a shortcut, Explorer, `Start-Process` or a terminal. Started from a terminal (`npm run dev`, `cargo run`), it still prints to that terminal, and Ctrl+C there stops it.
- On Windows the executable carries Zest's icon and the release version, which GPUI also uses for its window and taskbar icon.

## How it works
1. On Windows `main.rs` is built as a windowed program (`windows_subsystem = "windows"`, except in test builds, so `cargo test` keeps its output), so Windows opens no console for it. `main` first calls `console::attach_to_launching_terminal`: when stdout or stderr is a console handle, the terminal that started Zest handed it its console, and Zest joins it with `AttachConsole(ATTACH_PARENT_PROCESS)`. With no handles (a shortcut) or with handles to a file or pipe (`gpui-control`, CI), it joins nothing, so closing the terminal that ran `Start-Process` does not stop Zest.
2. `main.rs` then calls `web_window::dispatch()`. When the first argument names a browser, HTML-artifact or diagram/math helper mode, the same executable runs as an isolated web window process and exits. Otherwise `workspace::launch_if_requested()` parses the workspace options and returns `true` once the app has run. Only spike modes fall through to the old fixture code in `main.rs`.
3. `launch_if_requested` creates the temporary demo directory, loads the environment and user config, then starts the GPUI application from `theme::application()` with the fonts loaded, the app identity `dev.zest.app`, the notification handler and the key bindings, and opens the workspace window.
4. `--no-focus` sets `NO_FOCUS`. `open_project_window` and `launcher::launch_picker` then open the window with `focus: false`, which GPUI shows with `SW_SHOWNOACTIVATE`: not activated, but on top of the other windows. Before the first frame, `no_focus::keep_in_background` adds `WS_EX_NOACTIVATE` to the window and moves it to `HWND_BOTTOM`. A project that is already open is not brought forward either, because `activate_window` presses Alt in whichever app has the keyboard.
5. `build.rs` reads the version from the root `Cargo.toml` (`[workspace.package]`), passes it to the code as `ZEST_VERSION` (the desktop crate itself is `0.0.0`; [updates](updates.md) compares releases with it) and, on Windows, compiles `zest.rc` with `embed-resource` so the icon (`crates/desktop/icons/icon.ico`) and version resource are linked in.
6. Core plumbing shared by every feature: `crates/core/src/lib.rs` re-exports the headless API, `error.rs` defines `HarnessError` and its classifiers (`is_transient`, `is_auth_problem`, `is_context_limit`, `is_unreachable`, `provider_user_message`), and `fsutil.rs` provides `atomic_write` for all durable state.

## Verify
- `cargo test -p zest-core --lib -- error::` covers error classification, including that retries (`Exhausted`) keep the original classification.
- `cargo test --locked --release --manifest-path crates/desktop/Cargo.toml` runs the desktop unit tests and the GPUI workspace scenario.
- `npm run gpui -- --help` prints the workspace options without opening a window. That it prints at all shows a terminal still gets the output of the windowed program.
- `crates/desktop/tests/windows_subsystem.rs` reads the PE header of the built `zest-desktop.exe` and fails if it is a console program again.
- The desktop tests cover `--no-focus` on Windows (`a_no_focus_window_goes_behind_other_windows_and_cannot_be_activated`, on hidden windows). In a real window: `node scripts/gpui-control.mjs start`, then `send` and `click`; every reply has `foreground.kept: true` and `foreground.appInFront: false`.

## Pitfalls
- The desktop crate is a separate Cargo workspace. `cargo build` at the repository root does not build it; use `--manifest-path crates/desktop/Cargo.toml` or the `npm run gpui*` scripts.
- `build.rs` finds the version two directories up (`../../Cargo.toml`). Moving the crate means updating that path.
- Provider failures reach the transcript through `HarnessError::turn_message`, so raw HTTP bodies and internal stream diagnostics stay out of chat bubbles. `provider_user_message` only trusts `Stream` errors whose kind starts with `provider:`.
- `WS_EX_NOACTIVATE` stops Windows from activating the window on its own, but not an explicit request. UI Automation makes one by default: each action (Invoke, SetValue) first sets focus to its element, which brings Zest to the foreground, and keys the user is typing go to its composer. Automation clients must turn that off, as `gpui-control` does (see [ui-control-cli](ui-control-cli.md)).
- A child process that Zest starts without `.hide_console_window()` opens its own console window now that Zest has none to share; `every_spawn_hides_its_console_window` in `crates/core/src/process_job.rs` guards against that.
- Typed straight into `cmd.exe`, `zest-desktop.exe` returns the prompt at once and prints nothing, because cmd does not wait for a windowed program or hand it the console. Use `npm run dev` or `cargo run` to see its output.
- `scratch_dir.rs` is a `#[cfg(test)]` helper (`ScratchDir`, a self-deleting temp dir), not runtime code.
