//! Process identity, top-level window enumeration, display enumeration,
//! restore/maximize, foreground activation, and `ShellExecuteW` app/URL open.
//! 1:1 port of `freefall/clients/windows/src/win/probe.rs`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;

use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, MONITORINFOF_PRIMARY, SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED,
    SetForegroundWindow, ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};
use zest_core::computer::{DisplayInfo, WindowInfo};

use super::winlist::{self, RawWindow};

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32) -> Option<Process> {
    if pid == 0 {
        return None;
    }
    unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    }
    .ok()
    .map(Process)
}

pub fn start_time(pid: u32) -> Option<u64> {
    let p = open(pid)?;
    if unsafe { WaitForSingleObject(p.0, 0) } != WAIT_TIMEOUT {
        return None;
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe { GetProcessTimes(p.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let t = winlist::filetime(created.dwLowDateTime, created.dwHighDateTime);
    (t != 0).then_some(t)
}

pub fn memo_start_time() -> impl Fn(u32) -> Option<u64> {
    let seen = RefCell::new(HashMap::new());
    move |pid| {
        *seen
            .borrow_mut()
            .entry(pid)
            .or_insert_with(|| start_time(pid))
    }
}

pub fn image_path(pid: u32) -> Option<String> {
    let p = open(pid)?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(p.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

pub fn app_name(pid: u32) -> String {
    image_path(pid)
        .map(|p| winlist::exe_stem(&p))
        .unwrap_or_else(|| format!("pid-{pid}"))
}

pub fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

pub fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

pub fn cursor_pos() -> Option<(f64, f64)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }
        .ok()
        .map(|_| (pt.x as f64, pt.y as f64))
}

pub fn foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

pub fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn title(raw: isize) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd(raw), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe extern "system" fn collect_hwnd(h: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    out.push(h);
    BOOL(1)
}

fn hosted(h: HWND, class: &str) -> Vec<(String, u32, isize)> {
    if class != winlist::FRAME_HOST_CLASS {
        return Vec::new();
    }
    let mut children: Vec<HWND> = Vec::new();
    let _ = unsafe {
        EnumChildWindows(
            Some(h),
            Some(collect_hwnd),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        )
    };
    children
        .into_iter()
        .map(|c| (class_name(c), pid_of(c), c.0 as isize))
        .collect()
}

fn frame_host(pid: u32, class: &str) -> bool {
    class == winlist::FRAME_HOST_CLASS
        && image_path(pid).is_some_and(|p| winlist::is_frame_host_image(&p))
}

pub fn owner_of(h: HWND) -> (u32, isize) {
    let class = class_name(h);
    let pid = pid_of(h);
    let raw = RawWindow {
        hwnd: h.0 as isize,
        pid,
        hosted: hosted(h, &class),
        frame_host: frame_host(pid, &class),
        class,
        ..Default::default()
    };
    winlist::owner(&raw)
}

fn raw_window(h: HWND) -> RawWindow {
    unsafe {
        let mut cloaked = 0u32;
        let cloaked =
            DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4)
                .is_ok()
                && cloaked != 0;
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            let _ = GetWindowRect(h, &mut r);
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let class = class_name(h);
        let pid = pid_of(h);
        let win_title = title(h.0 as isize);
        RawWindow {
            hwnd: h.0 as isize,
            pid,
            hosted: hosted(h, &class),
            frame_host: frame_host(pid, &class),
            class,
            title: win_title,
            visible: IsWindowVisible(h).as_bool(),
            cloaked,
            iconic: IsIconic(h).as_bool(),
            tool: ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0,
            bounds: [r.left, r.top, r.right, r.bottom],
        }
    }
}

pub fn raw_windows() -> Vec<RawWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    if unsafe {
        EnumWindows(
            Some(collect_hwnd),
            LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
        )
    }
    .is_err()
    {
        return Vec::new();
    }
    hwnds.into_iter().map(raw_window).collect()
}

/// Top-level visible windows with resolved Store/UWP app ownership & DWM bounds.
/// Includes minimized windows (`minimized: true`) so the picker and Drive mode
/// can select and restore/maximize them.
pub fn windows() -> Vec<WindowInfo> {
    let mons = monitors();
    let raws = raw_windows();
    let start_fn = memo_start_time();
    let mut out = Vec::new();
    for w in raws {
        if !w.visible || w.cloaked {
            continue;
        }
        let (pid, _) = winlist::owner(&w);
        let Some(st) = start_fn(pid) else {
            continue;
        };
        let app = app_name(pid);
        let bounds = w.rect();
        let cx = bounds[0] + bounds[2] * 0.5;
        let cy = bounds[1] + bounds[3] * 0.5;
        let display_id = mons
            .iter()
            .find(|m| {
                cx >= m.bounds[0]
                    && cx < m.bounds[0] + m.bounds[2]
                    && cy >= m.bounds[1]
                    && cy < m.bounds[1] + m.bounds[3]
            })
            .map(|m| m.id)
            .unwrap_or(1);
        out.push(WindowInfo {
            hwnd: w.hwnd,
            pid,
            start_time: st,
            title: w.title,
            app,
            class_name: w.class,
            bounds,
            minimized: w.iconic,
            cloaked: w.cloaked,
            display_id,
        });
    }
    out
}

/// Picker-ready window list: excludes Zest itself, companion bar, tool windows
/// without titles, shell windows, and `ZEST_COMPUTER_EXCLUDE` apps.
pub fn picker_windows(exclude_pid: u32) -> Vec<WindowInfo> {
    windows()
        .into_iter()
        .filter(|w| {
            w.pid != exclude_pid
                && !w.title.trim().is_empty()
                && !w.title.starts_with("Zest  /  Computer")
                && !winlist::is_shell_window(&w.class_name)
                && !winlist::is_excluded_process(&w.app)
                && (w.minimized || (w.bounds[2] >= 40.0 && w.bounds[3] >= 30.0))
        })
        .collect()
}

unsafe extern "system" fn collect_monitor(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, bool, RECT)>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        out.push((m, info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
    }
    BOOL(1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MonitorHandle {
    pub handle: HMONITOR,
    pub rect: [i32; 4],
    pub primary: bool,
}

pub fn raw_monitors() -> Vec<MonitorHandle> {
    let mut found: Vec<(HMONITOR, bool, RECT)> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&mut found as *mut _ as isize),
        )
    };
    found.sort_by_key(|(_, primary, r)| (!primary, r.left, r.top));
    found
        .into_iter()
        .map(|(handle, primary, r)| MonitorHandle {
            handle,
            rect: [r.left, r.top, r.right, r.bottom],
            primary,
        })
        .collect()
}

pub fn monitors() -> Vec<DisplayInfo> {
    raw_monitors()
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let id = i as u32 + 1;
            let w = (m.rect[2] - m.rect[0]) as f64;
            let h = (m.rect[3] - m.rect[1]) as f64;
            let name = if m.primary {
                format!("Monitor {id} ({:.0}×{:.0}, Primary)", w, h)
            } else {
                format!("Monitor {id} ({:.0}×{:.0})", w, h)
            };
            DisplayInfo {
                id,
                name,
                bounds: [m.rect[0] as f64, m.rect[1] as f64, w, h],
                scale: 1.0,
                primary: m.primary,
            }
        })
        .collect()
}

/// Restore or maximize a top-level window and bring it to foreground.
pub fn set_window_state(raw_hwnd: isize, maximize: bool) -> Result<String, String> {
    let h = hwnd(raw_hwnd);
    if !unsafe { IsWindowVisible(h).as_bool() } {
        return Err("Bound window is no longer visible.".into());
    }
    let cmd = if maximize {
        SW_SHOWMAXIMIZED
    } else {
        SW_RESTORE
    };
    unsafe {
        let _ = ShowWindow(h, cmd);
    }
    for _ in 0..25 {
        if !unsafe { IsIconic(h).as_bool() } {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if unsafe { IsIconic(h).as_bool() } {
        return Err("Window remained minimized after ShowWindow.".into());
    }
    std::thread::sleep(std::time::Duration::from_millis(120));
    let _ = unsafe { SetForegroundWindow(h) };
    for _ in 0..10 {
        if foreground_hwnd() == raw_hwnd {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(if maximize {
        "Window maximized.".into()
    } else {
        "Window restored.".into()
    })
}

/// Bring `raw_hwnd` to foreground (restoring only if currently iconic).
pub fn activate_window(raw_hwnd: isize) -> Result<(), String> {
    let h = hwnd(raw_hwnd);
    if unsafe { IsIconic(h).as_bool() } {
        let _ = unsafe { ShowWindow(h, SW_RESTORE) };
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if foreground_hwnd() != raw_hwnd {
        let _ = unsafe { SetForegroundWindow(h) };
        for _ in 0..12 {
            if foreground_hwnd() == raw_hwnd {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    Ok(())
}

/// Open an app name, folder, or `https://` URL via `ShellExecuteW` (never `cmd.exe`).
/// First checks if a matching open window already exists and focuses it!
pub fn open_target(target: &str) -> Result<String, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("open target is empty".into());
    }
    let low = trimmed.to_ascii_lowercase();
    let is_url =
        low.starts_with("http://") || low.starts_with("https://") || low.starts_with("mailto:");

    // If not a URL, check whether an existing window matches the app name or title and bring it up.
    if !is_url {
        let wins = windows();
        if let Some(found) = wins.iter().find(|w| {
            !winlist::is_shell_window(&w.class_name)
                && (w.app.eq_ignore_ascii_case(trimmed)
                    || w.title.to_ascii_lowercase().contains(&low))
        }) {
            let _ = activate_window(found.hwnd);
            return Ok(format!("Switched to {}", found.app));
        }
    }

    let verb = HSTRING::from("open");
    let file = HSTRING::from(trimmed);
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOW,
        )
    };
    if (rc.0 as isize) <= 32 {
        return Err(format!(
            "open '{trimmed}' failed (ShellExecuteW code {})",
            rc.0 as isize
        ));
    }
    Ok(format!("Opened {trimmed}"))
}
