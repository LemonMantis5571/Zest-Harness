//! Streaming line-command parser, 1:1 port of `freefall/clients/brain/lines`.
//!
//! Each line emitted by the vision planner is parsed the instant its `\n`
//! arrives, normalized into canonical key names, and converted from `norm1000`
//! (0–1000 grid) to frame pixels when needed.

use serde::{Deserialize, Serialize};

/// Maximum drawing strokes allowed in a single planner turn (Freefall cap).
pub const MAX_STROKES_PER_TURN: usize = 6;
/// Maximum move points per freehand stroke (Freefall cap).
pub const MAX_STROKE_POINTS: usize = 40;
/// Maximum typed text length in characters per `type` command.
pub const MAX_TYPE_CHARS: usize = 2_000;
/// Maximum `wait` duration in milliseconds.
pub const MAX_WAIT_MS: u64 = 10_000;

/// Coordinate space the model writes coordinates in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoordSpace {
    /// Raw pixels in the attached screenshot (`0..width`, `0..height`).
    Pixels,
    /// Normalized 0–1000 grid over the attached screenshot (DeepSeek Flash, Gemini, Qwen-VL, Holo).
    Norm1000,
}

impl CoordSpace {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pixels => "pixels",
            Self::Norm1000 => "norm1000",
        }
    }

    /// Convert a model coordinate `(x, y)` into screenshot pixel coordinates.
    pub fn to_frame_px(self, x: f64, y: f64, frame_w: u32, frame_h: u32) -> (f64, f64) {
        match self {
            Self::Pixels => (
                x.clamp(0.0, (frame_w.saturating_sub(1)) as f64),
                y.clamp(0.0, (frame_h.saturating_sub(1)) as f64),
            ),
            Self::Norm1000 => (
                (x.clamp(0.0, 1000.0) * frame_w as f64 / 1000.0)
                    .clamp(0.0, (frame_w.saturating_sub(1)) as f64),
                (y.clamp(0.0, 1000.0) * frame_h as f64 / 1000.0)
                    .clamp(0.0, (frame_h.saturating_sub(1)) as f64),
            ),
        }
    }

    /// Convert a screenshot pixel coordinate `(px, py)` into the model's coordinate space.
    pub fn from_frame_px(self, px: f64, py: f64, frame_w: u32, frame_h: u32) -> (i32, i32) {
        match self {
            Self::Pixels => (px.round() as i32, py.round() as i32),
            Self::Norm1000 => (
                (px * 1000.0 / frame_w.max(1) as f64)
                    .round()
                    .clamp(0.0, 1000.0) as i32,
                (py * 1000.0 / frame_h.max(1) as f64)
                    .round()
                    .clamp(0.0, 1000.0) as i32,
            ),
        }
    }
}

/// Freefall's model-to-coordinate-space mapping.
///
/// DeepSeek Flash (`deepseek-flash`), Gemini, Qwen-VL, and Holo models land
/// far more accurately on the 0–1000 grid; Claude and OpenAI models expect
/// raw screenshot pixels.
pub fn coord_space_for_model(provider_id: &str, model: &str) -> CoordSpace {
    let p = provider_id.to_ascii_lowercase();
    let m = model.to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(m.as_str());
    if p.contains("deepseek")
        || bare.starts_with("deepseek")
        || p.contains("gemini")
        || bare.starts_with("gemini")
        || bare.contains("qwen")
        || bare.contains("holo")
    {
        CoordSpace::Norm1000
    } else {
        CoordSpace::Pixels
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// One parsed planner command line. Coordinates are in the model's coordinate
/// space (`Pixels` or `Norm1000`) until resolved against a [`super::Frame`].
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Move {
        x: f64,
        y: f64,
    },
    Click {
        x: Option<f64>,
        y: Option<f64>,
        button: MouseButton,
        count: u8,
    },
    Double {
        x: Option<f64>,
        y: Option<f64>,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Scroll {
        x: Option<f64>,
        y: Option<f64>,
        dx: i32,
        dy: i32,
    },
    Type {
        text: String,
    },
    Press {
        keys: Vec<String>,
    },
    HoldKey {
        key: String,
    },
    ReleaseKey {
        key: String,
    },
    HoldMouse {
        button: MouseButton,
    },
    ReleaseMouse {
        button: Option<MouseButton>,
    },
    ReleaseAll,
    Wait {
        ms: u64,
    },
    Inspect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    InspectElement {
        id: usize,
    },
    PressElement {
        id: usize,
    },
    TypeElement {
        id: usize,
        text: String,
    },
    FocusElement {
        id: usize,
    },
    Open {
        target: String,
    },
    Restore,
    Maximize,
    Say {
        text: String,
    },
    Answer {
        text: String,
    },
    Note {
        text: String,
    },
    Done {
        summary: String,
    },
    // Guide / overlay annotations
    Point {
        x: f64,
        y: f64,
        label: String,
    },
    PointElement {
        id: usize,
        label: String,
    },
    Box {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        label: String,
    },
    BoxElement {
        id: usize,
        label: String,
    },
    Circle {
        x: f64,
        y: f64,
        r: f64,
        label: String,
    },
    Arrow {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        label: String,
    },
    ClearOverlay,
}

impl Command {
    /// Whether this command mutates the target desktop/application state.
    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::Move { .. }
                | Self::Click { .. }
                | Self::Double { .. }
                | Self::Drag { .. }
                | Self::Scroll { .. }
                | Self::Type { .. }
                | Self::Press { .. }
                | Self::HoldKey { .. }
                | Self::ReleaseKey { .. }
                | Self::HoldMouse { .. }
                | Self::ReleaseMouse { .. }
                | Self::ReleaseAll
                | Self::PressElement { .. }
                | Self::TypeElement { .. }
                | Self::FocusElement { .. }
                | Self::Open { .. }
                | Self::Restore
                | Self::Maximize
        )
    }

    /// Whether this command is a Guide-only overlay or communication line.
    pub fn is_guide_allowed(&self) -> bool {
        matches!(
            self,
            Self::Answer { .. }
                | Self::Say { .. }
                | Self::Note { .. }
                | Self::Done { .. }
                | Self::Inspect { .. }
                | Self::InspectElement { .. }
                | Self::Point { .. }
                | Self::PointElement { .. }
                | Self::Box { .. }
                | Self::BoxElement { .. }
                | Self::Circle { .. }
                | Self::Arrow { .. }
                | Self::ClearOverlay
        )
    }

    /// Whether this command is allowed in Watch (read-only) mode.
    pub fn is_watch_allowed(&self) -> bool {
        matches!(
            self,
            Self::Answer { .. }
                | Self::Say { .. }
                | Self::Note { .. }
                | Self::Done { .. }
                | Self::Inspect { .. }
                | Self::InspectElement { .. }
                | Self::Wait { .. }
        )
    }

    /// Short human-readable summary for progress/confirmed-command logs (never logs full secrets).
    pub fn describe(&self) -> String {
        match self {
            Self::Move { x, y } => format!("move {:.0} {:.0}", x, y),
            Self::Click {
                x: Some(x),
                y: Some(y),
                button,
                count,
            } => {
                if *count > 1 {
                    format!("click {:.0} {:.0} {} x{}", x, y, button.as_str(), count)
                } else if *button != MouseButton::Left {
                    format!("click {:.0} {:.0} {}", x, y, button.as_str())
                } else {
                    format!("click {:.0} {:.0}", x, y)
                }
            }
            Self::Click { button, count, .. } => {
                if *count > 1 {
                    format!("click {} x{}", button.as_str(), count)
                } else {
                    format!("click {}", button.as_str())
                }
            }
            Self::Double {
                x: Some(x),
                y: Some(y),
            } => format!("double {:.0} {:.0}", x, y),
            Self::Double { .. } => "double".into(),
            Self::Drag { x1, y1, x2, y2 } => {
                format!("drag {:.0} {:.0} {:.0} {:.0}", x1, y1, x2, y2)
            }
            Self::Scroll {
                x: Some(x),
                y: Some(y),
                dx,
                dy,
            } => {
                format!("scroll {:.0} {:.0} {} {}", x, y, dx, dy)
            }
            Self::Scroll { dx, dy, .. } => format!("scroll {} {}", dx, dy),
            Self::Type { text } => {
                let preview: String = text.chars().take(24).collect();
                if text.chars().count() > 24 {
                    format!(
                        "type \"{}…\" ({} chars)",
                        preview.replace('\n', "\\n"),
                        text.chars().count()
                    )
                } else {
                    format!("type \"{}\"", preview.replace('\n', "\\n"))
                }
            }
            Self::Press { keys } => format!("press {}", keys.join("+")),
            Self::HoldKey { key } => format!("hold {key}"),
            Self::ReleaseKey { key } => format!("release {key}"),
            Self::HoldMouse { button } => format!("hold mouse {}", button.as_str()),
            Self::ReleaseMouse { button: Some(b) } => format!("release mouse {}", b.as_str()),
            Self::ReleaseMouse { button: None } => "release mouse".into(),
            Self::ReleaseAll => "release all".into(),
            Self::Wait { ms } => format!("wait {ms}"),
            Self::Inspect { x, y, w, h } => format!("inspect {:.0} {:.0} {:.0} {:.0}", x, y, w, h),
            Self::InspectElement { id } => format!("inspect #{id}"),
            Self::PressElement { id } => format!("press #{id}"),
            Self::TypeElement { id, text } => {
                format!("type #{id} ({} chars)", text.chars().count())
            }
            Self::FocusElement { id } => format!("focus #{id}"),
            Self::Open { target } => format!("open \"{target}\""),
            Self::Restore => "restore".into(),
            Self::Maximize => "maximize".into(),
            Self::Say { text } => format!("say \"{}\"", text.chars().take(60).collect::<String>()),
            Self::Answer { text } => {
                format!("answer \"{}\"", text.chars().take(60).collect::<String>())
            }
            Self::Note { text } => {
                format!("note \"{}\"", text.chars().take(60).collect::<String>())
            }
            Self::Done { summary } => {
                format!("done \"{}\"", summary.chars().take(80).collect::<String>())
            }
            Self::Point { x, y, label } => format!("point {:.0} {:.0} \"{label}\"", x, y),
            Self::PointElement { id, label } => format!("point #{id} \"{label}\""),
            Self::Box { x, y, w, h, label } => {
                format!("box {:.0} {:.0} {:.0} {:.0} \"{label}\"", x, y, w, h)
            }
            Self::BoxElement { id, label } => format!("box #{id} \"{label}\""),
            Self::Circle { x, y, r, .. } => format!("circle {:.0} {:.0} {:.0}", x, y, r),
            Self::Arrow {
                x1,
                y1,
                x2,
                y2,
                label,
            } => {
                format!("arrow {:.0} {:.0} {:.0} {:.0} \"{label}\"", x1, y1, x2, y2)
            }
            Self::ClearOverlay => "clear".into(),
        }
    }

    /// Key for Freefall's repeat-action guard (identifies identical repeated actions).
    pub fn repeat_signature(&self) -> Option<String> {
        if !self.is_mutating() {
            return None;
        }
        Some(self.describe())
    }
}

/// A line from the model that could not be parsed as a valid command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub raw: String,
    pub reason: String,
}

/// Streaming line-by-line parser matching Freefall's `LineParser`.
///
/// Feed raw text deltas from `StreamEvent::Text`; every complete line (`\n`)
/// yields either `Some(Ok(Command))`, `Some(Err(Rejected))`, or is silently
/// ignored when blank / markdown fence / comment.
#[derive(Default)]
pub struct LineParser {
    buf: String,
    in_fence: bool,
}

impl LineParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<Result<Command, Rejected>> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim_end_matches('\r').to_string();
            self.buf.drain(..=pos);
            if let Some(item) = self.parse_raw_line(&line) {
                out.push(item);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<Result<Command, Rejected>> {
        let rest = std::mem::take(&mut self.buf);
        let trimmed = rest.trim_end_matches('\r');
        self.parse_raw_line(trimmed).into_iter().collect()
    }

    fn parse_raw_line(&mut self, line: &str) -> Option<Result<Command, Rejected>> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with("```") {
            self.in_fence = !self.in_fence;
            return None;
        }
        // Strip accidental bullet / numbering prefixes small models occasionally add
        let cleaned = strip_leading_list_marker(trimmed);
        if cleaned.is_empty() || cleaned.starts_with("//") || cleaned.starts_with("# ") {
            return None;
        }
        Some(parse_line(cleaned))
    }
}

fn strip_leading_list_marker(s: &str) -> &str {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
        return rest.trim();
    }
    // Strip "1. " or "2) "
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let after = &s[digits..];
        if let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return rest.trim();
        }
    }
    s
}

/// Normalize a key name into Freefall's canonical lowercase token.
///
/// With `windows_keys = true`, `"delete"` / `"del"` maps to `"forwarddelete"`,
/// `"backspace"` stays `"backspace"`, `"ctrl"` → `"control"`, `"alt"` → `"option"`,
/// `"win"` / `"super"` / `"meta"` → `"cmd"`.
pub fn normalize_key(raw: &str, windows_keys: bool) -> Option<String> {
    let k = raw.trim().to_ascii_lowercase();
    if k.is_empty() {
        return None;
    }
    let mapped = match k.as_str() {
        "ctrl" | "control" | "ctl" | "lctrl" | "rctrl" | "leftctrl" | "rightctrl"
        | "leftcontrol" | "rightcontrol" => "control",
        "alt" | "option" | "opt" | "lalt" | "ralt" | "leftalt" | "rightalt" | "leftoption"
        | "rightoption" => "option",
        "cmd" | "command" | "win" | "windows" | "super" | "meta" | "lwin" | "rwin" | "leftwin"
        | "rightwin" | "leftcmd" | "rightcmd" => "cmd",
        "shift" | "lshift" | "rshift" | "leftshift" | "rightshift" => "shift",
        "enter" | "return" | "ret" | "cr" => "return",
        "esc" | "escape" => "escape",
        "tab" => "tab",
        "space" | "spacebar" | "spc" => "space",
        "backspace" | "bksp" | "bs" => "backspace",
        "del" | "delete" => {
            if windows_keys {
                "forwarddelete"
            } else {
                "delete"
            }
        }
        "forwarddelete" | "fwddelete" | "fn+delete" => "forwarddelete",
        "up" | "arrowup" | "uparrow" => "up",
        "down" | "arrowdown" | "downarrow" => "down",
        "left" | "arrowleft" | "leftarrow" => "left",
        "right" | "arrowright" | "rightarrow" => "right",
        "home" => "home",
        "end" => "end",
        "pageup" | "pgup" | "page_up" => "pageup",
        "pagedown" | "pgdn" | "pgdown" | "page_down" => "pagedown",
        "insert" | "ins" => "insert",
        "capslock" | "caps" => "capslock",
        "printscreen" | "prtsc" | "prtscr" | "snapshot" => "printscreen",
        "plus" => "+",
        "minus" => "-",
        "equal" | "equals" => "=",
        "slash" => "/",
        "backslash" => "\\",
        "comma" => ",",
        "period" | "dot" => ".",
        "semicolon" => ";",
        "quote" | "apostrophe" => "'",
        "grave" | "backtick" | "tilde" => "`",
        "bracketleft" | "lbracket" => "[",
        "bracketright" | "rbracket" => "]",
        "volumeup" | "volup" => "volumeup",
        "volumedown" | "voldown" => "volumedown",
        "mute" | "volumemute" => "mute",
        "playpause" | "mediaplaypause" => "playpause",
        "nexttrack" => "nexttrack",
        "prevtrack" => "prevtrack",
        other => {
            // Function keys F1..F24
            if let Some(num) = other.strip_prefix('f') {
                if let Ok(n) = num.parse::<u8>() {
                    if (1..=24).contains(&n) {
                        return Some(other.to_string());
                    }
                }
            }
            // Single printable ASCII character
            if other.chars().count() == 1 {
                let c = other.chars().next().unwrap();
                if c.is_ascii_graphic() {
                    return Some(other.to_string());
                }
            }
            return None;
        }
    };
    Some(mapped.to_string())
}

pub fn is_modifier_key(canonical: &str) -> bool {
    matches!(canonical, "control" | "option" | "cmd" | "shift")
}

/// Parse a single cleaned planner line into a [`Command`].
pub fn parse_line(raw: &str) -> Result<Command, Rejected> {
    let line = raw.trim();
    let reject = |reason: &str| Rejected {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };
    let (verb_raw, rest) = split_first_token(line);
    let verb = verb_raw.to_ascii_lowercase();
    let rest = rest.trim();

    match verb.as_str() {
        "move" | "hover" | "mousemove" => {
            let (x, y, _) = parse_xy(rest).ok_or_else(|| reject("expected: move X Y"))?;
            Ok(Command::Move { x, y })
        }
        "click" | "leftclick" | "left_click" => parse_click(rest, MouseButton::Left, 1, raw),
        "rightclick" | "right_click" | "rclick" => parse_click(rest, MouseButton::Right, 1, raw),
        "middleclick" | "middle_click" | "mclick" => parse_click(rest, MouseButton::Middle, 1, raw),
        "double" | "doubleclick" | "double_click" | "dblclick" => {
            if rest.is_empty() {
                Ok(Command::Double { x: None, y: None })
            } else if let Some(id) = parse_element_ref(rest) {
                Ok(Command::PressElement { id })
            } else {
                let (x, y, _) = parse_xy(rest).ok_or_else(|| reject("expected: double X Y"))?;
                Ok(Command::Double {
                    x: Some(x),
                    y: Some(y),
                })
            }
        }
        "drag" | "mousedrag" => {
            let nums = parse_numbers(rest);
            if nums.len() < 4 {
                return Err(reject("expected: drag X1 Y1 X2 Y2"));
            }
            Ok(Command::Drag {
                x1: nums[0],
                y1: nums[1],
                x2: nums[2],
                y2: nums[3],
            })
        }
        "scroll" | "wheel" => parse_scroll(rest, raw),
        "type" | "write" | "text" => {
            if let Some((id, after)) = split_element_ref(rest) {
                let text = parse_text_arg(after.trim())
                    .ok_or_else(|| reject("expected: type #N \"text\""))?;
                if text.chars().count() > MAX_TYPE_CHARS {
                    return Err(reject("typed text exceeds 2000 character cap"));
                }
                Ok(Command::TypeElement { id, text })
            } else {
                let text = parse_text_arg(rest).ok_or_else(|| reject("expected: type \"text\""))?;
                if text.chars().count() > MAX_TYPE_CHARS {
                    return Err(reject("typed text exceeds 2000 character cap"));
                }
                Ok(Command::Type { text })
            }
        }
        "press" | "key" | "hotkey" | "shortcut" => {
            if let Some(id) = parse_element_ref(rest) {
                return Ok(Command::PressElement { id });
            }
            let keys = parse_chord(rest, true).ok_or_else(|| reject("invalid key or chord"))?;
            Ok(Command::Press { keys })
        }
        "focus" => {
            let id = parse_element_ref(rest).ok_or_else(|| reject("expected: focus #N"))?;
            Ok(Command::FocusElement { id })
        }
        "hold" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.is_empty() {
                return Err(reject(
                    "expected: hold KEY or hold mouse [left|right|middle]",
                ));
            }
            if parts[0].eq_ignore_ascii_case("mouse") {
                let button = parts
                    .get(1)
                    .and_then(|s| parse_button(s))
                    .unwrap_or(MouseButton::Left);
                Ok(Command::HoldMouse { button })
            } else {
                let key =
                    normalize_key(parts[0], true).ok_or_else(|| reject("unknown key for hold"))?;
                if !is_modifier_key(&key) {
                    return Err(reject("hold only accepts modifier keys or mouse"));
                }
                Ok(Command::HoldKey { key })
            }
        }
        "release" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.is_empty() || parts[0].eq_ignore_ascii_case("all") {
                return Ok(Command::ReleaseAll);
            }
            if parts[0].eq_ignore_ascii_case("mouse") {
                let button = parts.get(1).and_then(|s| parse_button(s));
                Ok(Command::ReleaseMouse { button })
            } else {
                let key = normalize_key(parts[0], true)
                    .ok_or_else(|| reject("unknown key for release"))?;
                Ok(Command::ReleaseKey { key })
            }
        }
        "wait" | "sleep" | "pause" => {
            let ms = if rest.is_empty() {
                500
            } else {
                let tok = rest.split_whitespace().next().unwrap_or("500");
                if let Some(s) = tok.strip_suffix("ms") {
                    s.parse::<f64>().unwrap_or(500.0).round() as u64
                } else if let Some(s) = tok.strip_suffix('s') {
                    (s.parse::<f64>().unwrap_or(0.5) * 1000.0).round() as u64
                } else {
                    let v = tok
                        .parse::<f64>()
                        .map_err(|_| reject("expected: wait MS"))?;
                    // Small numbers like "wait 2" mean 2 seconds if <= 10? In Freefall `wait MS`,
                    // values like 500 or 1000 are ms; keep ms directly and clamp.
                    if v < 0.0 {
                        return Err(reject("wait duration must be non-negative"));
                    }
                    v.round() as u64
                }
            };
            Ok(Command::Wait {
                ms: ms.min(MAX_WAIT_MS),
            })
        }
        "inspect" | "zoom" => {
            if let Some(id) = parse_element_ref(rest) {
                return Ok(Command::InspectElement { id });
            }
            let nums = parse_numbers(rest);
            if nums.len() < 4 {
                return Err(reject("expected: inspect X Y W H or inspect #N"));
            }
            Ok(Command::Inspect {
                x: nums[0],
                y: nums[1],
                w: nums[2].max(1.0),
                h: nums[3].max(1.0),
            })
        }
        "open" | "launch" => {
            let target =
                parse_text_arg(rest).ok_or_else(|| reject("expected: open \"Name or URL\""))?;
            if target.trim().is_empty() {
                return Err(reject("open target is empty"));
            }
            Ok(Command::Open { target })
        }
        "restore" | "unminimize" => Ok(Command::Restore),
        "maximize" => Ok(Command::Maximize),
        "say" | "speak" => {
            let text = parse_text_arg(rest).unwrap_or_else(|| rest.to_string());
            if text.trim().is_empty() {
                return Err(reject("say text is empty"));
            }
            Ok(Command::Say { text })
        }
        "answer" => {
            let text = parse_text_arg(rest).unwrap_or_else(|| rest.to_string());
            if text.trim().is_empty() {
                return Err(reject("answer text is empty"));
            }
            Ok(Command::Answer { text })
        }
        "note" => {
            let text = parse_text_arg(rest).unwrap_or_else(|| rest.to_string());
            Ok(Command::Note { text })
        }
        "done" | "finish" | "complete" => {
            let summary = parse_text_arg(rest).unwrap_or_else(|| rest.to_string());
            Ok(Command::Done { summary })
        }
        "point" => {
            if let Some((id, after)) = split_element_ref(rest) {
                let label = parse_text_arg(after.trim()).unwrap_or_default();
                return Ok(Command::PointElement { id, label });
            }
            let (x, y, tail) =
                parse_xy(rest).ok_or_else(|| reject("expected: point X Y \"label\""))?;
            let label = parse_text_arg(tail.trim()).unwrap_or_default();
            Ok(Command::Point { x, y, label })
        }
        "box" | "highlight" => {
            if let Some((id, after)) = split_element_ref(rest) {
                let label = parse_text_arg(after.trim()).unwrap_or_default();
                return Ok(Command::BoxElement { id, label });
            }
            let (nums, tail) = parse_n_numbers_and_tail(rest, 4)
                .ok_or_else(|| reject("expected: box X Y W H \"label\""))?;
            let label = parse_text_arg(tail.trim()).unwrap_or_default();
            Ok(Command::Box {
                x: nums[0],
                y: nums[1],
                w: nums[2].max(1.0),
                h: nums[3].max(1.0),
                label,
            })
        }
        "circle" => {
            let (nums, tail) = parse_n_numbers_and_tail(rest, 3)
                .ok_or_else(|| reject("expected: circle X Y R"))?;
            let label = parse_text_arg(tail.trim()).unwrap_or_default();
            Ok(Command::Circle {
                x: nums[0],
                y: nums[1],
                r: nums[2].max(4.0),
                label,
            })
        }
        "arrow" => {
            let (nums, tail) = parse_n_numbers_and_tail(rest, 4)
                .ok_or_else(|| reject("expected: arrow X1 Y1 X2 Y2 \"label\""))?;
            let label = parse_text_arg(tail.trim()).unwrap_or_default();
            Ok(Command::Arrow {
                x1: nums[0],
                y1: nums[1],
                x2: nums[2],
                y2: nums[3],
                label,
            })
        }
        "clear" | "erase" => Ok(Command::ClearOverlay),
        "task" => Ok(Command::Note {
            text: format!("task {rest}"),
        }),
        _ => Err(reject(&format!("unknown command '{verb}'"))),
    }
}

fn parse_click(
    rest: &str,
    default_button: MouseButton,
    default_count: u8,
    raw: &str,
) -> Result<Command, Rejected> {
    if let Some(id) = parse_element_ref(rest) {
        return Ok(Command::PressElement { id });
    }
    let mut x = None;
    let mut y = None;
    let mut button = default_button;
    let mut count = default_count;
    let mut tokens: Vec<&str> = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();

    if tokens.len() >= 2 {
        if let (Ok(px), Ok(py)) = (tokens[0].parse::<f64>(), tokens[1].parse::<f64>()) {
            x = Some(px);
            y = Some(py);
            tokens.drain(0..2);
        }
    }
    for tok in tokens {
        let lower = tok.to_ascii_lowercase();
        if let Some(b) = parse_button(&lower) {
            button = b;
        } else if let Some(n) = lower.strip_prefix('x').and_then(|s| s.parse::<u8>().ok()) {
            count = n.clamp(1, 3);
        } else if lower == "double" {
            count = 2;
        } else if lower == "triple" {
            count = 3;
        } else {
            return Err(Rejected {
                raw: raw.to_string(),
                reason: format!("unexpected click argument '{tok}'"),
            });
        }
    }
    Ok(Command::Click {
        x,
        y,
        button,
        count,
    })
}

fn parse_scroll(rest: &str, raw: &str) -> Result<Command, Rejected> {
    let tokens: Vec<&str> = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    // Format 1: scroll X Y DX DY
    let nums: Vec<f64> = tokens
        .iter()
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    if tokens.len() == 4 && nums.len() == 4 {
        return Ok(Command::Scroll {
            x: Some(nums[0]),
            y: Some(nums[1]),
            dx: nums[2].round() as i32,
            dy: nums[3].round() as i32,
        });
    }
    // Format 2: scroll DX DY
    if tokens.len() == 2 && nums.len() == 2 {
        return Ok(Command::Scroll {
            x: None,
            y: None,
            dx: nums[0].round() as i32,
            dy: nums[1].round() as i32,
        });
    }
    // Format 3: scroll [X Y] up|down|left|right [amount]
    let mut idx = 0;
    let mut x = None;
    let mut y = None;
    if tokens.len() >= 3 {
        if let (Ok(px), Ok(py)) = (tokens[0].parse::<f64>(), tokens[1].parse::<f64>()) {
            x = Some(px);
            y = Some(py);
            idx = 2;
        }
    }
    if let Some(dir) = tokens.get(idx) {
        let amount = tokens
            .get(idx + 1)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(240)
            .abs()
            .max(40);
        let (dx, dy) = match dir.to_ascii_lowercase().as_str() {
            "down" => (0, amount),
            "up" => (0, -amount),
            "right" => (amount, 0),
            "left" => (-amount, 0),
            _ => {
                return Err(Rejected {
                    raw: raw.to_string(),
                    reason: "expected: scroll X Y DX DY or scroll [X Y] up|down|left|right [N]"
                        .into(),
                })
            }
        };
        return Ok(Command::Scroll { x, y, dx, dy });
    }
    Err(Rejected {
        raw: raw.to_string(),
        reason: "expected: scroll X Y DX DY".into(),
    })
}

fn parse_button(s: &str) -> Option<MouseButton> {
    match s.to_ascii_lowercase().as_str() {
        "left" | "primary" => Some(MouseButton::Left),
        "right" | "secondary" => Some(MouseButton::Right),
        "middle" | "center" => Some(MouseButton::Middle),
        _ => None,
    }
}

pub fn parse_chord(rest: &str, windows_keys: bool) -> Option<Vec<String>> {
    let raw = rest.trim().trim_matches('"').trim_matches('\'');
    if raw.is_empty() {
        return None;
    }
    // Support both "ctrl+shift+t" and "ctrl + shift + t", and preserve literal "+" when standalone or "ctrl++".
    let mut keys = Vec::new();
    if raw == "+" {
        keys.push("+".to_string());
        return Some(keys);
    }
    let mut cur = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '+' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                keys.push(normalize_key(trimmed, windows_keys)?);
                cur.clear();
            } else if i + 1 == chars.len() || chars[i + 1] == '+' {
                // "ctrl++" -> "+" key
                keys.push("+".to_string());
            }
        } else {
            cur.push(chars[i]);
        }
        i += 1;
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        keys.push(normalize_key(trimmed, windows_keys)?);
    }
    if keys.is_empty() {
        None
    } else {
        Some(keys)
    }
}

fn split_first_token(s: &str) -> (&str, &str) {
    let s = s.trim();
    match s.find(char::is_whitespace) {
        Some(pos) => (&s[..pos], &s[pos..]),
        None => (s, ""),
    }
}

fn parse_element_ref(s: &str) -> Option<usize> {
    let trimmed = s.trim();
    let num = trimmed.strip_prefix('#')?;
    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        let id = num.parse::<usize>().ok()?;
        (id >= 1).then_some(id)
    } else {
        None
    }
}

fn split_element_ref(s: &str) -> Option<(usize, &str)> {
    let (tok, rest) = split_first_token(s);
    let id = parse_element_ref(tok)?;
    Some((id, rest))
}

fn parse_xy(s: &str) -> Option<(f64, f64, &str)> {
    let (nums, tail) = parse_n_numbers_and_tail(s, 2)?;
    Some((nums[0], nums[1], tail))
}

fn parse_numbers(s: &str) -> Vec<f64> {
    s.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse::<f64>().ok())
        .collect()
}

fn parse_n_numbers_and_tail(s: &str, count: usize) -> Option<(Vec<f64>, &str)> {
    let mut nums = Vec::with_capacity(count);
    let mut rest = s.trim_start();
    for _ in 0..count {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ',')
            .unwrap_or(rest.len());
        let tok = &rest[..end];
        let val = tok.parse::<f64>().ok()?;
        nums.push(val);
        rest = &rest[end..];
    }
    Some((nums, rest))
}

/// Parse a double-quoted (or single-quoted or bare) text argument with
/// Freefall escape decoding (`\n`, `\t`, `\"`, `\\`).
pub fn parse_text_arg(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first == '"' || first == '\'' {
        let quote = first;
        let mut out = String::new();
        let mut chars = trimmed[quote.len_utf8()..].chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('\'') => out.push('\''),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else if c == quote {
                return Some(out);
            } else {
                out.push(c);
            }
        }
        // Tolerate unclosed quote at EOL rather than failing silently.
        Some(out)
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_freefall_commands_and_aliases() {
        assert_eq!(
            parse_line("click 512 400 right").unwrap(),
            Command::Click {
                x: Some(512.0),
                y: Some(400.0),
                button: MouseButton::Right,
                count: 1
            }
        );
        assert_eq!(
            parse_line("click 100 200 x2").unwrap(),
            Command::Click {
                x: Some(100.0),
                y: Some(200.0),
                button: MouseButton::Left,
                count: 2
            }
        );
        assert_eq!(
            parse_line("drag 10 20 300 400").unwrap(),
            Command::Drag {
                x1: 10.0,
                y1: 20.0,
                x2: 300.0,
                y2: 400.0
            }
        );
        assert_eq!(
            parse_line(r#"type "hello\nworld""#).unwrap(),
            Command::Type {
                text: "hello\nworld".into()
            }
        );
        assert_eq!(
            parse_line("press ctrl+shift+t").unwrap(),
            Command::Press {
                keys: vec!["control".into(), "shift".into(), "t".into()]
            }
        );
        assert_eq!(
            parse_line("press #12").unwrap(),
            Command::PressElement { id: 12 }
        );
        assert_eq!(
            parse_line(r#"type #4 "C:\\Temp\\a.txt""#).unwrap(),
            Command::TypeElement {
                id: 4,
                text: r"C:\Temp\a.txt".into()
            }
        );
        assert_eq!(parse_line("maximize").unwrap(), Command::Maximize);
        assert_eq!(parse_line("restore").unwrap(), Command::Restore);
        assert_eq!(
            parse_line("scroll 500 500 0 360").unwrap(),
            Command::Scroll {
                x: Some(500.0),
                y: Some(500.0),
                dx: 0,
                dy: 360
            }
        );
        assert_eq!(
            parse_line("scroll down 240").unwrap(),
            Command::Scroll {
                x: None,
                y: None,
                dx: 0,
                dy: 240
            }
        );
    }

    #[test]
    fn streaming_parser_emits_each_line_on_newline() {
        let mut p = LineParser::new();
        assert!(p.feed("click 100 ").is_empty());
        let batch1 = p.feed("200\ntype \"hi\"\ndone ");
        assert_eq!(batch1.len(), 2);
        assert!(matches!(batch1[0], Ok(Command::Click { .. })));
        assert!(matches!(batch1[1], Ok(Command::Type { .. })));
        let batch2 = p.feed("\"ok\"");
        assert!(batch2.is_empty());
        let tail = p.finish();
        assert_eq!(tail.len(), 1);
        assert!(matches!(tail[0], Ok(Command::Done { .. })));
    }

    #[test]
    fn deepseek_uses_norm1000_and_claude_uses_pixels() {
        assert_eq!(
            coord_space_for_model("deepseek", "deepseek-flash"),
            CoordSpace::Norm1000
        );
        assert_eq!(
            coord_space_for_model("anthropic", "claude-sonnet-4-6"),
            CoordSpace::Pixels
        );
        let (px, py) = CoordSpace::Norm1000.to_frame_px(500.0, 250.0, 1920, 1080);
        assert!((px - 960.0).abs() < 0.01);
        assert!((py - 270.0).abs() < 0.01);
    }

    #[test]
    fn windows_delete_maps_to_forwarddelete() {
        assert_eq!(
            normalize_key("delete", true).as_deref(),
            Some("forwarddelete")
        );
        assert_eq!(
            normalize_key("backspace", true).as_deref(),
            Some("backspace")
        );
        assert_eq!(normalize_key("ctrl", true).as_deref(), Some("control"));
        assert_eq!(normalize_key("win", true).as_deref(), Some("cmd"));
    }
}
