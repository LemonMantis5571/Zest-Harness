//! Drive (`SendInput` with `EVENT_TAG`, 15 ms paced UTF-16 typing, live typing
//! watch, smooth interpolated drags, `let_go` cleanup) and Background
//! (`PostMessageW`) input execution — 1:1 port of
//! `freefall/clients/windows/src/win/input.rs` + `background.rs`.

use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WindowFromPoint,
};
use zest_core::computer::{Held, Mode, MouseButton, PlannedEvent, TargetBinding};

use super::hooks;
use super::keys::{self, HeldLayout, Typed, Vk};
use super::probe;
use super::winlist;

#[derive(Default)]
pub struct WinInput {
    held: Held,
    held_layout: HeldLayout<HKL>,
}

fn screen_and_layout() -> ([i32; 4], HKL) {
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        (screen, GetKeyboardLayout(thread))
    }
}

fn owned_by(h: HWND, target: TargetBinding) -> bool {
    if h.0.is_null() {
        return false;
    }
    let pid = probe::pid_of(h);
    pid == target.pid
        && (target.start_time == 0 || probe::start_time(target.pid) == Some(target.start_time))
}

fn send_mouse(dx: i32, dy: i32, data: i32, flags: u32) -> Result<(), String> {
    let rec = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: keys::EXTRA_INFO,
            },
        },
    };
    let sent = unsafe { SendInput(&[rec], size_of::<INPUT>() as i32) };
    if sent != 1 {
        return Err("input: SendInput mouse event blocked (UIPI or secure desktop)".into());
    }
    Ok(())
}

fn send_key_records(records: &[(u16, u16, u32)]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    let inputs: Vec<INPUT> = records
        .iter()
        .map(|&(vk, scan, flags)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: keys::EXTRA_INFO,
                },
            },
        })
        .collect();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize };
    if sent < inputs.len() {
        return Err("input: SendInput keyboard event blocked (UIPI or secure desktop)".into());
    }
    Ok(())
}

fn resolve_vk(key: &str, layout: HKL) -> Result<u16, String> {
    match keys::virtual_key(key)? {
        Vk::Code(vk) => Ok(vk),
        Vk::NeedsLayout(c) => {
            let mut buf = [0u16; 2];
            if c.encode_utf16(&mut buf).len() != 1 {
                return Err(format!("key {c:?} is not a single layout key"));
            }
            let scan = unsafe { VkKeyScanExW(buf[0], layout) };
            keys::layout_vk(c, scan)
        }
    }
}

fn point_lparam(x: i32, y: i32) -> isize {
    (((y as u16) as usize) << 16 | ((x as u16) as usize)) as isize
}

fn key_lparam(msg: u32, scan: u32, extended: bool) -> isize {
    let mut lp: usize = 1 | (((scan & 0xFF) as usize) << 16);
    if extended {
        lp |= 1 << 24;
    }
    if msg == WM_KEYUP {
        lp |= (1 << 30) | (1 << 31);
    }
    lp as isize
}

fn focus_window(target: TargetBinding) -> Result<HWND, String> {
    let wins = probe::windows();
    let top = winlist::paint_order(&wins, target)
        .last()
        .map(|(h, _)| probe::hwnd(*h))
        .ok_or("off_target_window")?;
    let top = probe::hwnd(probe::owner_of(top).1);
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let candidates = if GetGUIThreadInfo(thread, &mut gui).is_ok() {
            [gui.hwndFocus, gui.hwndCaret, gui.hwndActive].map(|h| h.0 as isize)
        } else {
            [0; 3]
        };
        let h = probe::hwnd(winlist::first_window(&candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

fn post_msg(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }
        .map_err(|e| format!("input: PostMessageW failed: {e}"))
}

impl WinInput {
    pub fn held_names(&self) -> Vec<String> {
        self.held.names()
    }

    pub fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        match mode {
            Mode::Drive => self.drive(events, target),
            Mode::Background => {
                let t = target.ok_or("Background mode requires a bound window")?;
                self.background(events, t)
            }
            Mode::Watch | Mode::Guide => Err("Input is disabled in Watch/Guide mode.".into()),
        }
    }

    fn drive(
        &mut self,
        events: &[PlannedEvent],
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;

        // In Private Drive mode, bring the bound window forward cleanly if needed.
        if let Some(t) = target {
            if t.hwnd != 0 {
                let fg = unsafe { GetForegroundWindow() };
                if !owned_by(fg, t) {
                    let _ = probe::activate_window(t.hwnd);
                }
            }
        }

        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_batch(front_layout);
        let result = self.drive_events(events, screen, layout, target);
        self.held_layout.after_batch(&self.held, layout);
        if result.is_err() {
            let _ = self.let_go();
        }
        result
    }

    fn drive_events(
        &mut self,
        events: &[PlannedEvent],
        screen: [i32; 4],
        layout: HKL,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        let mut cursor = probe::cursor_pos();

        for ev in events {
            if hooks::kill_triggered() {
                return Err("interrupted: Esc kill switch triggered".into());
            }
            match ev {
                PlannedEvent::Move { x, y } => {
                    let ax = keys::absolute(*x, screen[0], screen[2])?;
                    let ay = keys::absolute(*y, screen[1], screen[3])?;
                    send_mouse(
                        ax,
                        ay,
                        0,
                        keys::MOUSEEVENTF_MOVE
                            | keys::MOUSEEVENTF_ABSOLUTE
                            | keys::MOUSEEVENTF_VIRTUALDESK,
                    )?;
                    cursor = Some((*x, *y));
                }
                PlannedEvent::MouseDown { x, y, button } => {
                    let (dn, _) = keys::button_flags(*button);
                    if let (Some(px), Some(py)) = (*x, *y) {
                        let ax = keys::absolute(px, screen[0], screen[2])?;
                        let ay = keys::absolute(py, screen[1], screen[3])?;
                        send_mouse(
                            ax,
                            ay,
                            0,
                            dn | keys::MOUSEEVENTF_MOVE
                                | keys::MOUSEEVENTF_ABSOLUTE
                                | keys::MOUSEEVENTF_VIRTUALDESK,
                        )?;
                        cursor = Some((px, py));
                    } else {
                        send_mouse(0, 0, 0, dn)?;
                    }
                    self.held.record_mouse_down(*button, cursor);
                }
                PlannedEvent::MouseUp { x, y, button } => {
                    let (_, up) = keys::button_flags(*button);
                    if let (Some(px), Some(py)) = (*x, *y) {
                        let ax = keys::absolute(px, screen[0], screen[2])?;
                        let ay = keys::absolute(py, screen[1], screen[3])?;
                        send_mouse(
                            ax,
                            ay,
                            0,
                            up | keys::MOUSEEVENTF_MOVE
                                | keys::MOUSEEVENTF_ABSOLUTE
                                | keys::MOUSEEVENTF_VIRTUALDESK,
                        )?;
                        cursor = Some((px, py));
                    } else {
                        send_mouse(0, 0, 0, up)?;
                    }
                    self.held.record_mouse_up(*button);
                }
                PlannedEvent::Drag {
                    x1,
                    y1,
                    x2,
                    y2,
                    button,
                } => {
                    let (dn, up) = keys::button_flags(*button);
                    let ax1 = keys::absolute(*x1, screen[0], screen[2])?;
                    let ay1 = keys::absolute(*y1, screen[1], screen[3])?;
                    let ax2 = keys::absolute(*x2, screen[0], screen[2])?;
                    let ay2 = keys::absolute(*y2, screen[1], screen[3])?;
                    let abs_move = keys::MOUSEEVENTF_MOVE
                        | keys::MOUSEEVENTF_ABSOLUTE
                        | keys::MOUSEEVENTF_VIRTUALDESK;

                    // 1. Move to start and hover briefly so React/Electron registers hover state.
                    send_mouse(ax1, ay1, 0, abs_move)?;
                    std::thread::sleep(Duration::from_millis(35));

                    // 2. Press button down and record in `held` so error/kill always releases safely!
                    send_mouse(ax1, ay1, 0, dn | abs_move)?;
                    self.held.record_mouse_down(*button, Some((*x1, *y1)));
                    std::thread::sleep(Duration::from_millis(75));

                    // 3. Smooth interpolated steps so Chromium/Electron/HTML5 drag-start threshold triggers cleanly.
                    let dist = ((*x2 - *x1).hypot(*y2 - *y1)).max(1.0);
                    let steps = ((dist / 22.0).round() as usize).clamp(12, 28);
                    for s in 1..=steps {
                        if hooks::kill_triggered() {
                            return Err("interrupted: Esc kill switch during drag".into());
                        }
                        let t = s as f64 / steps as f64;
                        let ix = x1 + (x2 - x1) * t;
                        let iy = y1 + (y2 - y1) * t;
                        let iax = keys::absolute(ix, screen[0], screen[2])?;
                        let iay = keys::absolute(iy, screen[1], screen[3])?;
                        send_mouse(iax, iay, 0, abs_move)?;
                        std::thread::sleep(Duration::from_millis(14));
                    }

                    // 4. Settle briefly at destination so drop zone highlights before release.
                    std::thread::sleep(Duration::from_millis(75));
                    send_mouse(ax2, ay2, 0, up | abs_move)?;
                    self.held.record_mouse_up(*button);
                    std::thread::sleep(Duration::from_millis(30));
                    cursor = Some((*x2, *y2));
                }
                PlannedEvent::Scroll {
                    x,
                    y,
                    dx_lines,
                    dy_lines,
                } => {
                    if let (Some(px), Some(py)) = (*x, *y) {
                        let ax = keys::absolute(px, screen[0], screen[2])?;
                        let ay = keys::absolute(py, screen[1], screen[3])?;
                        send_mouse(
                            ax,
                            ay,
                            0,
                            keys::MOUSEEVENTF_MOVE
                                | keys::MOUSEEVENTF_ABSOLUTE
                                | keys::MOUSEEVENTF_VIRTUALDESK,
                        )?;
                        cursor = Some((px, py));
                    } else if let Some(t) = target {
                        // Instant `scroll down` from the companion bar may have the cursor
                        // parked over the bar instead of the target window: center on target first.
                        let cur_on_target = cursor.is_some_and(|(cx, cy)| {
                            let h = unsafe {
                                WindowFromPoint(POINT {
                                    x: cx.floor() as i32,
                                    y: cy.floor() as i32,
                                })
                            };
                            owned_by(h, t)
                        });
                        if !cur_on_target {
                            let wins = probe::windows();
                            if let Some((_, rect)) = winlist::paint_order(&wins, t).last() {
                                let cx = rect[0] + rect[2] * 0.5;
                                let cy = rect[1] + rect[3] * 0.5;
                                let ax = keys::absolute(cx, screen[0], screen[2])?;
                                let ay = keys::absolute(cy, screen[1], screen[3])?;
                                send_mouse(
                                    ax,
                                    ay,
                                    0,
                                    keys::MOUSEEVENTF_MOVE
                                        | keys::MOUSEEVENTF_ABSOLUTE
                                        | keys::MOUSEEVENTF_VIRTUALDESK,
                                )?;
                                cursor = Some((cx, cy));
                            }
                        }
                    }
                    if *dy_lines != 0 {
                        let delta = keys::vertical_wheel_delta(*dy_lines)
                            .ok_or("scroll distance exceeds Windows wheel range")?;
                        send_mouse(0, 0, delta as i32, keys::MOUSEEVENTF_WHEEL)?;
                    }
                    if *dx_lines != 0 {
                        let delta = keys::horizontal_wheel_delta(*dx_lines)
                            .ok_or("horizontal scroll exceeds Windows wheel range")?;
                        send_mouse(0, 0, delta as i32, keys::MOUSEEVENTF_HWHEEL)?;
                    }
                }
                PlannedEvent::KeyDown { key } => {
                    let vk = resolve_vk(key, layout)?;
                    let flags = if keys::is_extended(key) {
                        keys::KEYEVENTF_EXTENDEDKEY
                    } else {
                        0
                    };
                    send_key_records(&[(vk, 0, flags)])?;
                    self.held.record_key_down(key);
                }
                PlannedEvent::KeyUp { key } => {
                    let vk = resolve_vk(key, layout)?;
                    let mut flags = keys::KEYEVENTF_KEYUP;
                    if keys::is_extended(key) {
                        flags |= keys::KEYEVENTF_EXTENDEDKEY;
                    }
                    send_key_records(&[(vk, 0, flags)])?;
                    self.held.record_key_up(key);
                }
                PlannedEvent::TypeText { text } => {
                    let input_at_start = hooks::user_input_count();
                    let mut fg_at_start: Option<isize> = None;
                    let pieces = keys::typed(text);
                    for (idx, piece) in pieces.iter().enumerate() {
                        if idx > 0 {
                            std::thread::sleep(Duration::from_millis(keys::TYPE_GAP_MS));
                            let cur_input = hooks::user_input_count();
                            if cur_input == u64::MAX || hooks::kill_triggered() {
                                return Err("interrupted: kill switch or hooks lost".into());
                            }
                            if cur_input != input_at_start {
                                return Err("interrupted: user input while typing".into());
                            }
                            keys::modifier_guard(
                                &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
                                &keys::held_vks(&self.held),
                            )?;
                            let fg = probe::foreground_hwnd();
                            if let Some(t) = target {
                                if !owned_by(probe::hwnd(fg), t) {
                                    return Err(
                                        "off_target_window: target app is no longer in front"
                                            .into(),
                                    );
                                }
                            }
                            match fg_at_start {
                                None => fg_at_start = Some(fg),
                                Some(prev) if prev != fg => {
                                    return Err(
                                        "off_target_window: focus changed while typing".into()
                                    );
                                }
                                _ => {}
                            }
                        }
                        let (vk, scan, flags) = match *piece {
                            Typed::Key(vk) => (vk, 0, 0),
                            Typed::Unit(u) => (0, u, keys::KEYEVENTF_UNICODE),
                        };
                        send_key_records(&[
                            (vk, scan, flags),
                            (vk, scan, flags | keys::KEYEVENTF_KEYUP),
                        ])?;
                    }
                }
                PlannedEvent::Pause { ms } => {
                    std::thread::sleep(Duration::from_millis(*ms));
                }
            }
        }

        Ok("hid-events")
    }

    fn background(
        &mut self,
        events: &[PlannedEvent],
        target: TargetBinding,
    ) -> Result<&'static str, String> {
        let (_, layout) = screen_and_layout();
        let mut focus: Option<HWND> = None;
        let mut last_pt: Option<(f64, f64)> = None;

        for ev in events {
            match ev {
                PlannedEvent::Move { x, y } => {
                    let pt = POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(pt) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    let mut client = pt;
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                    }
                    post_msg(h, WM_MOUSEMOVE, 0, point_lparam(client.x, client.y))?;
                    last_pt = Some((*x, *y));
                }
                PlannedEvent::MouseDown { x, y, button } => {
                    let (px, py) = x
                        .zip(*y)
                        .or(last_pt)
                        .ok_or("Background click needs coordinates")?;
                    let pt = POINT {
                        x: px.floor() as i32,
                        y: py.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(pt) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    let mut client = pt;
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                    }
                    let (msg, wp) = match button {
                        MouseButton::Left => (WM_LBUTTONDOWN, 0x0001usize),
                        MouseButton::Right => (WM_RBUTTONDOWN, 0x0002usize),
                        MouseButton::Middle => (WM_MBUTTONDOWN, 0x0010usize),
                    };
                    post_msg(h, msg, wp, point_lparam(client.x, client.y))?;
                    last_pt = Some((px, py));
                }
                PlannedEvent::MouseUp { x, y, button } => {
                    let (px, py) = x
                        .zip(*y)
                        .or(last_pt)
                        .ok_or("Background mouse up needs coordinates")?;
                    let pt = POINT {
                        x: px.floor() as i32,
                        y: py.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(pt) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    let mut client = pt;
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                    }
                    let msg = match button {
                        MouseButton::Left => WM_LBUTTONUP,
                        MouseButton::Right => WM_RBUTTONUP,
                        MouseButton::Middle => WM_MBUTTONUP,
                    };
                    post_msg(h, msg, 0, point_lparam(client.x, client.y))?;
                    last_pt = Some((px, py));
                }
                PlannedEvent::Drag {
                    x1,
                    y1,
                    x2,
                    y2,
                    button,
                } => {
                    let p1 = POINT {
                        x: x1.floor() as i32,
                        y: y1.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(p1) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    let (dn_msg, up_msg, wp) = match button {
                        MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize),
                        MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize),
                        MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize),
                    };
                    let mut c1 = p1;
                    let mut c2 = POINT {
                        x: x2.floor() as i32,
                        y: y2.floor() as i32,
                    };
                    unsafe {
                        let _ = ScreenToClient(h, &mut c1);
                        let _ = ScreenToClient(h, &mut c2);
                    }
                    post_msg(h, WM_MOUSEMOVE, 0, point_lparam(c1.x, c1.y))?;
                    post_msg(h, dn_msg, wp, point_lparam(c1.x, c1.y))?;
                    for s in 1..=10 {
                        let ix = c1.x + (c2.x - c1.x) * s / 10;
                        let iy = c1.y + (c2.y - c1.y) * s / 10;
                        post_msg(h, WM_MOUSEMOVE, wp, point_lparam(ix, iy))?;
                        std::thread::sleep(Duration::from_millis(12));
                    }
                    post_msg(h, up_msg, 0, point_lparam(c2.x, c2.y))?;
                    last_pt = Some((*x2, *y2));
                }
                PlannedEvent::Scroll {
                    x,
                    y,
                    dx_lines,
                    dy_lines,
                } => {
                    let h = if let (Some(px), Some(py)) = (*x, *y) {
                        let pt = POINT {
                            x: px.floor() as i32,
                            y: py.floor() as i32,
                        };
                        let w = unsafe { WindowFromPoint(pt) };
                        if !owned_by(w, target) {
                            return Err("off_target_window".into());
                        }
                        w
                    } else {
                        match focus {
                            Some(h) => h,
                            None => *focus.insert(focus_window(target)?),
                        }
                    };
                    let lp = point_lparam(
                        x.unwrap_or(0.0).floor() as i32,
                        y.unwrap_or(0.0).floor() as i32,
                    );
                    if *dy_lines != 0 {
                        let delta = keys::vertical_wheel_delta(*dy_lines)
                            .ok_or("scroll distance exceeds Windows wheel range")?;
                        post_msg(h, WM_MOUSEWHEEL, ((delta as u16) as usize) << 16, lp)?;
                    }
                    if *dx_lines != 0 {
                        let delta = keys::horizontal_wheel_delta(*dx_lines)
                            .ok_or("horizontal scroll exceeds Windows wheel range")?;
                        post_msg(h, WM_MOUSEHWHEEL, ((delta as u16) as usize) << 16, lp)?;
                    }
                }
                PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                    let h = match focus {
                        Some(h) => h,
                        None => *focus.insert(focus_window(target)?),
                    };
                    let vk = resolve_vk(key, layout)?;
                    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                    let msg = if matches!(ev, PlannedEvent::KeyUp { .. }) {
                        WM_KEYUP
                    } else {
                        WM_KEYDOWN
                    };
                    let ext = keys::EXTENDED_VKS.contains(&vk);
                    post_msg(h, msg, vk as usize, key_lparam(msg, scan, ext))?;
                }
                PlannedEvent::TypeText { text } => {
                    let h = match focus {
                        Some(h) => h,
                        None => *focus.insert(focus_window(target)?),
                    };
                    for piece in keys::typed(text) {
                        match piece {
                            Typed::Key(vk) => {
                                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                                post_msg(
                                    h,
                                    WM_KEYDOWN,
                                    vk as usize,
                                    key_lparam(WM_KEYDOWN, scan, false),
                                )?;
                                post_msg(
                                    h,
                                    WM_KEYUP,
                                    vk as usize,
                                    key_lparam(WM_KEYUP, scan, false),
                                )?;
                            }
                            Typed::Unit(u) => {
                                post_msg(h, WM_CHAR, u as usize, 1)?;
                            }
                        }
                    }
                }
                PlannedEvent::Pause { ms } => {
                    std::thread::sleep(Duration::from_millis(*ms));
                }
            }
        }
        Ok("pid-events")
    }

    /// Release all held keys and buttons safely (moves held mouse back to press point first!).
    pub fn let_go(&mut self) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let (events, released) = self.held.let_go_events();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_release(front_layout);
        for ev in &events {
            match ev {
                PlannedEvent::Move { x, y } => {
                    if let (Ok(ax), Ok(ay)) = (
                        keys::absolute(*x, screen[0], screen[2]),
                        keys::absolute(*y, screen[1], screen[3]),
                    ) {
                        let _ = send_mouse(
                            ax,
                            ay,
                            0,
                            keys::MOUSEEVENTF_MOVE
                                | keys::MOUSEEVENTF_ABSOLUTE
                                | keys::MOUSEEVENTF_VIRTUALDESK,
                        );
                    }
                }
                PlannedEvent::MouseUp { button, .. } => {
                    let (_, up) = keys::button_flags(*button);
                    let _ = send_mouse(0, 0, 0, up);
                }
                PlannedEvent::KeyUp { key } => {
                    if let Ok(vk) = resolve_vk(key, layout) {
                        let mut flags = keys::KEYEVENTF_KEYUP;
                        if keys::is_extended(key) {
                            flags |= keys::KEYEVENTF_EXTENDEDKEY;
                        }
                        let _ = send_key_records(&[(vk, 0, flags)]);
                    }
                }
                _ => {}
            }
        }
        Ok(released)
    }
}

impl Drop for WinInput {
    fn drop(&mut self) {
        let _ = self.let_go();
    }
}
