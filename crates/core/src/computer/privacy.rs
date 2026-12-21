//! Privacy & target binding primitives, 1:1 port of `freefall/clients/core/src/privacy.rs`.
//!
//! Ensures Private-mode window sessions bind to `(pid, start_time, hwnd)` and
//! fail closed if the target exits, PID gets reused, or a foreign frame arrives.

use serde::{Deserialize, Serialize};

/// Immutable process + window identity so PID reuse can never silently retarget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetBinding {
    pub pid: u32,
    /// Process creation timestamp (Windows `FILETIME` 100ns ticks).
    pub start_time: u64,
    /// Bound top-level window handle (`HWND as isize`, `0` if process-wide).
    pub hwnd: isize,
}

/// What the session is permitted to observe and act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureScope {
    /// Entire monitor (`display_id`), masking excluded windows and companion bar.
    FullScreen { display_id: u32 },
    /// Single bound application/window only; never falls back to full monitor.
    Private { target: TargetBinding },
}

/// One top-level window reported by the platform probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub start_time: u64,
    pub title: String,
    pub app: String,
    pub class_name: String,
    /// `[x, y, width, height]` in virtual desktop pixels (DWM extended frame bounds).
    pub bounds: [f64; 4],
    pub minimized: bool,
    pub cloaked: bool,
    pub display_id: u32,
}

impl WindowInfo {
    pub fn binding(&self) -> TargetBinding {
        TargetBinding {
            pid: self.pid,
            start_time: self.start_time,
            hwnd: self.hwnd,
        }
    }
}

/// Platform process probe seam (checked for PID reuse & window ownership).
pub trait ProcessProbe: Send + Sync {
    fn start_time(&self, pid: u32) -> Option<u64>;
    fn is_alive(&self, binding: TargetBinding) -> bool {
        self.start_time(binding.pid)
            .is_some_and(|st| st == binding.start_time)
    }
}

/// Capture plan telling the OS backend exactly which region and windows may enter a frame.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturePlan {
    pub scope: CaptureScope,
    /// Region `[x, y, w, h]` in virtual desktop coordinates.
    pub region: [f64; 4],
    /// In Private mode, only these windows (belonging to the bound target) are captured.
    pub keep: Vec<WindowInfo>,
    /// Rectangles `[x, y, w, h]` to black out (e.g., companion bar, excluded apps).
    pub masks: Vec<[f64; 4]>,
}

/// Compute a fail-closed [`CapturePlan`] from scope, display bounds, and live windows.
pub fn plan_capture(
    scope: CaptureScope,
    display_bounds: [f64; 4],
    windows: &[WindowInfo],
    mask_rects: &[[f64; 4]],
) -> Result<CapturePlan, String> {
    match scope {
        CaptureScope::FullScreen { .. } => Ok(CapturePlan {
            scope,
            region: display_bounds,
            keep: Vec::new(),
            masks: mask_rects.to_vec(),
        }),
        CaptureScope::Private { target } => {
            let matching: Vec<WindowInfo> = windows
                .iter()
                .filter(|w| {
                    !w.cloaked
                        && w.pid == target.pid
                        && (target.start_time == 0 || w.start_time == target.start_time)
                        && (target.hwnd == 0
                            || w.hwnd == target.hwnd
                            || matches!(w.class_name.as_str(), "#32770" | "#32768"))
                })
                .cloned()
                .collect();
            if matching.is_empty() {
                return Err("Bound window is no longer available. Reconnect to continue.".into());
            }
            if matching.iter().all(|w| w.minimized) {
                return Err("Bound window is minimized.".into());
            }
            let visible: Vec<WindowInfo> = matching
                .into_iter()
                .filter(|w| !w.minimized && w.bounds[2] > 0.0 && w.bounds[3] > 0.0)
                .collect();
            let region = union_bounds(&visible).ok_or("Bound window has empty geometry.")?;
            Ok(CapturePlan {
                scope,
                region,
                keep: visible,
                masks: mask_rects.to_vec(),
            })
        }
    }
}

fn union_bounds(windows: &[WindowInfo]) -> Option<[f64; 4]> {
    let first = windows.first()?;
    let mut left = first.bounds[0];
    let mut top = first.bounds[1];
    let mut right = first.bounds[0] + first.bounds[2];
    let mut bottom = first.bounds[1] + first.bounds[3];
    for w in &windows[1..] {
        left = left.min(w.bounds[0]);
        top = top.min(w.bounds[1]);
        right = right.max(w.bounds[0] + w.bounds[2]);
        bottom = bottom.max(w.bounds[1] + w.bounds[3]);
    }
    Some([left, top, (right - left).max(1.0), (bottom - top).max(1.0)])
}

/// Fail-closed guard verifying that every captured frame matches the session's [`CaptureScope`].
#[derive(Clone, Copy, Debug)]
pub struct FrameGuard {
    scope: CaptureScope,
}

impl FrameGuard {
    pub fn new(scope: CaptureScope) -> Self {
        Self { scope }
    }

    pub fn verify(&self, frame_owner: Option<TargetBinding>) -> Result<(), String> {
        match self.scope {
            CaptureScope::FullScreen { .. } => Ok(()),
            CaptureScope::Private { target } => match frame_owner {
                Some(owner)
                    if owner.pid == target.pid
                        && (target.start_time == 0 || owner.start_time == target.start_time) =>
                {
                    Ok(())
                }
                _ => Err(
                    "Privacy guard rejected a frame that did not belong to the bound window."
                        .into(),
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_guard_rejects_foreign_or_fullscreen_frames_in_private_mode() {
        let target = TargetBinding {
            pid: 42,
            start_time: 1000,
            hwnd: 99,
        };
        let guard = FrameGuard::new(CaptureScope::Private { target });
        assert!(guard.verify(Some(target)).is_ok());
        assert!(guard.verify(None).is_err());
        assert!(guard
            .verify(Some(TargetBinding {
                pid: 42,
                start_time: 2000, // PID reused!
                hwnd: 99,
            }))
            .is_err());
        assert!(guard
            .verify(Some(TargetBinding {
                pid: 43,
                start_time: 1000,
                hwnd: 99,
            }))
            .is_err());
    }
}
