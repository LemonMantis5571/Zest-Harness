---
title: Local browser and web search
summary: The agent can drive a Zest browser window (open, read, click, type) behind approvals, and search the public web through DuckDuckGo without an API key.
paths:
  - crates/core/src/tools/browser_dom.rs
  - crates/desktop/src/browser_pane.rs
  - crates/desktop/src/web_content.rs
  - crates/desktop/src/web_window.rs
  - crates/desktop/src/workspace/browser_bar.rs
  - crates/core/src/tools/browser.rs
  - crates/core/src/tools/web_search.rs
verify:
  - cargo test -p zest-core --lib -- tools::browser
  - cargo test -p zest-core --lib -- tools::web_search
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- browser_pane:: pane_tests command_tests
---

# Local browser and web search

## Behavior
- `browser` actions: `open` (needs `url`), `snapshot`, `click` / `type` (need a
  `locator`; `type` needs `text`), `press` (needs `key`), `wait`.
- Only `http` and `https` URLs with a host are accepted, both in request
  validation and in the browser window; the window's navigation handler also
  blocks other schemes for redirects and link clicks.
- Locators are `css`, or `role` / `name` / `text` with optional `index`; at least
  one field is required. No coordinates are exposed.
- Risk per action: `open` and `wait` are Read (no prompt); `snapshot` is
  Sensitive (asks every time except in Bypass, result hidden from the UI summary
  and redacted from persisted history); `click`, `type`, `press` are Exec.
- Limits: URL 4096 chars, typed text 20000, snapshot text default 12000 chars
  (max 20000), up to 120 visible interactive elements, timeout default 8 s
  (max 30 s).
- The approval card for `type` names the locator, never the typed text.
- Each action's transcript row says what it did, from `BrowserRequest::row_summary`: "Opened <url>", "Read the page", "Clicked “<name or text>”", "Typed into “<name or text>”", "Pressed <key>", "Waited for ...". It never quotes the typed text or the page. A snapshot is Sensitive, and the agent shows a sensitive tool's own summary in place of "sensitive content (hidden)" when the tool gives one.
- The browser tool is parent-only: delegated workers never get it, and it is not
  registered when a CLI provider owns the agent loop.
- On Windows the browser shows inside Zest's window, in the Workbench's
  Browser tab beside the chat, as Claude's app does. When the agent starts a
  `browser` call in the chat you are on, the Workbench opens on that tab. The
  page is hidden while another tab, a page, another chat, a popover or the
  palette is showing, because the browser is a native window drawn above
  everything Zest draws; it comes back when the tab shows again. You can click
  and type in it, for example to sign in yourself. On Linux it keeps a window of
  its own and the tab says so.
- A web link in a chat reply opens in that chat's Zest Browser on a plain
  click (the Browser tab opens beside the chat on Windows), and in your own
  browser on Ctrl+click (Cmd+click on macOS). With the pointer on a link, the
  transcript's foot shows where it goes and what each click does, and the
  pointer becomes a hand. Links to project files still open in Files.
- The Browser tab has a toolbar: Back, Forward, Reload, the address, Copy link
  and Open in your browser, each with a name screen readers announce. The
  address shows on one line; clicking it (or Enter on it) edits it with the
  text selected. Enter opens what was typed: an address as is, `https://`
  added when it has no scheme (`http://` for localhost and 127.x), anything
  else as a DuckDuckGo search. Leaving the field without Enter puts the
  page's address back. "Loading…" shows while a page loads.
- In the page you can click, select, type, and copy and paste with the
  keyboard; the right-click menu (open, copy or save a link) works. A link or
  script that asks for a new tab or window opens in the same browser.
- Clicking anywhere on Zest's own controls gives Zest the keyboard back, and
  so does hiding the browser, so typing after using the page goes where you
  clicked.
- In the desktop app each chat has its own browser (on Linux a window, "Zest
  Browser", 1080 x 760), opened on the chat's first `open`. Any other action before that
  fails with "No browser page is open. Open a URL first." The window runs as a
  separate process with a throwaway profile: no devtools, no script access to
  the clipboard, every permission request denied, no new windows, no downloads.
  `open` replies once the page has finished loading.
- A failed or timed-out action ("Browser action timed out") closes that chat's
  browser window, so a late reply cannot be read as the answer to the next
  call; the next `open` starts a fresh window. Closing the window by hand has
  the same effect. The window also closes when its chat is dropped.
- `web_search` takes `query` (max 400 chars) and `max_results` (1-8, default 5),
  POSTs to `html.duckduckgo.com/html/` with a 15 s timeout, and returns
  numbered title / URL / snippet lines, or "No web results for: ...". It is Read
  risk and is also available to delegated workers.

## How it works
1. Each desktop `Chat` (`crates/desktop/src/native.rs`) holds an
   `Arc<web_content::Browser>` and passes it to `RuntimeBuilder::with_browser_adapter`.
2. runtime.rs calls `register_browser_tool` after cloning `worker_tools`, and
   appends `LOCAL_BROWSER_SYSTEM` to the parent's system prompt.
3. `BrowserTool::prepare` parses untrusted JSON with `BrowserRequest::from_value`
   (`deny_unknown_fields`, `validate`) and sets per-action risk and an approval
   preview (URL or `BrowserLocator::describe`).
4. `Browser::execute` (`web_content.rs`) serializes calls with a per-chat mutex
   (the agent may run Read-risk calls concurrently). On the first `open`,
   `Session::launch` starts the Zest executable with `--zest-browser-window`,
   a cleared environment (display, locale and packaged-library variables only),
   and home, app-data and temp variables pointed at a temporary profile, so
   provider tokens never reach the web process. Requests and replies are one JSON
   line each over the child's stdin and stdout (4 MiB per request, 2 MiB per
   reply). `wait` resends every 100 ms until the reply says `ready` (or `found`
   with a locator). The session is kept only after a complete, successful
   exchange. Lines to the child go through one writer task, so a placement can
   be sent while an action waits for its reply.
   On Windows the child also gets `ZEST_BROWSER_EMBED` and starts its window
   hidden. `Browser::place` sends `{"place": {host, x, y, width, height}}` or
   `{"place": null}` (no reply) when the placement changes, and a new child gets
   the current one as it starts. The Browser tab (`Workspace::browser_body` in
   `workspace.rs`) measures itself with a `canvas` every frame and places the
   active chat's browser there (`browser_pane::Place::new` turns logical pixels
   into physical ones, `host_of` gives the Zest window's handle);
   `hide_other_browsers` hides the rest at the start of each render.
   `Root` emits `ShowBrowser` on a `browser` ToolStart, and the workspace
   reveals the tab. A plain click on a chat link emits `OpenLink`
   (`Root::click_link` in `main.rs`), and `Workspace::open_in_browser`
   (`workspace/browser_bar.rs`) shows the tab and calls `Browser::open`.
   The toolbar's steps are `{"go": "back" | "forward" | "reload" | {"open":
   url}}` lines with no reply (`browser_pane::Go`), so a slow page never
   times the window out; `Browser::open` starts the window first when the
   chat has none. The child reports its page on stderr, one
   `{"page": {url?, title?, loading?}}` line each (`browser_pane::PageNote`);
   a task per window folds them into `Browser::page`, clears it when stderr
   closes, and bumps `web_content::page_changes`, which the workspace watches
   to redraw the tab. The tab's canvas also listens for mouse-downs and, after
   the event, calls `browser_pane::take_keyboard`.
5. In the child, `web_window::dispatch` (called first in `main.rs`) runs `run`:
   a tao window with a wry webview. `open` rebuilds the webview (`browse`) with
   a navigation handler that allows only external HTTP(S) URLs, a new-window
   handler that loads the URL in place, and page-load and title handlers that
   write the page notes (titles and addresses cut to 300 and 4096 characters).
   A `go` line loads, goes back or forward, or reloads in the same webview. Other actions evaluate the
   script from `zest_core::tools::browser_dom::page_action` and answer with
   `decode_eval_result`: `snapshot` collects `innerText` plus interactive
   elements, and the locator helpers serve click, type, press and wait. The
   child exits when its stdin closes or its window is closed. A placement
   (`web_window::read_command`) goes to `browser_pane::apply`: the first one
   makes the window a child of Zest's (`SetParent`, `WS_CHILD`), each one moves
   and shows it with `SetWindowPos`, and `null` hands the keyboard to Zest if
   the page has it, then hides it.
6. `WebSearch::run` -> `search_duckduckgo` -> `parse_ddg_html` (regex over the
   result HTML; `decode_ddg_href` unwraps `uddg=` redirect links).

## Verify
Unit tests cover request validation, risk mapping, preview redaction, locator
escaping in injected scripts, URL schemes, and DuckDuckGo HTML parsing. To drive
the real web window, build the desktop app and run `node
docs/gpui-spike/benchmark/web-windows.mjs PATH_TO_BINARY`: it opens a local
fixture page with `--zest-browser-window`, checks the `open` reply and that a
snapshot contains the page text, and checks that the window exits when its
input closes. On Windows it also opens an HTML document with
`--zest-artifact-window`.

To try it by hand: `npm run gpui -- --demo`, send `Demo: link`, click a link,
type an address, type in the page, then click the composer and type.

## Pitfalls
- Windows does not move keyboard focus out of a child window when you click
  its parent. Without `take_keyboard`, the composer draws a caret but the keys
  go to the page. Call it from a spawned task, not inside the mouse event:
  `SetFocus` makes Windows send Zest's window focus messages at once.
- Only the browser's stderr is read; any other child must keep it null or
  drain it, or a full pipe stalls it.
- A snapshot can contain an authenticated page; keep it Sensitive so it stays
  out of durable history and spill files.
- `type` sets the value through the native setter and dispatches `input` and
  `change`; `press Enter` also calls `form.requestSubmit()`.
- Keep the web process's environment cleared. It runs untrusted pages, so it
  must not inherit provider keys or the user's real profile directories.
- Because any failed action drops the session, a locator that does not match
  also closes the page. The agent has to `open` again before its next action.
- `web_search` scrapes DuckDuckGo's HTML; markup changes break parsing silently
  (it then reports no results rather than an error).
