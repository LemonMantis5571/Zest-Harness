---
title: Computer use and voice
summary: Connect a Windows application or monitor to a chat using a 1:1 Rust port of Freefall's native capture, accessibility, input, safety-gate, instant-command, and streaming vision-planner architecture, with optional local dictation and spoken replies.
paths:
  - crates/core/src/computer/mod.rs
  - crates/core/src/computer/brain.rs
  - crates/core/src/computer/elements.rs
  - crates/core/src/computer/instant.rs
  - crates/core/src/computer/lines.rs
  - crates/core/src/computer/plan.rs
  - crates/core/src/computer/privacy.rs
  - crates/core/src/computer/prompt.rs
  - crates/core/src/computer/safety.rs
  - crates/core/src/tools/computer.rs
  - crates/core/src/tools/mod.rs
  - crates/core/src/tools/outcome.rs
  - crates/core/src/provider/openai_compatible.rs
  - crates/core/src/runtime.rs
  - crates/desktop/src/bridge.rs
  - crates/desktop/src/computer.rs
  - crates/desktop/src/computer.cs
  - crates/desktop/src/computer.xaml
  - crates/desktop/src/computer_win/mod.rs
  - crates/desktop/src/computer_win/ax.rs
  - crates/desktop/src/computer_win/capture.rs
  - crates/desktop/src/computer_win/frame.rs
  - crates/desktop/src/computer_win/hooks.rs
  - crates/desktop/src/computer_win/input.rs
  - crates/desktop/src/computer_win/jpeg.rs
  - crates/desktop/src/computer_win/keys.rs
  - crates/desktop/src/computer_win/probe.rs
  - crates/desktop/src/computer_win/winlist.rs
  - crates/desktop/src/native.rs
  - crates/desktop/src/native_view.rs
  - crates/desktop/src/main.rs
  - crates/desktop/src/interaction.rs
  - crates/desktop/src/workspace.rs
  - crates/desktop/src/workspace/chrome.rs
  - scripts/zest-uia.cs
  - scripts/setup-voice.ps1
  - scripts/zest_voice.py
verify:
  - cargo test -p zest-core --lib -- computer::
  - cargo test -p zest-core --lib -- tools::computer
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- computer
  - node --test scripts/gpui-control.test.mjs
---

# Computer use and voice

Zest's Windows computer-use engine is a native Rust 1:1 port of the [Freefall](https://github.com/walidboulanouar/freefall) architecture (MIT license), combining `Windows.Graphics.Capture` + WIC JPEG, single-RPC cached UI Automation, `SendInput` / `PostMessageW` input, `WH_KEYBOARD_LL` + `WH_MOUSE_LL` hooks, zero-LLM instant commands, and a line-by-line streaming vision planner.

## Try it on Windows

1. Use a chat with Zest-managed tools, such as a DeepSeek, Anthropic, or OpenAI API provider. Open the eye button **Computer use** next to Attach files between turns.
2. Choose **Window** for one app (Private mode) or **Monitor** for a full display. Minimized windows appear tagged `(minimized)` and can be connected in **Drive** mode, where the engine automatically runs `maximize` or `restore` before acting.
3. Pick a mode (**Watch**, **Guide**, **Background**, or **Drive**) and click **Connect live** or **Ask each time**.
   - **Connect live** authorizes routine observation and actions on the bound selection without per-action cards. Hard-denied destructive shell commands are always refused, and high-risk shortcuts (`Alt+F4`, `Ctrl+W`, `Ctrl+Q`, `Win+R`, `Shift+Delete`, `Ctrl+Enter`, Defender changes) still prompt for confirmation.
   - **Ask each time** routes every mutating action through Zest's approval card (in the bar or chat).
4. After connecting, the picker collapses to a compact floating bar. Type a command and press Enter, or hold **Ctrl+Space** to speak (or click the microphone).
   - Direct prompts from the floating bar execute straight through the **Freefall Brain** (instant commands in ~1–20 ms with zero LLM calls; vision tasks streaming command lines as each `\n` arrives) while recording activity and replies in the connected Zest chat transcript.
   - Messages sent from the main Zest coding chat can also invoke `computer(action="run", task="...")` or `computer(action="observe")` on the same native backend.
5. Press **Esc twice** within 1 second (or click the red stop button) to stop all automation immediately and release every held key and mouse button (`let_go`, returning any held mouse drag back to its press point first).

## Native Engine Architecture

- **Provider-independent Freefall Brain (`crates/core/src/computer/`):**
  - **Instant commands (`instant.rs`):** Zero-LLM matcher in English and Spanish (`scroll down/up`, `baja`/`sube`, `next/prev tab`, `zoom in/out`, `find`, `back`/`forward`/`reload`, `undo`/`redo`/`copy`/`paste`, `click`/`double click`/`right click`, `press <chord>`, `type <text>`, `open <app/url>`, `maximize`/`restore`, `again`/`otra vez`).
  - **Streaming line planner (`lines.rs`, `prompt.rs`, `brain.rs`):** Streams `TurnRequest` with `tools: []`, `thinking: false` (explicitly sending `"thinking": {"type": "disabled"}` for DeepSeek endpoints), and `max_tokens: 600`. Uses the `0–1000` grid (`CoordSpace::Norm1000`) for DeepSeek Flash, Gemini, Qwen-VL, and Holo models, and raw screenshot pixels for Claude/OpenAI. Each command line executes concurrently as soon as its newline arrives.
  - **Accessibility element table (`elements.rs`):** Prioritizes open menus/dialogs, enabled interactive controls, disabled controls, and readable text up to `#150` with `@cx,cy` centers in the model's coordinate space; drops password fields and subtrees.
  - **Safety gate & privacy (`safety.rs`, `privacy.rs`):** `EVENT_TAG = 0x05C7_D1FE`, Esc-twice `KillSwitch`, `InputArbiter` user-takeover detection, fail-closed `FrameGuard` bound to `(pid, start_time, hwnd)`, normalized Unix/Windows shell command hard denies, and Freefall's zero-latency offline button-risk check on `press #N` (confirming irreversible *Send/Delete/Pay/Checkout* controls even in `Connect live`, while allowing back-out buttons like *Cancel/Close*).
  - **ChangeGate & inspect (`brain.rs`, `frame.rs`):** Fast 64×36 luma thumbnail diff waits up to 1.5 s after mutations and returns immediately once the screen changes; `inspect X Y W H` or `inspect #N` attaches a zoomed JPEG crop on the next turn.
- **Native Windows Backend (`crates/desktop/src/computer_win/`):**
  - **Capture (`capture.rs`, `frame.rs`, `jpeg.rs`):** Persistent `Windows.Graphics.Capture` D3D11 frame pools pre-warmed on Connect + WIC JPEG (quality 0.7, max edge 1280), Private-mode per-window black-canvas compositing (never falling back to full monitor), and companion/excluded-window blackout masks.
  - **Cached UI Automation (`ax.rs`):** Single-RPC `ElementFromHandleBuildCache` (`TreeScope_Subtree`, max 3,000 nodes, depth 40, `AutoSetFocus = false`), Store/UWP `ApplicationFrameHost` → `CoreWindow` attribution (`winlist.rs`, `probe.rs`), File Explorer shell window filtering, password visibility detection (withholding screenshots when a password field is visible), and `Invoke`/`Toggle`/`Select`/`Expand`/`LegacyIAccessible`/`ValuePattern`/`SetFocus` actions.
  - **Input & Hooks (`input.rs`, `keys.rs`, `hooks.rs`):** Drive mode `SendInput` tagged with `EVENT_TAG`, 15 ms/char paced UTF-16 typing with live user-input and focus watch, layout-aware `VkKeyScanExW` chords, smooth interpolated multi-step drags for Electron/Chromium/React/HTML5 apps (including Discord), Background mode `PostMessageW`, and dedicated `WH_KEYBOARD_LL` + `WH_MOUSE_LL` hook thread.
- **Lightweight Companion UI & Voice (`crates/desktop/src/computer.cs`, `computer.xaml`):**
  - Pure WPF target picker, compact bar, approval card, click-through Guide overlays (`point`, `box`, `circle`, `arrow`, `clear`), local Faster-Whisper / whisper.cpp / Windows dictation, and optional `SpeechSynthesizer` read-aloud.

## Local voice

**Whisper** is selected automatically when Zest's local worker is installed. On Windows with Python and a local multilingual Faster Whisper model directory, run:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/setup-voice.ps1 -ModelDirectory "C:\path\to\model"
```

Use **Customize → Computer use** for the voice shortcut (`Ctrl+Space`, `Ctrl+F8`, or `Ctrl+F9`), Whisper, auto-send, and **Read replies aloud**. Settings persist in `%LOCALAPPDATA%\Zest\computer.json`. Set `ZEST_COMPUTER_EXCLUDE` to comma-separated process names without `.exe` to hide apps from the picker and mask them in Monitor mode.

## Attribution

Core protocol, command grammar, event planner, accessibility table, safety gate, instant commands, prompt structure, and Windows WGC/UIA/SendInput/hook architecture are adapted from [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) (MIT License).
