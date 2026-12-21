//! Event planner & held-input state, 1:1 port of `freefall/clients/core/src/plan.rs`.

use crate::computer::lines::{Command, CoordSpace, MouseButton};

/// Freefall scroll geometry: ~40 px per scroll line, 3 lines per wheel notch.
pub const PX_PER_SCROLL_LINE: f64 = 40.0;
pub const LINES_PER_NOTCH: f64 = 3.0;

/// Maps frame pixels `(0..frame_w, 0..frame_h)` to global virtual desktop coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mapping {
    /// `[x, y, width, height]` of the captured region in virtual desktop coordinates.
    pub region: [f64; 4],
    pub frame_w: u32,
    pub frame_h: u32,
}

impl Mapping {
    pub fn to_global(&self, frame_x: f64, frame_y: f64) -> (f64, f64) {
        let [rx, ry, rw, rh] = self.region;
        let gx = rx + (frame_x / self.frame_w.max(1) as f64) * rw;
        let gy = ry + (frame_y / self.frame_h.max(1) as f64) * rh;
        (gx, gy)
    }

    pub fn from_global(&self, gx: f64, gy: f64) -> (f64, f64) {
        let [rx, ry, rw, rh] = self.region;
        let fx = ((gx - rx) / rw.max(1.0)) * self.frame_w as f64;
        let fy = ((gy - ry) / rh.max(1.0)) * self.frame_h as f64;
        (fx, fy)
    }

    pub fn model_to_global(&self, space: CoordSpace, x: f64, y: f64) -> (f64, f64) {
        let (fx, fy) = space.to_frame_px(x, y, self.frame_w, self.frame_h);
        self.to_global(fx, fy)
    }
}

/// Low-level OS-neutral events planned from a high-level [`Command`].
#[derive(Clone, Debug, PartialEq)]
pub enum PlannedEvent {
    Move {
        x: f64,
        y: f64,
    },
    MouseDown {
        x: Option<f64>,
        y: Option<f64>,
        button: MouseButton,
    },
    MouseUp {
        x: Option<f64>,
        y: Option<f64>,
        button: MouseButton,
    },
    /// Smooth drag from `(x1, y1)` to `(x2, y2)` with hover/press/move/drop dwells
    /// so Electron, Chromium, React, and HTML5 drag-and-drop always engage.
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        button: MouseButton,
    },
    Scroll {
        x: Option<f64>,
        y: Option<f64>,
        dx_lines: i32,
        dy_lines: i32,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    TypeText {
        text: String,
    },
    Pause {
        ms: u64,
    },
}

/// Tracks every key and mouse button currently held down by the agent.
///
/// Crucially matches Freefall's `Held::let_go_events`: when stopping or taking
/// over while a mouse button is held, move the pointer back to where the button
/// was pressed before releasing so the control it was dragged onto never fires.
#[derive(Clone, Debug, Default)]
pub struct Held {
    pub keys: Vec<String>,
    pub mouse: Vec<(MouseButton, Option<(f64, f64)>)>,
}

impl Held {
    pub fn names(&self) -> Vec<String> {
        let mut out = self.keys.clone();
        for (b, _) in &self.mouse {
            out.push(format!("mouse_{}", b.as_str()));
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.mouse.is_empty()
    }

    pub fn record_key_down(&mut self, key: &str) {
        if !self.keys.iter().any(|k| k == key) {
            self.keys.push(key.to_string());
        }
    }

    pub fn record_key_up(&mut self, key: &str) {
        self.keys.retain(|k| k != key);
    }

    pub fn record_mouse_down(&mut self, button: MouseButton, at: Option<(f64, f64)>) {
        if let Some(entry) = self.mouse.iter_mut().find(|(b, _)| *b == button) {
            entry.1 = at;
        } else {
            self.mouse.push((button, at));
        }
    }

    pub fn record_mouse_up(&mut self, button: MouseButton) {
        self.mouse.retain(|(b, _)| *b != button);
    }

    /// Release events for a clean `release all`.
    pub fn release_all_events(&mut self) -> (Vec<PlannedEvent>, Vec<String>) {
        let mut events = Vec::new();
        let mut released = Vec::new();
        for (button, _) in self.mouse.drain(..) {
            events.push(PlannedEvent::MouseUp {
                x: None,
                y: None,
                button,
            });
            released.push(format!("mouse_{}", button.as_str()));
        }
        for key in self.keys.drain(..).rev() {
            events.push(PlannedEvent::KeyUp { key: key.clone() });
            released.push(key);
        }
        (events, released)
    }

    /// Release events for an abrupt stop / Esc-twice / takeover / error:
    /// moves any held mouse button back to its press coordinates first.
    pub fn let_go_events(&mut self) -> (Vec<PlannedEvent>, Vec<String>) {
        let mut events = Vec::new();
        let mut released = Vec::new();
        for (button, origin) in self.mouse.drain(..) {
            if let Some((x, y)) = origin {
                events.push(PlannedEvent::Move { x, y });
            }
            events.push(PlannedEvent::MouseUp {
                x: origin.map(|p| p.0),
                y: origin.map(|p| p.1),
                button,
            });
            released.push(format!("mouse_{}", button.as_str()));
        }
        for key in self.keys.drain(..).rev() {
            events.push(PlannedEvent::KeyUp { key: key.clone() });
            released.push(key);
        }
        (events, released)
    }
}

/// Convert pixel scroll delta to scroll lines (Freefall formula: 40 px/line, min 1 when nonzero).
pub fn scroll_lines(delta_px: i32) -> i32 {
    if delta_px == 0 {
        return 0;
    }
    let lines = (delta_px as f64 / PX_PER_SCROLL_LINE).round() as i32;
    if lines == 0 {
        delta_px.signum()
    } else {
        lines
    }
}

/// Plan low-level OS events for a pointer/keyboard [`Command`].
pub fn plan_command(
    cmd: &Command,
    mapping: &Mapping,
    space: CoordSpace,
    cursor_global: Option<(f64, f64)>,
) -> Vec<PlannedEvent> {
    match cmd {
        Command::Move { x, y } => {
            let (gx, gy) = mapping.model_to_global(space, *x, *y);
            vec![PlannedEvent::Move { x: gx, y: gy }]
        }
        Command::Click {
            x,
            y,
            button,
            count,
        } => {
            let pt = x
                .zip(*y)
                .map(|(mx, my)| mapping.model_to_global(space, mx, my));
            let mut evs = Vec::new();
            if let Some((gx, gy)) = pt {
                evs.push(PlannedEvent::Move { x: gx, y: gy });
                evs.push(PlannedEvent::Pause { ms: 20 });
            }
            for i in 0..(*count).max(1) {
                if i > 0 {
                    evs.push(PlannedEvent::Pause { ms: 40 });
                }
                evs.push(PlannedEvent::MouseDown {
                    x: pt.map(|p| p.0),
                    y: pt.map(|p| p.1),
                    button: *button,
                });
                evs.push(PlannedEvent::Pause { ms: 20 });
                evs.push(PlannedEvent::MouseUp {
                    x: pt.map(|p| p.0),
                    y: pt.map(|p| p.1),
                    button: *button,
                });
            }
            evs
        }
        Command::Double { x, y } => plan_command(
            &Command::Click {
                x: *x,
                y: *y,
                button: MouseButton::Left,
                count: 2,
            },
            mapping,
            space,
            cursor_global,
        ),
        Command::Drag { x1, y1, x2, y2 } => {
            let (gx1, gy1) = mapping.model_to_global(space, *x1, *y1);
            let (gx2, gy2) = mapping.model_to_global(space, *x2, *y2);
            vec![PlannedEvent::Drag {
                x1: gx1,
                y1: gy1,
                x2: gx2,
                y2: gy2,
                button: MouseButton::Left,
            }]
        }
        Command::Scroll { x, y, dx, dy } => {
            let pt = x
                .zip(*y)
                .map(|(mx, my)| mapping.model_to_global(space, mx, my));
            let mut evs = Vec::new();
            if let Some((gx, gy)) = pt {
                evs.push(PlannedEvent::Move { x: gx, y: gy });
            }
            evs.push(PlannedEvent::Scroll {
                x: pt.map(|p| p.0),
                y: pt.map(|p| p.1),
                dx_lines: scroll_lines(*dx),
                dy_lines: scroll_lines(*dy),
            });
            evs
        }
        Command::Type { text } => vec![PlannedEvent::TypeText { text: text.clone() }],
        Command::Press { keys } => {
            let mut evs = Vec::with_capacity(keys.len() * 2 + 1);
            for k in keys {
                evs.push(PlannedEvent::KeyDown { key: k.clone() });
            }
            evs.push(PlannedEvent::Pause { ms: 15 });
            for k in keys.iter().rev() {
                evs.push(PlannedEvent::KeyUp { key: k.clone() });
            }
            evs
        }
        Command::HoldKey { key } => vec![PlannedEvent::KeyDown { key: key.clone() }],
        Command::ReleaseKey { key } => vec![PlannedEvent::KeyUp { key: key.clone() }],
        Command::HoldMouse { button } => vec![PlannedEvent::MouseDown {
            x: cursor_global.map(|p| p.0),
            y: cursor_global.map(|p| p.1),
            button: *button,
        }],
        Command::ReleaseMouse { button } => vec![PlannedEvent::MouseUp {
            x: None,
            y: None,
            button: button.unwrap_or(MouseButton::Left),
        }],
        Command::Wait { ms } => vec![PlannedEvent::Pause { ms: *ms }],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn let_go_moves_held_mouse_back_to_press_origin() {
        let mut held = Held::default();
        held.record_key_down("shift");
        held.record_mouse_down(MouseButton::Left, Some((120.0, 340.0)));
        let (evs, released) = held.let_go_events();
        assert_eq!(released, vec!["mouse_left", "shift"]);
        assert_eq!(
            evs,
            vec![
                PlannedEvent::Move { x: 120.0, y: 340.0 },
                PlannedEvent::MouseUp {
                    x: Some(120.0),
                    y: Some(340.0),
                    button: MouseButton::Left
                },
                PlannedEvent::KeyUp {
                    key: "shift".into()
                }
            ]
        );
        assert!(held.is_empty());
    }

    #[test]
    fn mapping_converts_norm1000_to_virtual_desktop_coords() {
        let mapping = Mapping {
            region: [-1920.0, 0.0, 1920.0, 1080.0],
            frame_w: 1920,
            frame_h: 1080,
        };
        let (gx, gy) = mapping.model_to_global(CoordSpace::Norm1000, 500.0, 500.0);
        assert!((gx - (-960.0)).abs() < 1.5);
        assert!((gy - 540.0).abs() < 1.5);
    }
}
