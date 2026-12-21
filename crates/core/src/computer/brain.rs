//! Streaming perception-action Brain loop, 1:1 port of `freefall/src/freefall/brain/loop.py`.
//!
//! Architecture:
//! 1. Tries zero-LLM [`match_instant`] first (~1–20 ms).
//! 2. On each turn, captures a fresh JPEG frame + `#1..#150` cached UIA element
//!    table + cursor + held modifiers.
//! 3. Streams Zest's selected [`Provider`] with `tools: []`, `thinking: false`,
//!    `max_tokens: 600`. As each `\n` arrives from the SSE stream, parses and
//!    dispatches the line **immediately** on a concurrent consumer task via
//!    `tokio::join!` while the model keeps generating!
//! 4. Enforces [`SafetyGate`], Zest's [`Approver`] (respecting `Connect live` vs
//!    `Ask each time` and `Plan` mode), stroke caps, repeat/stuck guards,
//!    `ChangeGate` settle waits, `inspect` zoom crops, Esc-twice kill switch,
//!    user takeover recovery, and guaranteed `let_go()` cleanup on exit.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::json;
use tokio::sync::mpsc;

use crate::anthropic::types::Message;
use crate::cancel::CancelToken;
use crate::computer::elements::{build_element_table, ElementTable};
use crate::computer::instant::{match_instant, InstantMemory};
use crate::computer::lines::{
    coord_space_for_model, Command, CoordSpace, LineParser, Rejected, MAX_STROKES_PER_TURN,
    MAX_STROKE_POINTS,
};
use crate::computer::plan::{plan_command, Mapping};
use crate::computer::prompt::{build_context, system_prompt, ContextInput, PromptOptions};
use crate::computer::safety::{check_command, check_element_action, Decision};
use crate::computer::{AxAction, ComputerBackend, Frame, GuideOverlay, Mode};
use crate::provider::{Provider, StreamEvent, SystemPrompt, TurnRequest};
use crate::tools::approval::{
    ApprovalDecision, ApprovalMode, ApprovalPolicy, ApprovalPreview, ApprovalRequest, Approver,
    ToolRisk,
};
use crate::usage::Ledger;

const DEFAULT_MAX_TURNS: usize = 20;
const DEFAULT_MAX_SECONDS: f64 = 180.0;
const DEFAULT_MAX_TOKENS: u32 = 600;
const CHANGE_GATE_MAX_MS: u64 = 1_500;
const CHANGE_GATE_POLL_MS: u64 = 80;
const CHANGE_GATE_MAD_THRESHOLD: f32 = 1.6;
const REFUSED_TURNS_LIMIT: usize = 3;

/// Live events emitted by [`Brain`] so Zest chat and the companion bar stay in sync.
#[derive(Clone, Debug)]
pub enum BrainEvent {
    /// Short status line (e.g. `"click 512 400"`, `"Captured 1920x1080"`, `"Maximized"`).
    Progress(String),
    /// Executed command record for the chat activity trace.
    Command {
        turn: usize,
        command: String,
        via: String,
        ok: bool,
        detail: String,
    },
    /// User-facing reply text (`say`, `answer`, `done` summary).
    Reply { text: String, first: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Done,
    Asked,
    Stopped,
    Timeout,
    MaxTurns,
    Error,
}

#[derive(Clone, Debug)]
pub struct RunResult {
    pub status: RunStatus,
    pub summary: String,
    pub error: Option<String>,
    pub turns: usize,
    pub commands: usize,
    pub instant: bool,
}

#[derive(Clone, Debug)]
pub struct BrainConfig {
    pub max_turns: usize,
    pub max_seconds: f64,
    pub max_tokens: u32,
    /// When true, routine allowed commands run without per-command approval cards
    /// (matches Zest's `Connect live`). Destructive `Decision::Confirm` commands
    /// STILL prompt the user via [`Approver`].
    pub live: bool,
    /// Optional explicit coordinate space override (`None` = auto by provider/model).
    pub coord_space: Option<CoordSpace>,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            max_turns: DEFAULT_MAX_TURNS,
            max_seconds: DEFAULT_MAX_SECONDS,
            max_tokens: DEFAULT_MAX_TOKENS,
            live: false,
            coord_space: None,
        }
    }
}

pub struct Brain {
    backend: Arc<dyn ComputerBackend>,
    provider: Arc<dyn Provider>,
    model: String,
    ledger: Arc<Mutex<Ledger>>,
    approver: Arc<dyn Approver>,
    policy: Arc<Mutex<ApprovalPolicy>>,
    config: BrainConfig,
    instant_memory: Arc<Mutex<InstantMemory>>,
}

impl Brain {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: Arc<dyn ComputerBackend>,
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        ledger: Arc<Mutex<Ledger>>,
        approver: Arc<dyn Approver>,
        policy: Arc<Mutex<ApprovalPolicy>>,
        config: BrainConfig,
    ) -> Self {
        Self {
            backend,
            provider,
            model: model.into(),
            ledger,
            approver,
            policy,
            config,
            instant_memory: Arc::new(Mutex::new(InstantMemory::default())),
        }
    }

    pub fn with_instant_memory(mut self, memory: Arc<Mutex<InstantMemory>>) -> Self {
        self.instant_memory = memory;
        self
    }

    fn space(&self) -> CoordSpace {
        self.config
            .coord_space
            .unwrap_or_else(|| coord_space_for_model(self.provider.id(), &self.model))
    }

    fn in_plan_mode(&self) -> bool {
        self.policy
            .lock()
            .is_ok_and(|p| p.mode() == ApprovalMode::Plan)
    }

    /// Run one user task end-to-end (instant command or multi-turn streaming vision loop).
    /// Always calls `backend.let_go()` before returning so no key/button stays held.
    pub async fn run(
        &self,
        task: &str,
        cancel: Option<&CancelToken>,
        mut on_event: impl FnMut(BrainEvent) + Send,
    ) -> RunResult {
        let res = self.run_inner(task, cancel, &mut on_event).await;
        let _ = self.backend.let_go().await;
        res
    }

    async fn run_inner(
        &self,
        task: &str,
        cancel: Option<&CancelToken>,
        on_event: &mut (dyn FnMut(BrainEvent) + Send),
    ) -> RunResult {
        if self.in_plan_mode() {
            return RunResult {
                status: RunStatus::Error,
                summary: String::new(),
                error: Some("Computer use is disabled in Plan mode.".into()),
                turns: 0,
                commands: 0,
                instant: false,
            };
        }

        let mode = self.backend.mode();
        let start = Instant::now();

        // 1. Instant command fast-path (~1-20 ms, zero LLM call)
        let instant_hit = self
            .instant_memory
            .lock()
            .ok()
            .and_then(|mem| match_instant(task, &mem));
        if let Some(matched) = instant_hit {
            if mode.can_act() {
                let mut executed = 0usize;
                for cmd in &matched.commands {
                    match self.authorize_command(cmd, &[], None, true).await {
                        Ok(()) => {}
                        Err(reason) => {
                            return RunResult {
                                status: RunStatus::Stopped,
                                summary: reason.clone(),
                                error: Some(reason),
                                turns: 0,
                                commands: executed,
                                instant: true,
                            };
                        }
                    }
                    let dummy_map = Mapping {
                        region: [0.0, 0.0, 1.0, 1.0],
                        frame_w: 1,
                        frame_h: 1,
                    };
                    let outcome = self
                        .dispatch_single(
                            cmd,
                            &dummy_map,
                            CoordSpace::Pixels,
                            None,
                            &ElementTable::default(),
                            None,
                        )
                        .await;
                    match outcome {
                        Ok(via) => {
                            executed += 1;
                            on_event(BrainEvent::Command {
                                turn: 0,
                                command: cmd.describe(),
                                via: via.to_string(),
                                ok: true,
                                detail: matched.reply.clone(),
                            });
                        }
                        Err(err) => {
                            return RunResult {
                                status: RunStatus::Error,
                                summary: String::new(),
                                error: Some(err),
                                turns: 0,
                                commands: executed,
                                instant: true,
                            };
                        }
                    }
                }
                if matched.repeatable {
                    if let Ok(mut mem) = self.instant_memory.lock() {
                        mem.last = Some(matched.clone());
                    }
                }
                on_event(BrainEvent::Reply {
                    text: matched.reply.clone(),
                    first: true,
                });
                return RunResult {
                    status: RunStatus::Done,
                    summary: matched.reply,
                    error: None,
                    turns: 0,
                    commands: executed,
                    instant: true,
                };
            }
        }

        // 2. Streaming vision-planner loop
        let space = self.space();
        let mut confirmed: Vec<String> = Vec::new();
        let mut feedback: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut extra_images: Vec<(String, Vec<u8>)> = Vec::new();
        let mut total_commands = 0usize;
        let mut consecutive_refused_turns = 0usize;
        let mut last_repeat_sig: Option<(String, usize)> = None;
        let mut replied = false;
        let mut last_user_events = self.backend.user_input_count();

        for turn in 1..=self.config.max_turns {
            if self.stopped(cancel) {
                return RunResult {
                    status: RunStatus::Stopped,
                    summary: "Stopped.".into(),
                    error: None,
                    turns: turn - 1,
                    commands: total_commands,
                    instant: false,
                };
            }
            if start.elapsed().as_secs_f64() > self.config.max_seconds {
                return RunResult {
                    status: RunStatus::Timeout,
                    summary: "Timed out.".into(),
                    error: Some("Computer run reached time limit.".into()),
                    turns: turn - 1,
                    commands: total_commands,
                    instant: false,
                };
            }

            // Detect user takeover between turns (Freefall arbiter)
            let cur_user_events = self.backend.user_input_count();
            if turn > 1 && cur_user_events > last_user_events && mode == Mode::Drive {
                let _ = self.backend.let_go().await;
                on_event(BrainEvent::Progress(
                    "User took control; waiting for idle…".into(),
                ));
                let wait_start = Instant::now();
                while self.backend.user_idle_secs() < 1.5
                    && wait_start.elapsed() < Duration::from_secs(10)
                    && !self.stopped(cancel)
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                last_user_events = self.backend.user_input_count();
                feedback.push(
                    "The user interacted with the computer; re-check the screen before acting."
                        .into(),
                );
            }

            on_event(BrainEvent::Progress(format!("Observing (turn {turn})…")));
            let obs = match self.backend.observe(start.elapsed().as_secs_f64()).await {
                Ok(obs) => obs,
                Err(err) => {
                    return RunResult {
                        status: RunStatus::Error,
                        summary: String::new(),
                        error: Some(err),
                        turns: turn,
                        commands: total_commands,
                        instant: false,
                    };
                }
            };

            let (frame_w, frame_h, mapping, cursor_frame_px) = match &obs.frame {
                Some(f) => {
                    let m = f.mapping();
                    let cur = obs.cursor_global.map(|(gx, gy)| m.from_global(gx, gy));
                    (f.width, f.height, m, cur)
                }
                None => (
                    1,
                    1,
                    Mapping {
                        region: [0.0, 0.0, 1.0, 1.0],
                        frame_w: 1,
                        frame_h: 1,
                    },
                    None,
                ),
            };

            let table = build_element_table(&obs.elements, frame_w, frame_h, space);
            let sys = system_prompt(PromptOptions {
                mode,
                space,
                has_elements: !table.lines.is_empty(),
                is_private: self.backend.is_private(),
            });
            let ctx_text = build_context(&ContextInput {
                task,
                mode,
                space,
                target_name: &obs.target_title,
                frame: obs.frame.as_ref(),
                minimized: obs.minimized,
                password_visible: obs.password_visible || table.password_detected,
                cursor_frame_px,
                element_lines: &table.lines,
                elements_truncated: table.truncated,
                held: &obs.held,
                confirmed: &confirmed,
                feedback: &feedback,
                notes: &notes,
                turn,
                max_turns: self.config.max_turns,
            });
            feedback.clear();

            // Build multimodal user message: context + main JPEG + any `inspect` zoom crops.
            let mut content = vec![json!({"type": "text", "text": ctx_text})];
            if let Some(frame) = &obs.frame {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.jpeg);
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/jpeg",
                        "data": b64,
                    }
                }));
            }
            for (label, jpeg) in extra_images.drain(..) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                content.push(json!({"type": "text", "text": label}));
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/jpeg",
                        "data": b64,
                    }
                }));
            }

            let req = TurnRequest {
                model: self.model.clone(),
                system: Some(SystemPrompt::new(sys)),
                messages: vec![Message {
                    role: "user".into(),
                    content,
                }],
                tools: Vec::new(),
                allow_tool_use: false,
                max_tokens: self.config.max_tokens,
                effort: None,
                thinking: false,
                provider_session: None,
                interaction: None,
                cancel: cancel.cloned(),
            };

            on_event(BrainEvent::Progress(format!("Planning (turn {turn})…")));

            // Stream tokens AND dispatch each parsed line LIVE via tokio::join!
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Result<Command, Rejected>>();
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<BrainEvent>();
            let parser_state = Mutex::new(LineParser::new());

            let stream_fut = async {
                let mut sink = |ev: StreamEvent<'_>| {
                    if let StreamEvent::Text(delta) = ev {
                        if let Ok(mut parser) = parser_state.lock() {
                            for parsed in parser.feed(delta) {
                                let _ = cmd_tx.send(parsed);
                            }
                        }
                    }
                };
                let completion = self.provider.stream_turn(&req, &mut sink).await;
                if let Ok(mut parser) = parser_state.lock() {
                    for parsed in parser.finish() {
                        let _ = cmd_tx.send(parsed);
                    }
                }
                drop(cmd_tx);
                completion
            };

            let mut turn_mutated = false;
            let mut turn_done: Option<String> = None;
            let mut turn_asked: Option<String> = None;
            let mut turn_showed_guide = false;
            let mut turn_inspected = false;
            let mut turn_commands = 0usize;
            let mut turn_refused = 0usize;
            let mut turn_accepted = 0usize;
            let mut turn_strokes = 0usize;
            let mut stroke_points = 0usize;
            let mut mouse_held_in_turn = false;
            let mut turn_feedback: Vec<String> = Vec::new();
            let mut turn_notes: Vec<String> = Vec::new();
            let mut turn_confirmed: Vec<String> = Vec::new();
            let mut turn_inspect_crops: Vec<(String, Vec<u8>)> = Vec::new();
            let mut held_live = obs.held.clone();
            let mut abort_err: Option<String> = None;

            let exec_fut = async {
                while let Some(item) = cmd_rx.recv().await {
                    if self.stopped(cancel) {
                        break;
                    }
                    let cmd = match item {
                        Ok(c) => c,
                        Err(rej) => {
                            turn_feedback.push(format!(
                                "Ignored invalid line {:?}: {}. Reply with valid command lines only.",
                                rej.raw.chars().take(60).collect::<String>(),
                                rej.reason
                            ));
                            continue;
                        }
                    };

                    // Freefall drawing stroke & move-point caps
                    if matches!(cmd, Command::Drag { .. } | Command::HoldMouse { .. }) {
                        if turn_strokes >= MAX_STROKES_PER_TURN {
                            turn_feedback.push(format!(
                                "Stroke cap ({MAX_STROKES_PER_TURN}) reached this turn; continue next turn."
                            ));
                            continue;
                        }
                        turn_strokes += 1;
                        if matches!(cmd, Command::HoldMouse { .. }) {
                            mouse_held_in_turn = true;
                            stroke_points = 0;
                        }
                    } else if matches!(cmd, Command::Move { .. }) && mouse_held_in_turn {
                        stroke_points += 1;
                        if stroke_points > MAX_STROKE_POINTS {
                            turn_feedback.push(format!(
                                "Stroke move-point cap ({MAX_STROKE_POINTS}) reached; release mouse or finish next turn."
                            ));
                            continue;
                        }
                    } else if matches!(cmd, Command::ReleaseMouse { .. } | Command::ReleaseAll) {
                        mouse_held_in_turn = false;
                    }

                    // Repeat-action stuck guard
                    if let Some(sig) = cmd.repeat_signature() {
                        if let Some((prev_sig, count)) = &last_repeat_sig {
                            if prev_sig == &sig && *count >= 2 {
                                turn_feedback.push(format!(
                                    "Skipped repeated command '{sig}' (already tried twice with no progress). Try a different action or shortcut."
                                ));
                                turn_refused += 1;
                                continue;
                            }
                        }
                    }

                    // SafetyGate + offline local button-risk check + Approver
                    let target_el = match &cmd {
                        Command::PressElement { id }
                        | Command::TypeElement { id, .. }
                        | Command::FocusElement { id } => table.get(*id),
                        _ => None,
                    };
                    if let Err(reason) = self
                        .authorize_command(&cmd, &held_live, target_el, false)
                        .await
                    {
                        turn_refused += 1;
                        turn_feedback.push(format!("Refused {}: {reason}", cmd.describe()));
                        let _ = ev_tx.send(BrainEvent::Command {
                            turn,
                            command: cmd.describe(),
                            via: "refused".into(),
                            ok: false,
                            detail: reason,
                        });
                        continue;
                    }

                    // Handle non-hardware commands locally
                    match &cmd {
                        Command::Note { text } => {
                            turn_notes.push(text.clone());
                            turn_accepted += 1;
                            continue;
                        }
                        Command::Say { text } => {
                            turn_accepted += 1;
                            let first = !replied;
                            replied = true;
                            let _ = ev_tx.send(BrainEvent::Reply {
                                text: text.clone(),
                                first,
                            });
                            turn_confirmed.push(cmd.describe());
                            if text.trim().ends_with('?') {
                                turn_asked = Some(text.clone());
                            }
                            continue;
                        }
                        Command::Answer { text } => {
                            turn_accepted += 1;
                            turn_showed_guide = true;
                            let first = !replied;
                            replied = true;
                            let _ = ev_tx.send(BrainEvent::Reply {
                                text: text.clone(),
                                first,
                            });
                            turn_confirmed.push(cmd.describe());
                            continue;
                        }
                        Command::Done { summary } => {
                            turn_accepted += 1;
                            turn_done = Some(summary.clone());
                            if !replied && !summary.trim().is_empty() {
                                replied = true;
                                let _ = ev_tx.send(BrainEvent::Reply {
                                    text: summary.clone(),
                                    first: true,
                                });
                            }
                            continue;
                        }
                        Command::Inspect { x, y, w, h } => {
                            let (px, py) = space.to_frame_px(*x, *y, frame_w, frame_h);
                            let (pw, ph) = match space {
                                CoordSpace::Pixels => (*w, *h),
                                CoordSpace::Norm1000 => {
                                    (*w * frame_w as f64 / 1000.0, *h * frame_h as f64 / 1000.0)
                                }
                            };
                            match self
                                .backend
                                .crop_latest_jpeg(
                                    px.round() as u32,
                                    py.round() as u32,
                                    pw.round().max(16.0) as u32,
                                    ph.round().max(16.0) as u32,
                                )
                                .await
                            {
                                Ok(jpeg) => {
                                    turn_inspected = true;
                                    turn_accepted += 1;
                                    turn_inspect_crops.push((
                                        format!(
                                            "Zoomed inspect crop at ({:.0},{:.0} {:.0}x{:.0}):",
                                            x, y, w, h
                                        ),
                                        jpeg,
                                    ));
                                    let _ = ev_tx.send(BrainEvent::Command {
                                        turn,
                                        command: cmd.describe(),
                                        via: "inspect".into(),
                                        ok: true,
                                        detail: "Zoom crop queued for next turn".into(),
                                    });
                                }
                                Err(err) => {
                                    turn_feedback.push(format!("inspect failed: {err}"));
                                }
                            }
                            continue;
                        }
                        Command::InspectElement { id } => {
                            if let Some(el) = table.get(*id) {
                                let [ex, ey, ew, eh] = el.node.rect_px;
                                let pad = 24.0;
                                let cx = (ex - pad).max(0.0) as u32;
                                let cy = (ey - pad).max(0.0) as u32;
                                let cw = (ew + pad * 2.0).max(32.0) as u32;
                                let ch = (eh + pad * 2.0).max(32.0) as u32;
                                if let Ok(jpeg) =
                                    self.backend.crop_latest_jpeg(cx, cy, cw, ch).await
                                {
                                    turn_inspected = true;
                                    turn_accepted += 1;
                                    turn_inspect_crops
                                        .push((format!("Zoomed inspect crop of #{id}:"), jpeg));
                                }
                            } else {
                                turn_feedback.push(format!("inspect #{id} failed: stale_target"));
                            }
                            continue;
                        }
                        _ => {}
                    }

                    let _ = ev_tx.send(BrainEvent::Progress(cmd.describe()));
                    match self
                        .dispatch_single(
                            &cmd,
                            &mapping,
                            space,
                            obs.cursor_global,
                            &table,
                            obs.frame.as_ref(),
                        )
                        .await
                    {
                        Ok(via) => {
                            turn_commands += 1;
                            turn_accepted += 1;
                            if cmd.is_mutating() {
                                turn_mutated = true;
                            }
                            if matches!(
                                cmd,
                                Command::Point { .. }
                                    | Command::PointElement { .. }
                                    | Command::Box { .. }
                                    | Command::BoxElement { .. }
                                    | Command::Circle { .. }
                                    | Command::Arrow { .. }
                                    | Command::ClearOverlay
                            ) {
                                turn_showed_guide = true;
                            }
                            match &cmd {
                                Command::HoldKey { key } => {
                                    if !held_live.contains(key) {
                                        held_live.push(key.clone());
                                    }
                                }
                                Command::ReleaseKey { key } => {
                                    held_live.retain(|k| k != key);
                                }
                                Command::ReleaseAll => held_live.clear(),
                                _ => {}
                            }
                            if let Some(sig) = cmd.repeat_signature() {
                                match &mut last_repeat_sig {
                                    Some((prev, count)) if prev == &sig => *count += 1,
                                    _ => last_repeat_sig = Some((sig, 1)),
                                }
                            }
                            turn_confirmed.push(cmd.describe());
                            let _ = ev_tx.send(BrainEvent::Command {
                                turn,
                                command: cmd.describe(),
                                via: via.to_string(),
                                ok: true,
                                detail: via.to_string(),
                            });
                        }
                        Err(err) => {
                            turn_feedback.push(format!("{} failed: {err}", cmd.describe()));
                            let _ = ev_tx.send(BrainEvent::Command {
                                turn,
                                command: cmd.describe(),
                                via: "error".into(),
                                ok: false,
                                detail: err.clone(),
                            });
                            if err.contains("no longer available") || err.contains("disconnected") {
                                abort_err = Some(err);
                                break;
                            }
                        }
                    }
                }
            };

            let (completion, ()) = tokio::join!(stream_fut, exec_fut);
            drop(ev_tx);
            while let Ok(ev) = ev_rx.try_recv() {
                on_event(ev);
            }

            match completion {
                Ok(comp) => {
                    if let Ok(mut ledger) = self.ledger.lock() {
                        ledger.record(self.provider.id(), &self.model, &comp);
                    }
                }
                Err(err) => {
                    return RunResult {
                        status: if cancel.is_some_and(CancelToken::is_cancelled) {
                            RunStatus::Stopped
                        } else {
                            RunStatus::Error
                        },
                        summary: String::new(),
                        error: Some(err.turn_message()),
                        turns: turn,
                        commands: total_commands + turn_commands,
                        instant: false,
                    };
                }
            }

            total_commands += turn_commands;
            confirmed.extend(turn_confirmed);
            feedback.extend(turn_feedback);
            notes.extend(turn_notes);
            extra_images.extend(turn_inspect_crops);

            if let Some(err) = abort_err {
                return RunResult {
                    status: RunStatus::Error,
                    summary: String::new(),
                    error: Some(err),
                    turns: turn,
                    commands: total_commands,
                    instant: false,
                };
            }

            if self.stopped(cancel) {
                return RunResult {
                    status: RunStatus::Stopped,
                    summary: "Stopped.".into(),
                    error: None,
                    turns: turn,
                    commands: total_commands,
                    instant: false,
                };
            }

            if turn_refused > 0 && turn_accepted == 0 {
                consecutive_refused_turns += 1;
                if consecutive_refused_turns >= REFUSED_TURNS_LIMIT {
                    return RunResult {
                        status: RunStatus::Stopped,
                        summary: "Stopped after repeated refused actions.".into(),
                        error: Some("Stopped after 3 consecutive refused turns.".into()),
                        turns: turn,
                        commands: total_commands,
                        instant: false,
                    };
                }
            } else {
                consecutive_refused_turns = 0;
            }

            // Guide & Watch stop once they have answered/annotated (unless they asked to `inspect`).
            if (mode.is_guide() || mode.is_watch())
                && (turn_showed_guide || turn_done.is_some())
                && !turn_inspected
            {
                return RunResult {
                    status: RunStatus::Done,
                    summary: turn_done.unwrap_or_else(|| "Done.".into()),
                    error: None,
                    turns: turn,
                    commands: total_commands,
                    instant: false,
                };
            }

            if let Some(question) = turn_asked {
                if turn_done.is_none() && !turn_mutated {
                    return RunResult {
                        status: RunStatus::Asked,
                        summary: question,
                        error: None,
                        turns: turn,
                        commands: total_commands,
                        instant: false,
                    };
                }
            }

            // ChangeGate settle wait after mutating commands (bounded 1.5s, returns immediately on screen change)
            let changed = if turn_mutated {
                self.wait_for_screen_change(obs.frame.as_ref(), start, cancel)
                    .await
            } else {
                true
            };

            if turn_mutated && !changed && !obs.minimized {
                feedback.push(
                    "The last action produced no visible change on screen. Check coordinates, focus, or try another approach (e.g. keyboard shortcut or Drive mode)."
                        .into(),
                );
            } else if turn_mutated && changed {
                // Screen changed -> reset repeat counter.
                last_repeat_sig = None;
            }

            if let Some(summary) = turn_done {
                if turn_mutated && !changed && !obs.minimized && turn < self.config.max_turns {
                    // Freefall #624: do not accept `done` when the turn's own action had zero visible effect.
                    feedback.push(
                        "You wrote done, but your last action changed nothing on screen. Verify the screen: if already complete, emit done alone; otherwise try another way."
                            .into(),
                    );
                    continue;
                }
                return RunResult {
                    status: RunStatus::Done,
                    summary,
                    error: None,
                    turns: turn,
                    commands: total_commands,
                    instant: false,
                };
            }

            if turn_accepted == 0 && turn_refused == 0 {
                feedback.push(
                    "No valid command lines were found in your last reply. Emit command lines only, ending with `done \"summary\"` when finished."
                        .into(),
                );
            }
        }

        RunResult {
            status: RunStatus::MaxTurns,
            summary: format!("Reached max turns ({}).", self.config.max_turns),
            error: Some(format!("Stopped after {} turns.", self.config.max_turns)),
            turns: self.config.max_turns,
            commands: total_commands,
            instant: false,
        }
    }

    fn stopped(&self, cancel: Option<&CancelToken>) -> bool {
        cancel.is_some_and(CancelToken::is_cancelled) || self.backend.kill_triggered()
    }

    /// Wait up to `CHANGE_GATE_MAX_MS` for the screen thumbnail to diverge from
    /// `before`, returning `true` immediately as soon as the UI responds.
    async fn wait_for_screen_change(
        &self,
        before: Option<&Frame>,
        start: Instant,
        cancel: Option<&CancelToken>,
    ) -> bool {
        let Some(before) = before else {
            tokio::time::sleep(Duration::from_millis(180)).await;
            return true;
        };
        let deadline = Instant::now() + Duration::from_millis(CHANGE_GATE_MAX_MS);
        // Short initial settle pause so clicks/drags have started rendering.
        tokio::time::sleep(Duration::from_millis(90)).await;
        while Instant::now() < deadline && !self.stopped(cancel) {
            if let Ok(Some(after)) = self
                .backend
                .grab_frame_only(start.elapsed().as_secs_f64())
                .await
            {
                if before.thumb_mad(&after) >= CHANGE_GATE_MAD_THRESHOLD {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(CHANGE_GATE_POLL_MS)).await;
        }
        false
    }

    async fn authorize_command(
        &self,
        cmd: &Command,
        held_keys: &[String],
        target_element: Option<&crate::computer::AxElement>,
        is_instant: bool,
    ) -> Result<(), String> {
        let mode = self.backend.mode();
        let decision = check_command(cmd, mode, held_keys);
        match decision {
            Decision::Deny(reason) => return Err(reason),
            Decision::Confirm(reason) => {
                // Always ask the user for destructive/high-risk commands even when `live`!
                return self.ask_user_approval(cmd, Some(&reason)).await;
            }
            Decision::Allow => {}
        }

        // Offline local button-risk check (Freefall decide/local.py): catches
        // Send/Delete/Buy/Pay/Checkout buttons in <0.1 ms with zero extra model calls.
        if let Some(el) = target_element {
            match check_element_action(cmd, el) {
                Decision::Deny(reason) => return Err(reason),
                Decision::Confirm(reason) => {
                    return self.ask_user_approval(cmd, Some(&reason)).await;
                }
                Decision::Allow => {}
            }
        }

        // Non-mutating communication/inspect/guide commands don't need per-line approval cards.
        if !cmd.is_mutating() {
            return Ok(());
        }

        if self.config.live && !is_instant {
            return Ok(());
        }
        if self.config.live && is_instant {
            return Ok(());
        }

        // Ask-each-time mode: route through Zest's Approver.
        self.ask_user_approval(cmd, None).await
    }

    async fn ask_user_approval(
        &self,
        cmd: &Command,
        extra_reason: Option<&str>,
    ) -> Result<(), String> {
        if self.in_plan_mode() {
            return Err("Blocked in Plan mode.".into());
        }
        let summary = match extra_reason {
            Some(why) => format!("{:?} · {} — {why}", self.backend.mode(), cmd.describe()),
            None => format!("{:?} · {}", self.backend.mode(), cmd.describe()),
        };
        let req = ApprovalRequest {
            approval_id: crate::thread::new_id("comp"),
            tool_name: "computer".into(),
            tool_call_id: crate::thread::new_id("step"),
            risk: ToolRisk::Sensitive,
            preview: ApprovalPreview {
                path: self.backend.target_name(),
                summary,
                diff: String::new(),
            },
        };
        match self.approver.decide(&req).await {
            ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => Ok(()),
            ApprovalDecision::Deny => Err("User denied action.".into()),
        }
    }

    async fn dispatch_single(
        &self,
        cmd: &Command,
        mapping: &Mapping,
        space: CoordSpace,
        cursor_global: Option<(f64, f64)>,
        table: &ElementTable,
        frame: Option<&Frame>,
    ) -> Result<&'static str, String> {
        match cmd {
            Command::PressElement { id } => {
                let el = table
                    .get(*id)
                    .ok_or_else(|| format!("stale_target: element #{id} not in current table"))?;
                match self.backend.act_element(el, &AxAction::Press).await {
                    Ok(via) => Ok(via),
                    Err(ax_err) if self.backend.mode() == Mode::Drive => {
                        // Fallback in Drive mode: click the element's exact center if UIA Invoke/Toggle wasn't supported!
                        let (gx, gy) = mapping.to_global(el.center_px.0, el.center_px.1);
                        let click_cmd = Command::Click {
                            x: Some(el.center_px.0),
                            y: Some(el.center_px.1),
                            button: crate::computer::lines::MouseButton::Left,
                            count: 1,
                        };
                        let evs =
                            plan_command(&click_cmd, mapping, CoordSpace::Pixels, Some((gx, gy)));
                        self.backend
                            .post_events(&evs)
                            .await
                            .map_err(|e| format!("{ax_err}; click fallback failed: {e}"))
                    }
                    Err(err) => Err(err),
                }
            }
            Command::TypeElement { id, text } => {
                let el = table
                    .get(*id)
                    .ok_or_else(|| format!("stale_target: element #{id} not in current table"))?;
                match self
                    .backend
                    .act_element(el, &AxAction::Insert(text.clone()))
                    .await
                {
                    Ok(via) => Ok(via),
                    Err(ax_err) if self.backend.mode() == Mode::Drive => {
                        let click_cmd = Command::Click {
                            x: Some(el.center_px.0),
                            y: Some(el.center_px.1),
                            button: crate::computer::lines::MouseButton::Left,
                            count: 1,
                        };
                        let mut evs =
                            plan_command(&click_cmd, mapping, CoordSpace::Pixels, cursor_global);
                        evs.push(crate::computer::plan::PlannedEvent::Pause { ms: 60 });
                        evs.push(crate::computer::plan::PlannedEvent::TypeText {
                            text: text.clone(),
                        });
                        self.backend
                            .post_events(&evs)
                            .await
                            .map_err(|e| format!("{ax_err}; click+type fallback failed: {e}"))
                    }
                    Err(err) => Err(err),
                }
            }
            Command::FocusElement { id } => {
                let el = table
                    .get(*id)
                    .ok_or_else(|| format!("stale_target: element #{id} not in current table"))?;
                self.backend.act_element(el, &AxAction::Focus).await
            }
            Command::Open { target } => {
                self.backend.open_target(target).await?;
                Ok("open")
            }
            Command::Restore => {
                self.backend.set_window_state(false).await?;
                Ok("window-restore")
            }
            Command::Maximize => {
                self.backend.set_window_state(true).await?;
                Ok("window-maximize")
            }
            Command::ReleaseAll => {
                self.backend.let_go().await?;
                Ok("release-all")
            }
            Command::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                Ok("wait")
            }
            Command::Point { x, y, label } => {
                let (gx, gy) = mapping.model_to_global(space, *x, *y);
                self.backend
                    .show_overlay(GuideOverlay::Point {
                        x: gx.round() as i32,
                        y: gy.round() as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::PointElement { id, label } => {
                let el = table
                    .get(*id)
                    .ok_or_else(|| format!("stale_target: element #{id}"))?;
                let (gx, gy) = mapping.to_global(el.center_px.0, el.center_px.1);
                self.backend
                    .show_overlay(GuideOverlay::Point {
                        x: gx.round() as i32,
                        y: gy.round() as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::Box { x, y, w, h, label } => {
                let (gx1, gy1) = mapping.model_to_global(space, *x, *y);
                let (gx2, gy2) = mapping.model_to_global(space, *x + *w, *y + *h);
                self.backend
                    .show_overlay(GuideOverlay::Box {
                        x: gx1.round() as i32,
                        y: gy1.round() as i32,
                        w: (gx2 - gx1).round().max(8.0) as i32,
                        h: (gy2 - gy1).round().max(8.0) as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::BoxElement { id, label } => {
                let el = table
                    .get(*id)
                    .ok_or_else(|| format!("stale_target: element #{id}"))?;
                let [ex, ey, ew, eh] = el.node.rect_px;
                let (gx1, gy1) = mapping.to_global(ex, ey);
                let (gx2, gy2) = mapping.to_global(ex + ew, ey + eh);
                self.backend
                    .show_overlay(GuideOverlay::Box {
                        x: gx1.round() as i32,
                        y: gy1.round() as i32,
                        w: (gx2 - gx1).round().max(8.0) as i32,
                        h: (gy2 - gy1).round().max(8.0) as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::Circle { x, y, r, label } => {
                let (gx, gy) = mapping.model_to_global(space, *x, *y);
                let scale_x = frame
                    .map(|f| {
                        f.region[2]
                            / if space == CoordSpace::Norm1000 {
                                1000.0
                            } else {
                                f.width.max(1) as f64
                            }
                    })
                    .unwrap_or(1.0);
                self.backend
                    .show_overlay(GuideOverlay::Circle {
                        x: gx.round() as i32,
                        y: gy.round() as i32,
                        r: (*r * scale_x).round().max(8.0) as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::Arrow {
                x1,
                y1,
                x2,
                y2,
                label,
            } => {
                let (gx1, gy1) = mapping.model_to_global(space, *x1, *y1);
                let (gx2, gy2) = mapping.model_to_global(space, *x2, *y2);
                self.backend
                    .show_overlay(GuideOverlay::Arrow {
                        x1: gx1.round() as i32,
                        y1: gy1.round() as i32,
                        x2: gx2.round() as i32,
                        y2: gy2.round() as i32,
                        label: label.clone(),
                    })
                    .await?;
                Ok("overlay")
            }
            Command::ClearOverlay => {
                self.backend.show_overlay(GuideOverlay::Clear).await?;
                Ok("overlay")
            }
            _ => {
                let events = plan_command(cmd, mapping, space, cursor_global);
                if events.is_empty() {
                    return Ok("noop");
                }
                self.backend.post_events(&events).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::types::Usage;
    use crate::auth::AuthStatus;
    use crate::computer::{AxElement, AxNode, Observation};
    use crate::error::Result;
    use crate::provider::{Completion, ModelSpec};
    use crate::tools::approval::AllowApprover;
    use async_trait::async_trait;

    struct FakeBackend {
        mode: Mode,
        events: Mutex<Vec<String>>,
        frame_tick: Mutex<u8>,
        let_go_calls: Mutex<usize>,
    }

    impl FakeBackend {
        fn new(mode: Mode) -> Self {
            Self {
                mode,
                events: Mutex::new(Vec::new()),
                frame_tick: Mutex::new(0),
                let_go_calls: Mutex::new(0),
            }
        }
        fn fake_frame(&self, val: u8) -> Frame {
            Frame {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1000,
                height: 1000,
                region: [0.0, 0.0, 1000.0, 1000.0],
                display_id: 1,
                owner: None,
                timestamp_s: 0.1,
                thumb: vec![val; 64 * 36],
            }
        }
    }

    #[async_trait]
    impl ComputerBackend for FakeBackend {
        fn mode(&self) -> Mode {
            self.mode
        }
        fn target_name(&self) -> String {
            "Discord".into()
        }
        fn is_private(&self) -> bool {
            true
        }
        async fn observe(&self, _ts: f64) -> std::result::Result<Observation, String> {
            let v = *self.frame_tick.lock().unwrap();
            Ok(Observation {
                frame: Some(self.fake_frame(v)),
                elements: vec![AxNode {
                    role: "button".into(),
                    name: "Mute".into(),
                    rect_px: [100.0, 200.0, 80.0, 30.0],
                    enabled: true,
                    ..Default::default()
                }],
                cursor_global: Some((50.0, 50.0)),
                held: vec![],
                minimized: false,
                password_visible: false,
                target_title: "Discord".into(),
            })
        }
        async fn grab_frame_only(&self, _ts: f64) -> std::result::Result<Option<Frame>, String> {
            let v = *self.frame_tick.lock().unwrap();
            Ok(Some(self.fake_frame(v)))
        }
        async fn crop_latest_jpeg(
            &self,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
        ) -> std::result::Result<Vec<u8>, String> {
            Ok(vec![0xFF, 0xD8, 0xFF, 0xD9])
        }
        async fn post_events(
            &self,
            evs: &[crate::computer::PlannedEvent],
        ) -> std::result::Result<&'static str, String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("post:{}", evs.len()));
            let mut tick = self.frame_tick.lock().unwrap();
            *tick = tick.wrapping_add(40);
            Ok("sendinput")
        }
        async fn act_element(
            &self,
            el: &AxElement,
            _: &AxAction,
        ) -> std::result::Result<&'static str, String> {
            self.events.lock().unwrap().push(format!("ax:#{}", el.id));
            let mut tick = self.frame_tick.lock().unwrap();
            *tick = tick.wrapping_add(40);
            Ok("ax-press")
        }
        async fn open_target(&self, target: &str) -> std::result::Result<String, String> {
            self.events.lock().unwrap().push(format!("open:{target}"));
            Ok("ok".into())
        }
        async fn set_window_state(&self, max: bool) -> std::result::Result<String, String> {
            self.events.lock().unwrap().push(if max {
                "maximize".into()
            } else {
                "restore".into()
            });
            Ok("ok".into())
        }
        async fn show_overlay(&self, _: GuideOverlay) -> std::result::Result<(), String> {
            Ok(())
        }
        async fn let_go(&self) -> std::result::Result<Vec<String>, String> {
            *self.let_go_calls.lock().unwrap() += 1;
            Ok(vec![])
        }
    }

    struct ScriptedProvider {
        chunks: Vec<String>,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn id(&self) -> &str {
            "deepseek"
        }
        fn default_model(&self) -> &str {
            "deepseek-flash"
        }
        fn models(&self) -> Vec<ModelSpec> {
            vec![]
        }
        fn auth_status(&self) -> AuthStatus {
            AuthStatus::Ready { account: None }
        }
        async fn stream_turn(
            &self,
            req: &TurnRequest,
            on_event: &mut (dyn for<'a> FnMut(StreamEvent<'a>) + Send),
        ) -> Result<Completion> {
            assert!(!req.thinking, "Freefall Brain must disable thinking");
            assert!(req.tools.is_empty(), "Freefall Brain sends zero JSON tools");
            *self.calls.lock().unwrap() += 1;
            let mut full = String::new();
            for c in &self.chunks {
                full.push_str(c);
                on_event(StreamEvent::Text(c));
            }
            Ok(Completion {
                content: vec![json!({"type": "text", "text": full})],
                stop_reason: Some("end_turn".into()),
                usage: Usage::default(),
                usage_available: false,
                limits: None,
                served_model: Some("deepseek-flash".into()),
                provider_session: None,
            })
        }
    }

    #[tokio::test]
    async fn instant_command_executes_with_zero_llm_calls() {
        let backend = Arc::new(FakeBackend::new(Mode::Drive));
        let provider = Arc::new(ScriptedProvider {
            chunks: vec!["done \"should not run\"\n".into()],
            calls: Mutex::new(0),
        });
        let brain = Brain::new(
            backend.clone(),
            provider.clone(),
            "deepseek-flash",
            Arc::new(Mutex::new(Ledger::default())),
            Arc::new(AllowApprover),
            Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Auto))),
            BrainConfig {
                live: true,
                ..Default::default()
            },
        );
        let res = brain.run("scroll down", None, |_| {}).await;
        assert_eq!(res.status, RunStatus::Done);
        assert!(res.instant);
        assert_eq!(*provider.calls.lock().unwrap(), 0);
        assert_eq!(backend.events.lock().unwrap().len(), 1);
        assert_eq!(*backend.let_go_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn streaming_brain_executes_lines_live_and_finishes() {
        let backend = Arc::new(FakeBackend::new(Mode::Drive));
        let provider = Arc::new(ScriptedProvider {
            chunks: vec![
                "press #1\n".into(),
                "drag 200 300 600 400\n".into(),
                "done \"Moved user\"\n".into(),
            ],
            calls: Mutex::new(0),
        });
        let brain = Brain::new(
            backend.clone(),
            provider.clone(),
            "deepseek-flash",
            Arc::new(Mutex::new(Ledger::default())),
            Arc::new(AllowApprover),
            Arc::new(Mutex::new(ApprovalPolicy::new(ApprovalMode::Auto))),
            BrainConfig {
                live: true,
                ..Default::default()
            },
        );
        let mut replies = Vec::new();
        let res = brain
            .run("Drag item", None, |ev| {
                if let BrainEvent::Reply { text, .. } = ev {
                    replies.push(text);
                }
            })
            .await;
        assert_eq!(res.status, RunStatus::Done);
        assert_eq!(res.commands, 2);
        assert_eq!(replies, vec!["Moved user"]);
        assert_eq!(
            backend.events.lock().unwrap().as_slice(),
            ["ax:#1", "post:1"]
        );
        assert_eq!(*backend.let_go_calls.lock().unwrap(), 1);
    }
}
