//! Provider-independent desktop computer-use engine, ported 1:1 from
//! `walidboulanouar/freefall` (MIT license) and adapted to Zest's provider,
//! approval, and thread architecture.
//!
//! Everything in this module is OS-neutral so `zest-core` builds cleanly on
//! Windows, macOS, and Linux. Platform backends (such as `crates/desktop`'s
//! native Windows WGC + cached UIA + `SendInput` + low-level hooks backend)
//! implement [`ComputerBackend`].

pub mod brain;
pub mod elements;
pub mod instant;
pub mod lines;
pub mod plan;
pub mod privacy;
pub mod prompt;
pub mod safety;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use brain::{Brain, BrainConfig, BrainEvent, RunResult, RunStatus};
pub use elements::{
    build_element_table, format_element_line, AxElement, AxNode, ElementTable, MAX_ELEMENTS,
};
pub use instant::{match_instant, InstantMatch, InstantMemory};
pub use lines::{
    coord_space_for_model, normalize_key, parse_line, Command, CoordSpace, LineParser, MouseButton,
    Rejected, MAX_STROKES_PER_TURN, MAX_STROKE_POINTS,
};
pub use plan::{plan_command, scroll_lines, Held, Mapping, PlannedEvent};
pub use privacy::{
    plan_capture, CapturePlan, CaptureScope, FrameGuard, ProcessProbe, TargetBinding, WindowInfo,
};
pub use prompt::{build_context, system_prompt, ContextInput, PromptOptions};
pub use safety::{
    check_command, Decision as GateDecision, InputArbiter, KillSwitch, SafetyGate, EVENT_TAG,
};

/// Computer-use session mode exposed in Zest's companion UI and tool layer.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Mode {
    /// Read-only screen & accessibility inspection (no input, no overlay).
    Watch,
    /// Teaching / annotation overlay (points, boxes, arrows, answers; never clicks or types).
    Guide,
    /// Acts inside the bound app without stealing the user's pointer/focus where supported.
    Background,
    /// Full real mouse & keyboard control via system input (`SendInput` on Windows).
    Drive,
}

impl Mode {
    pub fn can_act(self) -> bool {
        matches!(self, Self::Background | Self::Drive)
    }

    pub fn is_guide(self) -> bool {
        self == Self::Guide
    }

    pub fn is_watch(self) -> bool {
        self == Self::Watch
    }
}

/// Geometry of a display or captured monitor.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    /// `[x, y, width, height]` in virtual desktop pixels/points.
    pub bounds: [f64; 4],
    pub scale: f64,
    pub primary: bool,
}

/// One captured JPEG frame plus mapping metadata and a small grayscale
/// thumbnail for Freefall's `ChangeGate` settle detection.
#[derive(Clone, Debug)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Region of the virtual desktop `[x, y, w, h]` covered by this frame.
    pub region: [f64; 4],
    /// Display ID (or 0 for a single window).
    pub display_id: u32,
    /// Bound process owner for Private-mode frames (`None` for full monitor).
    pub owner: Option<TargetBinding>,
    /// Elapsed seconds since the run started.
    pub timestamp_s: f64,
    /// Downsampled 64x36 grayscale luma thumbnail for fast frame-diff checks.
    pub thumb: Vec<u8>,
}

impl Frame {
    pub fn mapping(&self) -> Mapping {
        Mapping {
            region: self.region,
            frame_w: self.width.max(1),
            frame_h: self.height.max(1),
        }
    }

    /// Mean absolute difference (0.0..=255.0) between two frame thumbnails.
    pub fn thumb_mad(&self, other: &Frame) -> f32 {
        if self.thumb.is_empty() || self.thumb.len() != other.thumb.len() {
            return 255.0;
        }
        let sum: u64 = self
            .thumb
            .iter()
            .zip(&other.thumb)
            .map(|(&a, &b)| a.abs_diff(b) as u64)
            .sum();
        sum as f32 / self.thumb.len() as f32
    }
}

/// Snapshot of the current screen state for one Brain turn.
#[derive(Clone, Debug)]
pub struct Observation {
    pub frame: Option<Frame>,
    pub elements: Vec<AxNode>,
    pub cursor_global: Option<(f64, f64)>,
    pub held: Vec<String>,
    pub minimized: bool,
    pub password_visible: bool,
    pub target_title: String,
}

/// Action on a specific UI Automation / accessibility element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

/// Visual Guide-mode overlay drawn on screen without clicking or mutating apps.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuideOverlay {
    Point {
        x: i32,
        y: i32,
        label: String,
    },
    Box {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: String,
    },
    Circle {
        x: i32,
        y: i32,
        r: i32,
        label: String,
    },
    Arrow {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        label: String,
    },
    Clear,
}

/// Platform seam implemented by `crates/desktop`'s native Windows backend (and
/// by fake backends in unit tests on every OS).
#[async_trait]
pub trait ComputerBackend: Send + Sync {
    /// Current session mode (`Watch`, `Guide`, `Background`, `Drive`).
    fn mode(&self) -> Mode;

    /// Human-readable target label (window app/title or monitor name).
    fn target_name(&self) -> String;

    /// Whether this session is scoped to a single window (`Private`) vs full monitor.
    fn is_private(&self) -> bool;

    /// Capture one fresh frame + accessibility tree + cursor + held state.
    async fn observe(&self, timestamp_s: f64) -> Result<Observation, String>;

    /// Capture a lightweight frame for `ChangeGate` settle polling (no UIA walk).
    async fn grab_frame_only(&self, timestamp_s: f64) -> Result<Option<Frame>, String>;

    /// Crop a region `[x, y, w, h]` (in frame pixels) from the latest captured
    /// frame and return a zoomed JPEG for Freefall's `inspect` command.
    async fn crop_latest_jpeg(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>, String>;

    /// Post planned pointer/keyboard events in `mode`. Returns `via` label (e.g. `"sendinput"`, `"postmessage"`).
    async fn post_events(&self, events: &[PlannedEvent]) -> Result<&'static str, String>;

    /// Perform an accessibility action (`press #N`, `focus #N`, `type #N "..."`).
    async fn act_element(
        &self,
        element: &AxElement,
        action: &AxAction,
    ) -> Result<&'static str, String>;

    /// Open an application, file, or URL (Freefall `open "Name"`).
    async fn open_target(&self, target: &str) -> Result<String, String>;

    /// Restore or maximize the bound window (when minimized or needing full space).
    async fn set_window_state(&self, maximize: bool) -> Result<String, String>;

    /// Draw or clear a Guide overlay annotation (desktop screen coordinates).
    async fn show_overlay(&self, overlay: GuideOverlay) -> Result<(), String>;

    /// Release all held keys/buttons safely (moving a held mouse button back to
    /// its press point first so aborted drags never drop onto the wrong target).
    async fn let_go(&self) -> Result<Vec<String>, String>;

    /// Whether Esc-twice kill switch has tripped.
    fn kill_triggered(&self) -> bool {
        false
    }

    /// Monotonic count of real user input events (not tagged with `EVENT_TAG`).
    fn user_input_count(&self) -> u64 {
        0
    }

    /// Seconds since the user last touched mouse or keyboard.
    fn user_idle_secs(&self) -> f64 {
        999.0
    }
}
