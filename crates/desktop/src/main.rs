// A console program gets a console window when it starts from a shortcut, Explorer or
// Start-Process, and that window can come in front of the user's app before Zest's does.
// Test builds stay console programs so `cargo test` shows their output.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod bridge;
mod console;
mod attachments;
mod workspace_files;
mod context_meter;
#[cfg(test)]
mod scratch_dir;
#[cfg(test)]
use scratch_dir::ScratchDir;
mod interaction;
#[cfg(windows)]
mod computer;
#[cfg(windows)]
mod computer_win;
mod native;
mod native_view;
mod side;
mod search;
mod plugins;
mod workspace;
mod composer;
mod md;
mod seed;
mod view;
mod wv;
mod updater;
mod browser_pane;
mod web_content;
mod web_window;
mod artifact;
mod visual;
mod icons_generated;
mod theme;
mod ui;

use bridge::{Bridge, Cmd, EvKind};
use composer::{Composer, ComposerEvent, CopySel};
use futures::StreamExt;
use gpui::prelude::*;
use gpui::*;
use md::Doc;
use native_view::ChatChanged;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};
use view::*;

#[derive(Default, Clone)]
struct Args {
    bench: bool,
    scroll: bool,
    selftest: bool,
    selftest_queue: bool,
    idle: bool,
    topmost: bool,
    webview: bool,
    a11y: bool,
    focus: bool,
    langs: bool,
    /// Agent-shaped history and turns: reasoning rows and tool rows between the messages.
    agent: bool,
    /// Start with every reasoning and tool row expanded (worst-case density for the scroll bench).
    open: bool,
    show: String,
    rate: u32,
    secs: u32,
    history: usize,
}

fn parse_args() -> Args {
    let mut a = Args { rate: 75, secs: 30, history: 500, ..Default::default() };
    for s in std::env::args().skip(1) {
        match s.as_str() {
            "--bench" => a.bench = true,
            "--scroll" => a.scroll = true,
            "--selftest" => a.selftest = true,
            "--selftest-queue" => {
                a.selftest = true;
                a.selftest_queue = true;
            }
            "--idle" => a.idle = true,
            "--topmost" => a.topmost = true,
            "--webview" => a.webview = true,
            "--a11y" => a.a11y = true,
            "--focus" => a.focus = true,
            "--langs" => a.langs = true,
            "--agent" => a.agent = true,
            "--open" => a.open = true,
            _ => {
                if let Some(v) = s.strip_prefix("--show=") {
                    a.show = v.to_string();
                    a.idle = true;
                } else if let Some(v) = s.strip_prefix("--rate=") {
                    a.rate = v.parse().unwrap_or(75)
                } else if let Some(v) = s.strip_prefix("--secs=") {
                    a.secs = v.parse().unwrap_or(30)
                } else if let Some(v) = s.strip_prefix("--history=") {
                    a.history = v.parse().unwrap_or(500)
                }
            }
        }
    }
    a
}

struct Msg {
    artifacts: Vec<artifact::Artifact>,
    user: bool,
    doc: Rc<Doc>,
    attachments: usize,
    /// Set for reasoning and tool rows; `doc` is then the row's body.
    trace: Option<Trace>,
    /// Folded away behind a "Worked for ..." row; rendered as nothing until it opens.
    hidden: bool,
    /// When a saved step started and finished (ms since the epoch), for its fold's duration.
    span: Option<(u64, u64)>,
}

impl Msg {
    fn user(text: &str, attachments: usize) -> Self {
        Msg { user: true, doc: Rc::new(Doc::plain(text)), attachments, trace: None, artifacts: Vec::new(), hidden: false, span: None }
    }
    fn assistant(doc: Doc) -> Self {
        Msg { user: false, doc: Rc::new(doc), attachments: 0, trace: None, artifacts: Vec::new(), hidden: false, span: None }
    }
    fn trace(trace: Trace, doc: Doc) -> Self {
        Msg { user: false, doc: Rc::new(doc), attachments: 0, trace: Some(trace), artifacts: Vec::new(), hidden: false, span: None }
    }
}

/// Body of a tool row: the diff when there is one, else the result text, as a fenced block.
/// An approved command keeps the empty diff its approval card had, so an empty
/// diff counts as none; it opened onto an empty "DIFF" box instead of the output.
fn tool_body(summary: &str, diff: Option<&str>) -> Doc {
    let (lang, body) = match diff.filter(|d| !d.trim().is_empty()) {
        Some(d) => ("diff", d),
        None => ("text", summary),
    };
    md::parse(&format!("```{lang}\n{body}\n```"))
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(120).collect()
}

#[derive(Default)]
struct Stats {
    parse_us: Vec<u64>,
    latency_us: Vec<u64>,
    tokens: usize,
    stream_started: Option<Instant>,
    snapshot0: Option<gpui::FrameDurationSnapshot>,
}

struct QueuedPrompt {
    id: usize,
    saved_id: Option<String>,
    text: String,
    images: usize,
    attachments: usize,
    steer: bool,
}

struct Root {
    artifact_source: Option<(usize, usize)>,
    native_start: Option<(usize, usize)>,
    native_text_rows: std::collections::HashMap<String, usize>,
    compacting: bool,
    native: Option<native::Chat>,
    cards: VecDeque<interaction::Card>,
    decision_input: Entity<Composer>,
    side_input: Entity<Composer>,
    side: side::Side,
    editing: Option<String>,
    queue_input: Entity<Composer>,
    note: String,
    session_label: String,
    files: Vec<zest_core::ThreadInputAttachment>,
    msgs: Vec<Msg>,
    list: ListState,
    shared: SharedRef,
    composer: Entity<Composer>,
    focus: FocusHandle,
    live: Option<usize>,
    live_text: String,
    /// Reserve the turn before sending to Tokio, including the gap before Start arrives.
    turn_active: bool,
    turn_started_at: Option<Instant>,
    turn_clock_task: Option<Task<()>>,
    stop_requested: bool,
    pending: VecDeque<QueuedPrompt>,
    next_prompt_id: usize,
    turns_done: usize,
    /// The reasoning row of the running turn: (row index, text so far, started).
    think: Option<(usize, String, Instant)>,
    /// Running tool rows of the turn: (call id, row index, started).
    tools: Vec<(String, usize, Instant)>,
    /// The fold row of the turn's current run of steps, pushed hidden before its first step.
    live_fold: Option<usize>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Cmd>,
    stats: Stats,
    args: Args,
    window: AnyWindowHandle,
    last_link: Option<String>,
    /// The web link under the pointer, shown at the transcript's foot.
    hover_link: Option<String>,
    /// Line counts since the chat's start commit, for the strip above the composer.
    git_stats: Option<zest_core::workspace_changes::GitDiffStats>,
    /// The checkout's current branch, for chats that have not recorded one.
    checkout_branch: Option<String>,
    /// The counts the user dismissed the branch strip at; it returns when they change.
    strip_hidden: Option<zest_core::workspace_changes::GitDiffStats>,
    /// Where the composer's model chip was last painted, so the model picker opens on it
    /// wherever the window has moved it since.
    pub model_chip: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// Cached project-relative `(path, is_dir)` entries for `@file` / `@folder` autocomplete.
    mention_paths: std::sync::Arc<Vec<(String, bool)>>,
    /// Highlighted index in the active `/slash` or `@mention` popup.
    popup_selected: usize,
    /// Composer text when the user pressed Esc to dismiss the popup (resets on next edit).
    popup_dismissed_text: Option<String>,
    /// Recently copied message index for brief checkmark feedback.
    copied_msg: Option<usize>,
}

fn pct(v: &mut Vec<u64>, p: f64) -> f64 {
    if v.is_empty() {
        return 0.;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p) as usize] as f64
}

impl Root {
    fn new(args: Args, bridge: Bridge, window: AnyWindowHandle, cx: &mut Context<Self>) -> Self {
        let t = Instant::now();
        let mut msgs = Vec::with_capacity(args.history);
        for i in 0..args.history {
            if args.agent {
                // One agent turn is six rows: user, reasoning, three tool calls, answer.
                msgs.push(match i % 6 {
                    0 => Msg::user(&seed::user_text(i), 0),
                    1 => Msg::trace(
                        Trace { kind: TraceKind::Thinking { live: false, secs: 2. + (i % 7) as f32 }, title: String::new(), open: false, user_toggled: false },
                        Doc::plain(&seed::think_text(i)),
                    ),
                    2..=4 => {
                        let t = seed::tool_seed(i);
                        let status = if t.is_error { ToolStatus::Error } else { ToolStatus::Ok };
                        Msg::trace(
                            Trace {
                                kind: TraceKind::Tool { name: t.name.to_string(), status, secs: t.delay_ms as f32 / 40. },
                                title: crate::view::summary_title(&t.summary),
                                open: false,
                                user_toggled: false,
                            },
                            tool_body(&t.summary, t.diff.as_deref()),
                        )
                    }
                    _ => Msg::assistant(md::parse(&seed::assistant_text(i))),
                });
            } else if i % 2 == 0 {
                msgs.push(Msg::user(&seed::user_text(i), 0));
            } else {
                msgs.push(Msg::assistant(md::parse(&seed::assistant_text(i))));
            }
        }
        if args.open {
            for t in msgs.iter_mut().filter_map(|m| m.trace.as_mut()) {
                t.open = true;
            }
        }
        println!("seed: {} messages parsed+highlighted in {:?}", msgs.len(), t.elapsed());

        let list = ListState::new(msgs.len(), ListAlignment::Top, px(800.));
        list.set_follow_mode(FollowMode::Tail);
        let composer = cx.new(Composer::new);
        let decision_input = cx.new(Composer::new);
        let queue_input = cx.new(Composer::new);
        queue_input.update(cx, |c, _| c.placeholder = "Edit queued message");
        cx.subscribe(&queue_input, |this, _, ev: &ComposerEvent, cx| {
            if let Some(id) = this.editing.take() {
                if let ComposerEvent::Send { text, .. } | ComposerEvent::Steer { text, .. } = ev {
                    if let Some(chat) = &this.native {
                        match chat.update_queued_input(&id, text) {
                            Ok(true) => { if let Some(p) = this.pending.iter_mut().find(|p| p.saved_id.as_ref() == Some(&id)) { p.text = text.clone(); } }
                            Ok(false) => {}
                            Err(e) => this.note = e.to_string(),
                        }
                    }
                }
                cx.notify();
            }
        }).detach();
        decision_input.update(cx, |c, _| c.placeholder = "Type an answer and press Enter");
        let side_input = cx.new(Composer::new);
        side_input.update(cx, |c, _| c.placeholder = "Ask a side question");
        cx.subscribe(&side_input, |this, _, ev: &ComposerEvent, cx| match ev {
            ComposerEvent::Send { text, .. } | ComposerEvent::Steer { text, .. } => this.ask_side(text, cx),
            ComposerEvent::Stop => this.side.cancel_current(),
            ComposerEvent::Navigate(_)
            | ComposerEvent::PasteFiles(_)
            | ComposerEvent::PopupNav(_)
            | ComposerEvent::PopupAccept
            | ComposerEvent::PopupDismiss => {}
        }).detach();
        cx.subscribe(&decision_input, |this, _, ev: &ComposerEvent, cx| {
            if let ComposerEvent::Send { text, .. } | ComposerEvent::Steer { text, .. } = ev {
                if !text.is_empty() && this.cards.front().is_some_and(|card| matches!(card.request, interaction::Request::Question { .. })) {
                    this.respond(interaction::Response::Answer(vec![text.clone()]), cx);
                }
            }
        }).detach();
        cx.observe(&composer, |this, _, cx| {
            this.sync_popup_state(cx);
        })
        .detach();
        cx.subscribe(&composer, |this, _, ev: &ComposerEvent, cx| match ev {
            ComposerEvent::Send { text, images } => {
                if this.native.is_some() {
                    this.submit_native(text, images, cx);
                } else {
                    this.send(text.clone(), images.len(), cx);
                }
            }
            ComposerEvent::Steer { text, images } => {
                if this.native.is_some() {
                    this.steer_native(text, images, cx);
                } else {
                    this.send(text.clone(), images.len(), cx);
                }
            }
            ComposerEvent::PasteFiles(paths) => {
                if this.native.is_some() {
                    this.attach_paths(paths.clone(), cx);
                }
            }
            ComposerEvent::PopupNav(delta) => this.step_popup_selection(*delta, cx),
            ComposerEvent::PopupAccept => this.accept_active_popup(cx),
            ComposerEvent::PopupDismiss => this.dismiss_active_popup(cx),
            ComposerEvent::Stop => this.stop(cx),
            ComposerEvent::Navigate(_) => {}
        })
        .detach();

        // Event pump: the receiver's waker is GPUI's foreground executor.
        let mut rx = bridge.rx.expect("rx");
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(e) = rx.try_recv() {
                    batch.push(e);
                }
                if this.update(cx, |root, cx| root.apply(batch, cx)).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |root, cx| {
                root.turn_active = false;
                root.turn_started_at = None;
                root.turn_clock_task = None;
                root.stop_requested = false;
                cx.notify();
            });
        })
        .detach();

        Self {
            native: None,
            native_start: None,
            native_text_rows: Default::default(),
            compacting: false,
            cards: VecDeque::new(),
            decision_input,
            side_input,
            side: side::Side::default(),
            queue_input,
            editing: None,
            note: String::new(),
            artifact_source: None,
            session_label: String::new(),
            files: Vec::new(),
            msgs,
            list,
            shared: Rc::new(RefCell::new(Shared::default())),
            composer,
            focus: cx.focus_handle(),
            live: None,
            live_text: String::new(),
            turn_active: false,
            turn_started_at: None,
            turn_clock_task: None,
            stop_requested: false,
            pending: VecDeque::new(),
            next_prompt_id: 0,
            turns_done: 0,
            think: None,
            tools: vec![],
            live_fold: None,
            cmd_tx: bridge.tx,
            stats: Stats::default(),
            args,
            window,
            last_link: None,
            hover_link: None,
            git_stats: None,
            checkout_branch: None,
            strip_hidden: None,
            model_chip: Default::default(),
            mention_paths: std::sync::Arc::new(Vec::new()),
            popup_selected: 0,
            popup_dismissed_text: None,
            copied_msg: None,
        }
    }

    fn push(&mut self, m: Msg) -> usize {
        let ix = self.msgs.len();
        self.msgs.push(m);
        self.list.splice(ix..ix, 1);
        ix
    }

    fn send(&mut self, text: String, images: usize, cx: &mut Context<Self>) {
        let start_now = !self.turn_active && self.pending.is_empty();
        let id = self.next_prompt_id;
        self.next_prompt_id += 1;
        self.pending.push_back(QueuedPrompt { id, text, images, attachments: images, saved_id: None, steer: false });
        if start_now {
            self.start_next();
        }
        cx.notify();
    }

    fn start_next(&mut self) {
        if self.turn_active {
            return;
        }
        let Some(prompt) = self.pending.front() else { return };
        let native_start = self.native.as_ref().map(|chat| (self.msgs.len(), chat.thread.lock().unwrap().messages.len()));
        let cmd = match &prompt.saved_id {
            Some(id) => Cmd::Run(id.clone()),
            None => Cmd::Reply { prompt: prompt.text.clone(), images: prompt.images, agent: self.args.agent },
        };
        if self.cmd_tx.send(cmd).is_err() {
            return;
        }
        let prompt = self.pending.pop_front().unwrap();
        if self.editing == prompt.saved_id { self.editing = None; }
        self.turn_active = true;
        self.turn_started_at = Some(Instant::now());
        self.native_start = native_start;
        self.push(Msg::user(&prompt.text, prompt.images));
        self.list.set_follow_mode(FollowMode::Tail);
    }

    #[cfg(windows)]
    pub(crate) fn start_computer_prompt(&mut self, text: &str) -> std::result::Result<(), String> {
        if self.turn_active {
            return Err("Finish the active turn first.".into());
        }
        let native_start = self
            .native
            .as_ref()
            .map(|chat| (self.msgs.len(), chat.thread.lock().unwrap().messages.len()));
        self.cmd_tx
            .send(Cmd::ComputerRun(text.to_string()))
            .map_err(|_| "Chat worker stopped.".to_string())?;
        self.turn_active = true;
        self.turn_started_at = Some(Instant::now());
        self.native_start = native_start;
        self.push(Msg::user(text, 0));
        self.list.set_follow_mode(FollowMode::Tail);
        Ok(())
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.turn_active && !self.stop_requested {
            #[cfg(windows)]
            if let Some(chat) = &self.native {
                chat.computer.close();
            }
            self.stop_requested = true;
            let _ = self.cmd_tx.send(Cmd::Cancel);
            cx.notify();
        }
    }

    fn apply(&mut self, batch: Vec<bridge::Ev>, cx: &mut Context<Self>) {
        let now = Instant::now();
        let mut dirty = false;
        for ev in batch {
            if self.native.is_none() {
                self.stats.latency_us.push(now.duration_since(ev.at).as_micros() as u64);
            }
            match ev.kind {
                EvKind::Notice(note) => { self.note = note; dirty = true; }
                EvKind::SessionInfo(info) => { self.session_label = info; dirty = true; }
                EvKind::Card(card) => {
                    let title = match card.request {
                        interaction::Request::Approval { .. } => workspace::ChatAttention::Approval,
                        interaction::Request::Question { .. } => workspace::ChatAttention::Question,
                    };
                    self.cards.push_back(card);
                    #[cfg(windows)]
                    self.sync_computer_card();
                    cx.emit(title);
                    dirty = true;
                }
                EvKind::Failure(message) => {
                    #[cfg(windows)]
                    if let Some(chat) = &self.native {
                        chat.computer
                            .progress("Request failed. See the error in Zest.");
                    }
                    self.note = message;
                    cx.emit(workspace::ChatAttention::Failed);
                    dirty = true;
                }
                EvKind::Activity { id, title, status } => {
                    self.update_activity(id, title, status);
                    dirty = true;
                }
                EvKind::SteerApplied { id, text } => {
                    self.pending.retain(|p| p.saved_id.as_deref() != Some(id.as_str()));
                    self.update_activity(
                        format!("steer/{id}"),
                        format!("Steered: {}", first_line(&text)),
                        "done".into(),
                    );
                    dirty = true;
                }
                EvKind::Start => {
                    // The answer row is pushed on the first text token, after any reasoning and tool rows.
                    self.turn_active = true;
                    self.turn_started_at.get_or_insert_with(Instant::now);
                    self.live = None;
                    self.think = None;
                    self.tools.clear();
                    self.live_fold = None;
                    self.live_text.clear();
                    #[cfg(windows)]
                    if let Some(chat) = &self.native {
                        chat.computer.progress("Thinking…");
                    }
                    self.stats.stream_started = Some(Instant::now());
                    self.stats.tokens = 0;
                    if self.native.is_none() {
                        self.stats.snapshot0 = self
                        .window
                        .update(cx, |_, w, _| w.frame_duration_snapshot())
                        .ok();
                    }
                }
                EvKind::Thinking(t) => {
                    if self.think.is_none() {
                        self.begin_step();
                        // Match pre-GPUI ThinkingReasoning: open while streaming, auto-fold when settled.
                        let row = Trace {
                            kind: TraceKind::Thinking { live: true, secs: 0. },
                            title: String::new(),
                            open: true,
                            user_toggled: false,
                        };
                        let ix = self.push(Msg::trace(row, Doc::default()));
                        self.think = Some((ix, String::new(), Instant::now()));
                    }
                    if let Some((ix, buf, _)) = self.think.as_mut() {
                        buf.push_str(&t);
                        // A collapsed row shows no body, so only an open one needs rebuilding per token.
                        if self.msgs[*ix].trace.as_ref().is_some_and(|tr| tr.open) {
                            self.msgs[*ix].doc = Rc::new(Doc::plain(buf));
                            self.list.remeasure_items(*ix..*ix + 1);
                        }
                    }
                    dirty = true;
                }
                EvKind::ToolStart { id, name } => {
                    #[cfg(windows)]
                    if name == "computer"
                        && let Some(chat) = &self.native
                    {
                        chat.computer.progress("Checking the screen…");
                    }
                    if name == "browser" && self.native.is_some() {
                        cx.emit(native_view::ShowBrowser);
                    }
                    self.finish_think();
                    self.begin_step();
                    let row = Trace {
                        kind: TraceKind::Tool { name, status: ToolStatus::Running, secs: 0. },
                        title: String::new(),
                        open: false,
                        user_toggled: false,
                    };
                    let ix = self.push(Msg::trace(row, Doc::default()));
                    self.tools.push((id, ix, Instant::now()));
                    dirty = true;
                }
                EvKind::ToolResult { id, summary, diff, is_error, artifact } => {
                    if let Some(pos) = self.tools.iter().position(|t| t.0 == id) {
                        let (_, ix, started) = self.tools.remove(pos);
                        let m = &mut self.msgs[ix];
                        m.artifacts.extend(artifact.map(crate::artifact::Artifact::Html));
                        m.doc = Rc::new(tool_body(&summary, diff.as_deref()));
                        if let Some(Trace { kind: TraceKind::Tool { status, secs, .. }, title, .. }) = m.trace.as_mut() {
                            *status = if is_error { ToolStatus::Error } else { ToolStatus::Ok };
                            *secs = started.elapsed().as_secs_f32();
                            *title = crate::view::summary_title(&summary);
                        }
                        self.list.remeasure_items(ix..ix + 1);
                        self.refold_live();
                    }
                    dirty = true;
                }
                EvKind::Text(t) => {
                    self.finish_think();
                    if self.live.is_none() {
                        let ix = self.push(Msg::assistant(Doc::default()));
                        self.live = Some(ix);
                        // The answer starts below the steps so far; later steps start a new run.
                        self.live_fold = None;
                    }
                    #[cfg(windows)]
                    if let Some(chat) = &self.native {
                        chat.computer.answer(&t, self.live_text.is_empty());
                    }
                    self.live_text.push_str(&t);
                    self.stats.tokens += 1;
                    dirty = true;
                }
                EvKind::End { tokens, cancelled } => {
                    #[cfg(windows)]
                    if !cancelled && let Some(chat) = &self.native {
                        chat.computer.finish_answer();
                    }
                    dirty = true;
                    self.live_fold = None;
                    self.refresh_git_stats(cx);
                    self.finish_think();
                    self.turn_active = false;
                    self.turn_started_at = None;
                    self.turn_clock_task = None;
                    self.turns_done += 1;
                    if let Some(ix) = self.live.take() {
                        self.reparse(ix);
                    }
                    // Stop can cross an already-emitted successful End on its way to the UI.
                    let stopped = std::mem::take(&mut self.stop_requested);
                    self.cards.clear();
                    #[cfg(windows)]
                    self.sync_computer_card();
                    if self.native.is_some() && !cancelled && !stopped && !self.compacting
                        && self.stats.stream_started.is_some_and(|t| t.elapsed().as_secs() >= 10) {
                        cx.emit(workspace::ChatAttention::Ready);
                    }
                    if self.native.is_some() {
                        self.restore_native();
                        cx.emit(ChatChanged);
                    }
                    let compacted = std::mem::take(&mut self.compacting);
                    if !cancelled && !stopped && !compacted {
                        self.start_next();
                    }
                    if self.native.is_none() {
                        println!("turn end: {tokens} tokens cancelled={cancelled}");
                    }
                    if self.args.bench {
                        self.report_and_quit(cx);
                    }
                }
            }
        }
        if dirty {
            if let Some(ix) = self.live {
                self.reparse(ix);
            }
            cx.notify();
        }
    }

    /// Closes the running reasoning row: final text and duration, header relabelled "Thought",
    /// and auto-folds unless the user explicitly toggled it.
    fn finish_think(&mut self) {
        if let Some((ix, buf, started)) = self.think.take() {
            let secs = started.elapsed().as_secs_f32();
            let m = &mut self.msgs[ix];
            m.doc = Rc::new(Doc::plain(&buf));
            if let Some(tr) = m.trace.as_mut() {
                tr.kind = TraceKind::Thinking { live: false, secs };
                if !tr.user_toggled {
                    tr.open = false;
                }
            }
            self.list.remeasure_items(ix..ix + 1);
            self.refold_live();
        }
    }

    /// Starts a run of steps with its fold row, hidden until two steps have finished.
    fn begin_step(&mut self) {
        if self.live_fold.is_none() {
            let fold = Trace {
                kind: TraceKind::Fold { steps: 0, secs: None, failed: 0 },
                title: String::new(),
                open: false,
                user_toggled: false,
            };
            let mut row = Msg::trace(fold, Doc::default());
            row.hidden = true;
            self.live_fold = Some(self.push(row));
        }
    }

    /// Folds the run's finished steps behind "N steps" while the turn runs, once there
    /// are two, as the saved transcript does when the turn ends. Only the finished steps
    /// right after the fold row count: a running step or one waiting for approval stays
    /// in view, and so does everything after it until it finishes.
    fn refold_live(&mut self) {
        let Some(fold) = self.live_fold.filter(|ix| *ix < self.msgs.len()) else {
            return;
        };
        let done = self.msgs[fold + 1..].iter().take_while(|m| step_finished(m)).count();
        let end = fold + 1 + done;
        let failed = self.msgs[fold + 1..end].iter().filter(|m| step_failed(m)).count();
        let folded = done >= 2;
        let Some(tr) = self.msgs[fold].trace.as_mut() else {
            return;
        };
        tr.kind = TraceKind::Fold { steps: if folded { done } else { 0 }, secs: None, failed };
        let open = tr.open;
        self.msgs[fold].hidden = !folded;
        for m in &mut self.msgs[fold + 1..end] {
            m.hidden = folded && !open;
        }
        self.list.remeasure_items(fold..end);
    }

    fn toggle_trace(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(tr) = self.msgs.get_mut(ix).and_then(|m| m.trace.as_mut()) {
            tr.open = !tr.open;
            tr.user_toggled = true;
            // A fold's steps are the rows right after it: show or hide them with it.
            let (open, steps) = match tr.kind {
                TraceKind::Fold { steps, .. } => (tr.open, steps),
                _ => (tr.open, 0),
            };
            let end = (ix + 1 + steps).min(self.msgs.len());
            for m in &mut self.msgs[ix + 1..end] {
                m.hidden = !open;
            }
            self.list.remeasure_items(ix..end.max(ix + 1));
            cx.notify();
        }
    }

    /// Ticks once per second while a native turn is running so `WorkingIndicator`
    /// keeps its elapsed clock live, and drops immediately when the turn ends.
    fn sync_turn_clock(&mut self, cx: &mut Context<Self>) {
        if !(self.turn_active && self.native.is_some()) {
            self.turn_clock_task = None;
            return;
        }
        self.turn_started_at.get_or_insert_with(Instant::now);
        if self.turn_clock_task.is_some() {
            return;
        }
        self.turn_clock_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_going = this
                    .update(cx, |r, cx| {
                        if !r.turn_active {
                            r.turn_clock_task = None;
                            return false;
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    /// Short description of what the running turn is doing right now, for `WorkingIndicator`.
    fn current_working_action(&self) -> Option<String> {
        if self.stop_requested {
            return None;
        }
        if let Some((_, ix, _)) = self.tools.last()
            && let Some(Trace { kind: TraceKind::Tool { name, .. }, .. }) =
                self.msgs.get(*ix).and_then(|m| m.trace.as_ref())
        {
            return Some(name.replace('_', " "));
        }
        if self.think.is_some() {
            return Some("Thinking".to_string());
        }
        if self.compacting {
            return Some("Compacting context".to_string());
        }
        None
    }

    fn reparse(&mut self, ix: usize) {
        let t = Instant::now();
        // While streaming, "Stream complete blocks" holds back the block still being written.
        let source = if self.live == Some(ix) && self.native.is_some() && theme::block_streaming() {
            md::complete_prefix(&self.live_text)
        } else {
            &self.live_text
        };
        let doc = md::parse(source);
        self.stats.parse_us.push(t.elapsed().as_micros() as u64);
        self.msgs[ix].doc = Rc::new(doc);
        self.list.remeasure_items(ix..ix + 1);
    }

    fn report_and_quit(&mut self, cx: &mut Context<Self>) {
        let secs = self.stats.stream_started.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.);
        let snap = self.window.update(cx, |_, w, _| w.frame_duration_snapshot()).ok();
        let mut out = serde_json::Map::new();
        out.insert("history".into(), self.args.history.into());
        out.insert("rate_target".into(), self.args.rate.into());
        out.insert("tokens".into(), self.stats.tokens.into());
        out.insert("stream_secs".into(), secs.into());
        out.insert("tok_per_s".into(), (self.stats.tokens as f64 / secs.max(0.001)).into());
        out.insert("live_chars".into(), self.live_text.len().into());
        let ms = |ns: f64| (ns / 1.0e4).round() / 100.;
        if let Some(mut s) = snap {
            if let Some(s0) = &self.stats.snapshot0 {
                let _ = s.draw_duration_histogram.subtract(&s0.draw_duration_histogram);
                let _ = s.dirty_to_present_histogram.subtract(&s0.dirty_to_present_histogram);
                let _ = s.present_interval_histogram.subtract(&s0.present_interval_histogram);
            }
            for (name, h) in [
                ("draw_ms", &s.draw_duration_histogram),
                ("dirty_to_present_ms", &s.dirty_to_present_histogram),
                ("present_interval_ms", &s.present_interval_histogram),
            ] {
                out.insert(
                    name.into(),
                    serde_json::json!({
                        "n": h.len(), "mean": ms(h.mean()), "p50": ms(h.value_at_quantile(0.5) as f64),
                        "p95": ms(h.value_at_quantile(0.95) as f64), "p99": ms(h.value_at_quantile(0.99) as f64),
                        "max": ms(h.max() as f64),
                    }),
                );
            }
            let mut late = 0u64;
            let mut ontime = 0u64;
            let mut missed = 0u64;
            for r in &s.by_refresh_interval {
                late += r.frames_late;
                ontime += r.frames_on_time;
                missed += r.missed_refreshes;
            }
            out.insert(
                "refresh_interval_ms".into(),
                s.by_refresh_interval
                    .iter()
                    .map(|r| r.refresh_interval.map(|d| d.as_secs_f64() * 1000.).unwrap_or(0.))
                    .collect::<Vec<_>>()
                    .into(),
            );
            out.insert("frames_on_time".into(), ontime.into());
            out.insert("frames_late".into(), late.into());
            out.insert("missed_refreshes".into(), missed.into());
        }
        let us = |v: &mut Vec<u64>| {
            serde_json::json!({"n": v.len(), "p50": pct(v, 0.5) / 1000., "p95": pct(v, 0.95) / 1000., "max": pct(v, 1.0) / 1000.})
        };
        out.insert("md_parse_ms".into(), us(&mut self.stats.parse_us));
        out.insert("event_wake_latency_ms".into(), us(&mut self.stats.latency_us));
        let line = serde_json::Value::Object(out).to_string();
        println!("BENCH {line}");
        let _ = std::fs::write("bench-last.json", &line);
        cx.quit();
    }

    fn selection_text(&self) -> Option<String> {
        let (a, b) = self.shared.borrow().ordered()?;
        let mut out = String::new();
        for m in a.msg..=b.msg.min(self.msgs.len().saturating_sub(1)) {
            let doc = &self.msgs[m].doc;
            // A collapsed row is hidden, so it is not part of what a selection copies.
            if doc.units.is_empty() || self.msgs[m].trace.as_ref().is_some_and(|t| !t.open) {
                continue;
            }
            let u0 = if m == a.msg { a.unit } else { 0 };
            let u1 = if m == b.msg { b.unit } else { doc.units.len() - 1 };
            for u in u0..=u1.min(doc.units.len() - 1) {
                let unit = &doc.units[u];
                let s = if m == a.msg && u == a.unit { a.off } else { 0 };
                let e = if m == b.msg && u == b.unit { b.off } else { unit.text.len() };
                out.push_str(md::unit_slice(unit, s..e));
                if !(m == b.msg && u == u1) {
                    out.push_str(unit.sep);
                }
            }
            if m != b.msg {
                out.push_str("\n\n");
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn copy(&mut self, _: &CopySel, _w: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.selection_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(t));
        }
    }

    /// The web link under `p`, if any.
    fn web_link_at(&self, p: Point<Pixels>) -> Option<String> {
        let pos = self.shared.borrow().exact_pos_at(p)?;
        let unit = self.msgs.get(pos.msg)?.doc.units.get(pos.unit)?;
        unit.spans.iter().find_map(|(r, k)| match k {
            md::SpanKind::Link(url)
                if r.contains(&pos.off) && (url.starts_with("http://") || url.starts_with("https://")) =>
            {
                Some(url.clone())
            }
            _ => None,
        })
    }

    /// `outside`: Ctrl+click (Cmd on macOS), for the person's own browser;
    /// a plain click opens a web link in the Zest Browser.
    fn click_link(&mut self, p: Point<Pixels>, outside: bool, cx: &mut Context<Self>) {
        let pos = self.shared.borrow().exact_pos_at(p);
        let Some(pos) = pos else { return };
        let Some(unit) = self.msgs.get(pos.msg).and_then(|m| m.doc.units.get(pos.unit)) else { return };
        let project_root = self.native.as_ref().map(|c| c.project.path.clone());
        for (r, k) in &unit.spans {
            if !r.contains(&pos.off) {
                continue;
            }
            match k {
                md::SpanKind::Link(url) => {
                    if url.starts_with("http://") || url.starts_with("https://") {
                        self.last_link = Some(url.clone());
                        if !self.args.selftest {
                            if outside || self.native.is_none() {
                                cx.open_url(url);
                            } else {
                                cx.emit(native_view::OpenLink(url.clone()));
                            }
                        }
                        return;
                    }
                    if let Some(root) = &project_root
                        && let Some((rel_path, line)) = native_view::parse_local_file_ref(url, root)
                    {
                        self.last_link = Some(url.clone());
                        cx.emit(native_view::OpenLocalFile { rel_path, line });
                        return;
                    }
                }
                md::SpanKind::Code => {
                    if let Some(root) = &project_root
                        && r.end <= unit.text.len()
                        && unit.text.is_char_boundary(r.start)
                        && unit.text.is_char_boundary(r.end)
                    {
                        let token = &unit.text[r.clone()];
                        if let Some((rel_path, line)) = native_view::parse_local_file_ref(token, root)
                        {
                            self.last_link = Some(token.to_string());
                            cx.emit(native_view::OpenLocalFile { rel_path, line });
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Where the link under the pointer goes and what a click does, at the
    /// transcript's foot, as a browser's status bar shows it.
    fn link_status(&self, url: String) -> impl IntoElement {
        let modifier = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
        let hint = if self.native.is_some() {
            format!("Click: Zest Browser · {modifier}+click: your browser")
        } else {
            "Click: your browser".to_owned()
        };
        div()
            .id("link-status")
            .role(Role::Status)
            .aria_label(SharedString::from(format!("{url}. {hint}")))
            .absolute()
            .bottom_2()
            .left_2()
            .max_w(relative(0.9))
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(theme::border()))
            .bg(rgb(theme::popover()))
            .text_size(px(11.5))
            .child(div().min_w_0().truncate().text_color(rgb(theme::foreground())).child(url))
            .child(div().truncate().text_color(rgb(theme::muted_foreground())).child(hint))
    }

    fn mouse_layer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shared = self.shared.clone();
        let root = cx.entity();
        let list = self.list.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                if root.read(cx).hover_link.is_some() {
                    window.set_window_cursor_style(CursorStyle::PointingHand);
                }
                let (sh, rt) = (shared.clone(), root.clone());
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _w, cx| {
                    if phase != DispatchPhase::Bubble || sh.borrow().dragging {
                        return;
                    }
                    let link = bounds.contains(&e.position).then(|| rt.read(cx).web_link_at(e.position)).flatten();
                    rt.update(cx, |this, cx| {
                        if this.hover_link != link {
                            this.hover_link = link;
                            cx.notify();
                        }
                    });
                });
                // What was under the pointer moves on a scroll or a click.
                let rt = root.clone();
                window.on_mouse_event(move |_: &ScrollEvent, phase, _w, cx| {
                    if phase == DispatchPhase::Bubble {
                        rt.update(cx, |this, cx| {
                            if this.hover_link.take().is_some() {
                                cx.notify();
                            }
                        });
                    }
                });
                let (sh, rt) = (shared.clone(), root.clone());
                window.on_mouse_event(move |e: &MouseDownEvent, phase, w, cx| {
                    if std::env::var_os("ZEST_DEBUG").is_some() {
                        eprintln!("mousedown phase={phase:?} pos={:?} bounds={bounds:?}", e.position);
                    }
                    if phase != DispatchPhase::Bubble || e.button != MouseButton::Left || !bounds.contains(&e.position) {
                        return;
                    }
                    {
                        let mut s = sh.borrow_mut();
                        let p = s.pos_at(e.position);
                        s.anchor = p;
                        s.focus = p;
                        s.dragging = p.is_some();
                        s.down_at = Some(e.position);
                    }
                    rt.update(cx, |this, cx| {
                        w.focus(&this.focus, cx);
                        cx.notify();
                    });
                });
                let (sh, rt) = (shared.clone(), root.clone());
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _w, cx| {
                    if phase != DispatchPhase::Bubble || !sh.borrow().dragging {
                        return;
                    }
                    let mut s = sh.borrow_mut();
                    s.focus = s.pos_at(e.position).or(s.focus);
                    drop(s);
                    if e.position.y < bounds.top() + px(6.) {
                        list.scroll_by(px(-24.));
                    } else if e.position.y > bounds.bottom() - px(6.) {
                        list.scroll_by(px(24.));
                    }
                    rt.update(cx, |_, cx| cx.notify());
                });
                let (sh, rt) = (shared.clone(), root.clone());
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _w, cx| {
                    if phase != DispatchPhase::Bubble || !sh.borrow().dragging {
                        return;
                    }
                    let click = {
                        let mut s = sh.borrow_mut();
                        s.dragging = false;
                        let click = s.anchor == s.focus;
                        if click {
                            s.anchor = None;
                            s.focus = None;
                        }
                        click
                    };
                    let outside = e.modifiers.secondary(cx);
                    rt.update(cx, |this, cx| {
                        this.hover_link = None;
                        if click {
                            this.click_link(e.position, outside, cx);
                        }
                        cx.notify();
                    });
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    fn remove_queued(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(chat) = &self.native {
            if let Some(saved_id) = self.pending.iter().find(|p| p.id == id).and_then(|p| p.saved_id.as_ref()) {
                if let Err(e) = chat.remove_queued_input(saved_id) {
                    self.note = e.to_string();
                    cx.notify();
                    return;
                }
            }
        }
        self.pending.retain(|prompt| prompt.id != id);
        cx.notify();
    }

    fn edit_queued(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.pending.iter().find(|p| p.saved_id.as_deref() == Some(key)) else { return };
        self.editing = Some(key.to_owned());
        self.queue_input.update(cx, |field, cx| {
            field.text = item.text.clone();
            field.sel = 0..field.text.len();
            field.marked = None;
            field.has_files = item.attachments > 0;
            cx.notify();
        });
        window.focus(&self.queue_input.read(cx).focus.clone(), cx);
        cx.notify();
    }

    fn render_queue(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .flex()
            .justify_between()
            .child(format!("Queued ({})", self.pending.len()))
            .when(self.turn_active && self.native.is_some(), |d| {
                d.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(crate::theme::muted_foreground()))
                        .child("Ctrl+Enter to steer mid-turn"),
                )
            })
            .when(!self.turn_active && !self.cmd_tx.is_closed(), |d| {
                d.child(
                    div().id("resume-queue").tab_index(0).role(Role::Button)
                        .aria_label("Resume queued")
                        .cursor_pointer().text_color(rgb(link())).child("Resume queued")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_next();
                            window.focus(&this.composer.read(cx).focus.clone(), cx);
                            cx.notify();
                        })),
                )
            });
        let turn_active = self.turn_active;
        let rows = self.pending.iter().map(|prompt| {
            let id = prompt.id;
            let is_steer = prompt.steer;
            let mut label = first_line(&prompt.text);
            if prompt.images > 0 {
                if !label.is_empty() {
                    label.push_str(" · ");
                }
                label.push_str(&format!("{} image{}", prompt.images, if prompt.images == 1 { "" } else { "s" }));
            }
            if prompt.attachments > prompt.images {
                let files = prompt.attachments - prompt.images;
                if !label.is_empty() { label.push_str(" · "); }
                label.push_str(&format!("{files} file{}", if files == 1 { "" } else { "s" }));
            }
            let remove_label = format!("Remove queued message: {label}");
            let saved_id = prompt.saved_id.clone();
            let steer_key = saved_id.clone();
            div().flex().items_center().gap_2()
                .when(is_steer, |d| {
                    d.child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(crate::theme::alpha(crate::theme::primary(), 0.18))
                            .text_size(px(10.5))
                            .text_color(rgb(crate::theme::primary_hover()))
                            .child("Steer"),
                    )
                })
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when(turn_active && !is_steer, |d| {
                    d.when_some(steer_key, |d, key| {
                        d.child(native_view::button(("steer-queued", id), "Steer", cx.listener(move |r, _, _, cx| {
                            r.promote_queued_to_steer(&key, cx);
                        })))
                    })
                })
                .when_some(saved_id, |d, key| d.child(native_view::button(("edit-queued", id), "Edit", cx.listener(move |r, _, w, cx| {
                    r.edit_queued(&key, w, cx);
                }))))
                .child(
                    div().id(("remove-queued", id)).tab_index(0).role(Role::Button)
                        .aria_label(remove_label).cursor_pointer().text_color(rgb(link())).child("Remove")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.editing = None;
                            this.remove_queued(id, cx);
                            window.focus(&this.composer.read(cx).focus.clone(), cx);
                        })),
                )
        });
        div().px_4().py_1().text_size(px(13.)).child(header)
            .child(div().id("queued-messages").max_h(px(108.)).overflow_y_scroll().children(rows))
            .when(self.editing.is_some(), |d| d.child(self.queue_input.clone()))
    }

    /// Saves a reply as Markdown where the user chooses (the row's Download action).
    fn save_message(&mut self, text: String, cx: &mut Context<Self>) {
        let directory = self
            .native
            .as_ref()
            .map(|chat| chat.project.path.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let picker = cx.prompt_for_new_path(&directory, Some("zest-reply.md"));
        cx.spawn(async move |this, cx| {
            let result: Result<(), String> = async {
                let Some(mut path) = picker.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())? else {
                    return Ok(());
                };
                if path.extension().is_none() {
                    path.set_extension("md");
                }
                cx.background_executor()
                    .spawn(async move { zest_core::atomic_write(&path, text.as_bytes()).map_err(|e| e.to_string()) })
                    .await
            }
            .await;
            if let Err(error) = result {
                let _ = this.update(cx, |root, cx| {
                    root.note = format!("Could not save the reply: {error}");
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_item(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(m) = self.msgs.get(ix) else { return div().into_any_element() };
        if m.hidden {
            return div().into_any_element();
        }
        let el = if let Some(tr) = &m.trace {
            let root = cx.entity().downgrade();
            let on_toggle: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |_window, cx| {
                let _ = root.update(cx, |this, cx| this.toggle_trace(ix, cx));
            });
            render_trace(ix, tr, &m.doc, &self.shared, self.native.as_ref().map(|c| c.project.path.as_path()), on_toggle)
        } else if m.user {
            render_user(&m.doc, ix, &self.shared, m.attachments)
        } else {
            render_assistant(&m.doc, ix, &self.shared, self.live == Some(ix))
        };
        let el = if m.artifacts.is_empty() { el } else {
            div().child(el).children(m.artifacts.iter().enumerate().map(|(index, doc)| {
                artifact::card(ix, index, doc, self.artifact_source == Some((ix, index)), cx)
            })).into_any_element()
        };
        // Lay the row out as a centered column, "Zest" above each
        // assistant turn, and copy/download/retry/fork under a finished answer.
        let first_of_turn = !m.user && (ix == 0 || self.msgs.get(ix - 1).is_some_and(|p| p.user));
        let answer = !m.user && m.trace.is_none() && self.live != Some(ix);
        let is_last_answer = answer && ix + 1 == self.msgs.len();
        let copy_text = answer.then(|| m.doc.units.iter().map(|u| u.text.as_ref()).collect::<Vec<_>>().join("\n\n"));
        let user_copy_text = m.user.then(|| m.doc.units.iter().map(|u| u.text.as_ref()).collect::<Vec<_>>().join("\n\n"));
        let can_retry = is_last_answer && self.native.is_some() && !self.turn_active;
        let can_fork = answer && self.native.is_some() && !self.turn_active;
        // A sent message can be taken back into the composer while no turn runs.
        let editable = (m.user && self.native.is_some() && !self.turn_active).then(|| self.message_at(ix)).flatten();
        let el = div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(theme::CHAT_MAX))
                    .pl_8()
                    .pr_4()
                    .pt(px(if ix == 0 { 24. } else if m.trace.is_some() && !first_of_turn { 4. } else { 12. }))
                    .pb(px(if m.trace.is_some() { 4. } else { 12. }))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .when(first_of_turn, |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(crate::theme::label()))
                                .child("Zest"),
                        )
                    })
                    .child(el)
                    .when(user_copy_text.is_some() || editable.is_some(), |d| {
                        d.child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(2.))
                                .opacity(0.7)
                                .when_some(user_copy_text, |row, text| {
                                    row.child(ui::icon_button(
                                        ("copy-user-message", ix),
                                        theme::Icon::Copy,
                                        "Copy message",
                                        move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
                                        },
                                    ))
                                })
                                .when_some(editable, |row, id| {
                                    row.child(ui::icon_button(
                                        ("edit-message", ix),
                                        theme::Icon::Pencil,
                                        "Edit message",
                                        cx.listener(move |root, _, _, cx| root.edit_message(&id, cx)),
                                    ))
                                }),
                        )
                    })
                    .when_some(copy_text, |d, text| {
                        let saved = text.clone();
                        d.child(
                            div()
                                .flex()
                                .gap(px(2.))
                                .opacity(0.7)
                                .child({
                                    let copied = self.copied_msg == Some(ix);
                                    ui::icon_button(
                                        ("copy-message", ix),
                                        if copied { theme::Icon::Check } else { theme::Icon::Copy },
                                        if copied { "Copied" } else { "Copy message" },
                                        cx.listener(move |root, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                            root.copied_msg = Some(ix);
                                            cx.notify();
                                            cx.spawn(async move |this, cx| {
                                                cx.background_executor()
                                                    .timer(std::time::Duration::from_millis(1500))
                                                    .await;
                                                let _ = this.update(cx, |r, cx| {
                                                    if r.copied_msg == Some(ix) {
                                                        r.copied_msg = None;
                                                        cx.notify();
                                                    }
                                                });
                                            })
                                            .detach();
                                        }),
                                    )
                                    .when(copied, |d| d.text_color(rgb(theme::primary())))
                                })
                                .child(ui::icon_button(
                                    ("download-message", ix),
                                    theme::Icon::Download,
                                    "Download message",
                                    cx.listener(move |root, _, _, cx| root.save_message(saved.clone(), cx)),
                                ))
                                .when(can_retry, |row| {
                                    row.child(ui::icon_button(
                                        ("retry-message", ix),
                                        theme::Icon::RotateCcw,
                                        "Retry response",
                                        cx.listener(move |root, _, _, cx| root.retry_turn(ix, cx)),
                                    ))
                                })
                                .when(can_fork, |row| {
                                    row.child(ui::icon_button(
                                        ("fork-message", ix),
                                        theme::Icon::GitFork,
                                        "Fork conversation",
                                        cx.listener(|_, _, _, cx| cx.emit(native_view::ForkFromChat)),
                                    ))
                                }),
                        )
                    }),
            )
            .into_any_element();
        if self.args.a11y {
            let text: String = m.doc.units.first().map(|u| u.text.chars().take(120).collect()).unwrap_or_default();
            div()
                .id(("row", ix))
                .role(Role::ListItem)
                .aria_label(format!("{}: {text}", if m.trace.is_some() { "Trace" } else if m.user { "You" } else { "Zest" }))
                .child(el)
                .into_any_element()
        } else {
            el
        }
    }
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        {
            let mut s = self.shared.borrow_mut();
            s.hits.clear();
            s.rows.clear();
        }
        let following = self.list.is_following_tail();
        self.sync_turn_clock(cx);
        let busy = self.turn_active;
        let working_elapsed = busy
            .then(|| self.turn_started_at.map(|t| theme::elapsed_label(t.elapsed().as_secs())))
            .flatten();
        let working_action = busy.then(|| self.current_working_action()).flatten();
        let n = self.msgs.len();
        let list = self.list.clone();
        div()
            .id("root")
            .when(self.args.a11y, |d| d.role(Role::Application).aria_label("Zest chat"))
            .key_context("Chat")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::copy))
            // Files dragged in from Explorer attach like the paperclip's picks.
            .when(self.native.is_some(), |d| {
                d.drag_over::<ExternalPaths>(|style, _, _, _| style.bg(rgb(theme::selected_row())))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.attach_paths(paths.paths().to_vec(), cx);
                    }))
            })
            .size_full()
            .flex()
            .flex_col()
            .when(self.native.is_none(), |d| d.bg(rgb(bg())))
            .text_color(rgb(fg()))
            .font_family(sans())
            .text_size(px(14.))
            .child(
                div()
                    .id("transcript")
                    .when(self.args.a11y, |d| d.role(Role::List).aria_label("Conversation"))
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        gpui::list(self.list.clone(), cx.processor(|this, ix, _w, cx| this.render_item(ix, cx)))
                            .size_full(),
                    )
                    .children(self.empty_welcome(cx).map(|w| {
                        div().absolute().inset_0().child(w)
                    }))
                    .child(self.mouse_layer(cx))
                    .children(self.hover_link.clone().map(|url| self.link_status(url)))
                    .when(!following, |d| {
                        d.child(
                            div().absolute().bottom_2().left_0().right_0().flex().justify_center().child(
                                div()
                                    .id("jump")
                                    .role(Role::Button).aria_label("Jump to latest").tab_index(0)
                                    .cursor_pointer()
                                    .h(px(28.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(rgb(theme::border()))
                                    .bg(rgb(theme::popover()))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .hover(|s| s.bg(rgb(theme::accent())))
                                    .child(theme::icon(theme::Icon::ArrowDown, 14.).text_color(rgb(theme::foreground())))
                                    .child("Jump to latest")
                                    .on_click(move |_, _, _| list.set_follow_mode(FollowMode::Tail)),
                            ),
                        )
                    }),
            )
            .when(self.native.is_none(), |d| d.child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .px_4()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(rgb(muted()))
                    .child(format!(
                        "{n} messages \u{2022} {} \u{2022} {}",
                        if self.cmd_tx.is_closed() { "backend disconnected" } else if self.stop_requested { "stopping" } else if busy { "streaming" } else { "idle" },
                        if following { "following tail" } else { "scrolled up (tail released)" }
                    ))
                    .when(busy, |d| d.child(
                        div().id("stop-turn").tab_index(0).role(Role::Button).cursor_pointer().text_color(rgb(link()))
                            .aria_label("Stop response")
                            .child("Stop").on_click(cx.listener(|this, _, window, cx| {
                                this.stop(cx);
                                window.focus(&this.composer.read(cx).focus.clone(), cx);
                            })),
                    )),
            ))
            .child(
                div().w_full().flex().justify_center().px_4().pb_3().child(
                    div()
                        .w_full()
                        .max_w(px(theme::CHAT_MAX))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when(self.native.is_some() && busy, |d| {
                            let label = if self.stop_requested { "Stopping" } else { "Working" };
                            d.child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .px_1()
                                    .min_h(px(24.))
                                    .text_size(px(12.))
                                    .child(theme::working_dots("turn-working-dots"))
                                    .child(
                                        div()
                                            .flex_none()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(theme::shimmer_text(
                                                "turn-working-shimmer",
                                                label,
                                                theme::muted_foreground(),
                                                theme::foreground(),
                                                1400,
                                            )),
                                    )
                                    .when_some(working_elapsed.clone(), |d, secs| {
                                        d.child(
                                            div()
                                                .flex_none()
                                                .text_color(rgb(theme::muted_foreground()))
                                                .child(secs),
                                        )
                                    })
                                    .when_some(working_action.clone(), |d, act| {
                                        d.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(rgb(theme::muted_foreground()))
                                                .child(act),
                                        )
                                    }),
                            )
                        })
                        .when(!self.pending.is_empty(), |d| d.child(self.render_queue(cx)))
                        .when(self.native.is_some(), |d| d.child(self.native_controls(cx)))
                        .when(self.side.open, |d| d.child(self.render_side(cx)))
                        .children(self.branch_strip(cx))
                        .children(self.slash_popup(cx))
                        .children(self.mention_popup(cx))
                        .child(
                            div()
                                .rounded(px(14.4))
                                .border_1()
                                .border_color(rgb(theme::border()))
                                .bg(rgb(theme::card()))
                                .shadow(vec![BoxShadow {
                                    color: hsla(0., 0., 0., if theme::palette().dark { 0.55 } else { 0.12 }),
                                    offset: point(px(0.), px(16.)),
                                    blur_radius: px(48.),
                                    spread_radius: px(0.),
                                    inset: false,
                                }])
                                .child(self.composer.clone())
                                .when(self.native.is_some(), |d| d.child(self.composer_toolbar(cx))),
                        )
                        .when(self.native.is_some(), |d| d.child(self.status_row(cx))),
                ),
            )
    }
}

fn main() {
    console::attach_to_launching_terminal();
    if web_window::dispatch() { return; }
    if workspace::launch_if_requested() { return; }
    let args = parse_args();
    let hl = md::init_highlighter();
    println!("syntect: loaded default syntaxes+theme in {hl:?}");
    if args.langs {
        let zest = [
            "bash", "c", "cpp", "csharp", "css", "diff", "docker", "go", "graphql", "html", "java", "javascript",
            "json", "jsx", "kotlin", "markdown", "php", "powershell", "python", "ruby", "rust", "scss", "shell",
            "sql", "swift", "toml", "tsx", "typescript", "vue", "yaml",
        ];
        let cov = md::language_coverage(&zest);
        let of = |c: md::Coverage| cov.iter().filter(|x| x.1 == c).map(|x| x.0.as_str()).collect::<Vec<_>>();
        let (native, approx, missing) = (of(md::Coverage::Native), of(md::Coverage::Approx), of(md::Coverage::None));
        println!("LANGS pack has {} grammars; {} Zest languages", md::grammar_count(), cov.len());
        println!("LANGS native {}: {native:?}", native.len());
        println!("LANGS approximate {}: {approx:?}", approx.len());
        println!("LANGS missing {}: {missing:?}", missing.len());
        return;
    }
    let bridge = bridge::start();
    theme::application().run(move |cx: &mut App| {
        theme::load_fonts(cx);
        composer::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(1000.), px(900.)), cx);
        let a2 = args.clone();
        let a3 = args.clone();
        // Automated modes must not steal focus from whatever the user is doing.
        let interactive = args.focus || !(args.bench || args.scroll || args.selftest || args.idle);
        let handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Zest GPUI spike".into()),
                        ..Default::default()
                    }),
                    focus: interactive,
                    kind: if args.topmost { WindowKind::PopUp } else { WindowKind::Normal },
                    // GPUI throttles inactive windows to ~30 fps by default; automated runs are inactive on purpose.
                    inactive_frame_interval: if interactive { WindowOptions::default().inactive_frame_interval } else { None },
                    ..Default::default()
                },
                move |window, cx| {
                    let root = cx.new(|cx| Root::new(a2, bridge, window.window_handle(), cx));
                    if a3.webview {
                        wv::attach(window);
                    }
                    let focus = root.read(cx).composer.read(cx).focus.clone();
                    window.focus(&focus, cx);
                    root
                },
            )
            .unwrap();
        if interactive {
            cx.activate(true);
        }

        if args.bench {
            let (rate, secs) = (args.rate, args.secs);
            let root = handle.update(cx, |r, _, _| r.cmd_tx.clone()).unwrap();
            let agent = args.agent;
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = root.send(if agent {
                    Cmd::Agent { rate, secs, chars: 80_000, tools: 6 }
                } else {
                    Cmd::Stream { rate, secs, chars: 80_000 }
                });
            })
            .detach();
        }
        if args.scroll {
            let secs = args.secs;
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let start = Instant::now();
                let mut dir = -1.0f32;
                let mut step = 0u32;
                while start.elapsed().as_secs() < secs as u64 {
                    cx.background_executor().timer(Duration::from_millis(16)).await;
                    step += 1;
                    if step % 120 == 0 {
                        dir = -dir;
                    }
                    let ok = handle.update(cx, |root, _, cx| {
                        root.list.scroll_by(px(60. * dir));
                        cx.notify();
                    });
                    if ok.is_err() {
                        return;
                    }
                }
                handle
                    .update(cx, |root, window, cx| {
                        let s = window.frame_duration_snapshot();
                        let h = &s.draw_duration_histogram;
                        println!(
                            "SCROLLBENCH draw_ms n={} mean={:.2} p50={:.2} p95={:.2} p99={:.2} max={:.2}",
                            h.len(),
                            h.mean() / 1e6,
                            h.value_at_quantile(0.5) as f64 / 1e6,
                            h.value_at_quantile(0.95) as f64 / 1e6,
                            h.value_at_quantile(0.99) as f64 / 1e6,
                            h.max() as f64 / 1e6
                        );
                        let _ = root;
                        cx.quit();
                    })
                    .ok();
            })
            .detach();
        }
        if !args.show.is_empty() {
            let lang = args.show.clone();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                handle
                    .update(cx, |root, _, cx| {
                        let ix = root.msgs.iter().position(|m| {
                            m.doc.blocks.iter().any(|b| matches!(b, md::Block::Code { lang: l, .. } if *l == lang))
                        });
                        if let Some(ix) = ix {
                            root.list.set_follow_mode(FollowMode::Normal);
                            root.list.scroll_to_reveal_item(ix);
                            cx.notify();
                        }
                    })
                    .ok();
            })
            .detach();
        }
        if args.selftest {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if args.selftest_queue {
                    selftest_queue(handle, cx).await;
                } else if args.agent {
                    selftest_trace(handle, cx).await;
                } else {
                    selftest(handle, cx).await;
                }
            })
            .detach();
        }
    });
}

include!("selftest.rs");
include!("selftest_trace.rs");

/// A live step that has finished: a tool with its result, settled reasoning, or a provider
/// step no longer running or waiting for approval.
fn step_finished(m: &Msg) -> bool {
    match &m.trace {
        Some(Trace { kind: TraceKind::Tool { status, .. }, .. }) => *status != ToolStatus::Running,
        Some(Trace { kind: TraceKind::Thinking { live, .. }, .. }) => !live,
        Some(Trace { kind: TraceKind::Recorded { status, .. }, .. }) => {
            !matches!(status.as_str(), "running" | "awaiting_approval")
        }
        _ => false,
    }
}

fn step_failed(m: &Msg) -> bool {
    match &m.trace {
        Some(Trace { kind: TraceKind::Tool { status, .. }, .. }) => *status == ToolStatus::Error,
        Some(Trace { kind: TraceKind::Recorded { status, .. }, .. }) => {
            matches!(status.as_str(), "error" | "failed")
        }
        _ => false,
    }
}

#[cfg(test)]
mod drop_tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn files_dropped_on_the_chat_are_attached() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("notes.txt");
        std::fs::write(&note, "router log").unwrap();
        let project = native::Project::open(dir.path().into(), true).unwrap();
        let chat = native::Chat::new(project, zest_core::Thread::new());

        let mut app = gpui::TestAppContext::single();
        let window = app.open_window(size(px(800.), px(600.)), |w, cx| Root::open_chat(chat, w, cx));
        let mut cx = gpui::VisualTestContext::from_window(window.into(), &mut app);
        cx.run_until_parked();
        let position = point(px(400.), px(300.));
        cx.simulate_event(FileDropEvent::Entered { position, paths: ExternalPaths([note].into_iter().collect()) });
        cx.simulate_event(FileDropEvent::Submit { position });
        cx.run_until_parked();

        let names = window
            .read_with(&app, |root, _| root.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>())
            .unwrap();
        assert_eq!(names, ["notes.txt"]);
    }
}

#[cfg(test)]
mod tool_body_tests {
    use super::*;

    fn code_block(doc: &Doc) -> (String, String) {
        doc.blocks
            .iter()
            .find_map(|block| match block {
                md::Block::Code { lang, unit, .. } => Some((lang.clone(), doc.units[*unit].text.to_string())),
                _ => None,
            })
            .expect("a code block")
    }

    #[::core::prelude::v1::test]
    fn an_approved_command_opens_onto_its_output_not_an_empty_diff() {
        let summary = "$ chcp\nexit 0 Página de códigos activa: 850";
        let (lang, text) = code_block(&tool_body(summary, Some("")));
        assert_eq!(lang, "text");
        assert!(text.contains("Página de códigos activa"), "{text}");
        assert_eq!(code_block(&tool_body(summary, Some("-a\n+b"))).0, "diff");
    }
}

#[cfg(test)]
mod transcript_layout_tests {
    use super::*;

    /// The rows a reader sees: hidden ones left out.
    fn visible(app: &mut gpui::TestAppContext, window: WindowHandle<Root>) -> Vec<String> {
        window
            .read_with(app, |r, _| r.msgs.iter().filter(|m| !m.hidden).map(describe).collect())
            .unwrap()
    }

    #[::core::prelude::v1::test]
    fn finished_steps_fold_while_the_turn_runs() {
        let mut app = gpui::TestAppContext::single();
        let window = app.open_window(size(px(800.), px(600.)), |w, cx| {
            let (tx, _rx_cmd) = tokio::sync::mpsc::unbounded_channel();
            let (_tx_ev, rx) = futures::channel::mpsc::unbounded();
            let bridge = Bridge { tx, rx: Some(rx) };
            Root::new(Args { history: 0, ..Default::default() }, bridge, w.window_handle(), cx)
        });
        let feed = |app: &mut gpui::TestAppContext, kinds: Vec<EvKind>| {
            let batch = kinds.into_iter().map(|kind| bridge::Ev { at: Instant::now(), kind }).collect();
            window.update(app, |r, _, cx| r.apply(batch, cx)).unwrap();
        };
        let start = |id: &str| EvKind::ToolStart { id: id.into(), name: "bash".into() };
        let done = |id: &str| EvKind::ToolResult {
            id: id.into(),
            summary: format!("$ {id}\nexit 0"),
            diff: None,
            is_error: false,
            artifact: None,
        };

        feed(&mut app, vec![EvKind::Start, start("a"), done("a")]);
        assert_eq!(visible(&mut app, window), ["tool:bash:Ok"], "a lone step stays in view");

        feed(&mut app, vec![EvKind::Thinking("next".into()), start("b"), done("b"), start("c")]);
        assert_eq!(visible(&mut app, window), ["fold:3", "tool:bash:Running"]);

        feed(&mut app, vec![done("c")]);
        assert_eq!(visible(&mut app, window), ["fold:4"]);

        // Opened, the fold keeps showing the steps that finish after.
        let fold = window
            .read_with(&app, |r, _| r.msgs.iter().position(|m| !m.hidden).unwrap())
            .unwrap();
        window.update(&mut app, |r, _, cx| r.toggle_trace(fold, cx)).unwrap();
        feed(&mut app, vec![start("d"), done("d")]);
        assert_eq!(visible(&mut app, window).len(), 6, "{:?}", visible(&mut app, window));

        // The answer ends the run; the steps after it start their own.
        feed(&mut app, vec![EvKind::Text("Found it.".into()), start("e"), done("e"), start("f"), done("f")]);
        assert_eq!(&visible(&mut app, window)[6..], ["assistant", "fold:2"]);
    }

    #[::core::prelude::v1::test]
    fn short_chat_starts_at_top_while_keeping_tail_follow() {
        let mut app = gpui::TestAppContext::single();
        let window = app.open_window(size(px(800.), px(600.)), |w, cx| {
            let (tx, _rx_cmd) = tokio::sync::mpsc::unbounded_channel();
            let (_tx_ev, rx) = futures::channel::mpsc::unbounded();
            let bridge = Bridge { tx, rx: Some(rx) };
            let args = Args { history: 0, ..Default::default() };
            let mut root = Root::new(args, bridge, w.window_handle(), cx);
            root.push(Msg::user("hello", 0));
            root.push(Msg::assistant(Doc::plain("hi there")));
            root
        });
        let cx = gpui::VisualTestContext::from_window(window.into(), &mut app);
        cx.run_until_parked();
        let root = window.root(&mut app).unwrap();
        let (following, scroll_top, first_top) = root.read_with(&app, |r, _| {
            let top = r.shared.borrow().hits.get(&(0, 0)).map(|h| h.bounds.top());
            (r.list.is_following_tail(), r.list.logical_scroll_top(), top)
        });
        assert!(following, "new chat should keep FollowMode::Tail enabled");
        assert_eq!(scroll_top.item_ix, 0);
        assert_eq!(scroll_top.offset_in_item, px(0.));
        let top = first_top.expect("first message should be painted");
        assert!(
            top < px(120.),
            "short chat should start near the top of the viewport, got top={top:?}"
        );
    }
}
