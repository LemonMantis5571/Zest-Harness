//! Top-level window attribution, Store/UWP CoreWindow resolution, Explorer
//! shell filtering, and stale monitor key invalidation — 1:1 port of
//! `freefall/clients/windows/src/winlist.rs`.

use zest_core::computer::{TargetBinding, WindowInfo};

pub const FRAME_HOST_CLASS: &str = "ApplicationFrameWindow";
pub const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
pub const FRAME_HOST_IMAGE: &str = "ApplicationFrameHost.exe";

pub const SHELL_CLASSES: [&str; 5] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "#32769",
];

pub const FOLDER_CLASSES: [&str; 2] = ["CabinetWClass", "ExploreWClass"];

pub fn stale_monitor_keys(old: &[(isize, [i32; 4])], new: &[(isize, [i32; 4])]) -> Vec<isize> {
    let mut stale = Vec::new();
    for (i, (handle, rect)) in old.iter().enumerate() {
        let survives = new.get(i).is_some_and(|(h, r)| h == handle && r == rect);
        if !survives {
            stale.push(-((i as isize) + 1));
        }
    }
    stale
}

pub fn filetime(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

pub fn is_shell_window(class: &str) -> bool {
    SHELL_CLASSES.contains(&class)
}

pub fn is_frame_host_image(image_path: &str) -> bool {
    image_path
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|f| f.eq_ignore_ascii_case(FRAME_HOST_IMAGE))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub visible: bool,
    pub cloaked: bool,
    pub iconic: bool,
    pub tool: bool,
    pub bounds: [i32; 4],
    pub class: String,
    pub title: String,
    pub hosted: Vec<(String, u32, isize)>,
    pub frame_host: bool,
}

impl RawWindow {
    pub fn rect(&self) -> [f64; 4] {
        let [l, t, r, b] = self.bounds;
        [l as f64, t as f64, (r - l) as f64, (b - t) as f64]
    }
}

/// Resolve the true app process and UIA root HWND (handles Store/UWP apps
/// hosted inside `ApplicationFrameHost.exe` via their child `CoreWindow`).
pub fn owner(w: &RawWindow) -> (u32, isize) {
    if w.class == FRAME_HOST_CLASS && w.frame_host {
        if let Some((_, pid, hwnd)) = w
            .hosted
            .iter()
            .find(|(class, pid, _)| class == CORE_WINDOW_CLASS && *pid != w.pid)
        {
            return (*pid, *hwnd);
        }
    }
    (w.pid, w.hwnd)
}

/// Filter out Explorer desktop/taskbar shell windows whenever a folder window is open.
pub fn ax_windows(windows: &[(isize, &str)]) -> Vec<isize> {
    let folder = windows
        .iter()
        .any(|(_, class)| FOLDER_CLASSES.contains(class));
    windows
        .iter()
        .filter(|(_, class)| !folder || !(class.is_empty() || is_shell_window(class)))
        .map(|(h, _)| *h)
        .collect()
}

/// First non-zero HWND in `(focus, caret, active)`, else `fallback`.
pub fn first_window(candidates: &[isize], fallback: isize) -> isize {
    candidates
        .iter()
        .copied()
        .find(|h| *h != 0)
        .unwrap_or(fallback)
}

/// Windows matching `binding`, bottom-to-top (paint order) so overlapping upper windows win.
pub fn paint_order(windows: &[WindowInfo], binding: TargetBinding) -> Vec<(isize, [f64; 4])> {
    windows
        .iter()
        .rev()
        .filter(|w| {
            !w.cloaked
                && !w.minimized
                && w.bounds[2] > 0.0
                && w.bounds[3] > 0.0
                && w.pid == binding.pid
                && (binding.start_time == 0 || w.start_time == binding.start_time)
                && (binding.hwnd == 0
                    || w.hwnd == binding.hwnd
                    || matches!(w.class_name.as_str(), "#32770" | "#32768"))
        })
        .map(|w| (w.hwnd, w.bounds))
        .collect()
}

pub fn exe_stem(image_path: &str) -> String {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .to_string()
}

/// Check `ZEST_COMPUTER_EXCLUDE` (comma-separated process names without `.exe`).
pub fn is_excluded_process(app_stem: &str) -> bool {
    let Ok(raw) = std::env::var("ZEST_COMPUTER_EXCLUDE") else {
        return false;
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|ex| ex.eq_ignore_ascii_case(app_stem))
}
