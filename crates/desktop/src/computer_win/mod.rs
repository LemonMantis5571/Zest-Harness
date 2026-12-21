//! Native Rust Windows Computer-Use backend (1:1 port of `freefall/clients/windows`).
//!
//! Runs `Windows.Graphics.Capture` (D3D11 + WIC JPEG 0.7), cached single-RPC
//! `IUIAutomation`, `SendInput` / `PostMessageW`, and `WH_KEYBOARD_LL` +
//! `WH_MOUSE_LL` on dedicated COM-MTA / message-loop threads so [`WindowsBackend`]
//! is `Send + Sync` and never stalls Tokio or GPUI.

pub mod ax;
pub mod capture;
pub mod frame;
pub mod hooks;
pub mod input;
pub mod jpeg;
pub mod keys;
pub mod probe;
pub mod winlist;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use zest_core::computer::{
    AxAction, AxElement, CaptureScope, ComputerBackend, Frame, GuideOverlay, Mode, Observation,
    PlannedEvent, plan_capture,
};

use self::ax::WinAx;
use self::capture::WinCapture;
use self::hooks::InputMonitor;
use self::input::WinInput;

type OverlayCallback = Arc<dyn Fn(GuideOverlay) + Send + Sync>;

enum WorkerReq {
    Observe {
        timestamp_s: f64,
        reply: oneshot::Sender<Result<Observation, String>>,
    },
    GrabFrameOnly {
        timestamp_s: f64,
        reply: oneshot::Sender<Result<Option<Frame>, String>>,
    },
    CropLatest {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        reply: oneshot::Sender<Result<Vec<u8>, String>>,
    },
    PostEvents {
        events: Vec<PlannedEvent>,
        reply: oneshot::Sender<Result<&'static str, String>>,
    },
    ActElement {
        element: AxElement,
        action: AxAction,
        reply: oneshot::Sender<Result<&'static str, String>>,
    },
    OpenTarget {
        target: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    SetWindowState {
        maximize: bool,
        reply: oneshot::Sender<Result<String, String>>,
    },
    LetGo {
        reply: oneshot::Sender<Result<Vec<String>, String>>,
    },
    Shutdown,
}

/// Native Windows implementation of [`ComputerBackend`].
pub struct WindowsBackend {
    mode: Mode,
    scope: CaptureScope,
    target_name: String,
    tx: mpsc::UnboundedSender<WorkerReq>,
    overlay_cb: Option<OverlayCallback>,
    _monitor: Arc<Mutex<Option<InputMonitor>>>,
}

impl WindowsBackend {
    /// Start a native Windows computer-use backend for `scope` and `mode`.
    pub fn start(
        mode: Mode,
        scope: CaptureScope,
        target_name: String,
        companion_pid: Option<u32>,
        overlay_cb: Option<OverlayCallback>,
    ) -> Result<Self, String> {
        let monitor = if mode == Mode::Drive {
            Some(InputMonitor::start()?)
        } else {
            hooks::reset_kill();
            None
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<WorkerReq>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let exclude_pid = std::process::id();
        let target_label = target_name.clone();

        std::thread::Builder::new()
            .name("zest-computer-win".into())
            .spawn(move || {
                unsafe {
                    let _ =
                        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let init_res = (|| -> Result<(WinCapture, WinAx, WinInput), String> {
                    let cap = WinCapture::new()?;
                    let ax = WinAx::new()?;
                    let inp = WinInput::default();
                    Ok((cap, ax, inp))
                })();

                let (mut cap, mut ax, mut inp) = match init_res {
                    Ok(state) => {
                        let _ = ready_tx.send(Ok(()));
                        state
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        unsafe { CoUninitialize() };
                        return;
                    }
                };

                // Pre-warm the WGC capture session in the background right after Connect
                // returns so the first turn's `observe()` gets a frame immediately.
                cap.prewarm(scope);

                while let Some(req) = rx.blocking_recv() {
                    match req {
                        WorkerReq::Observe { timestamp_s, reply } => {
                            let res = do_observe(
                                &mut cap,
                                &mut ax,
                                &inp,
                                scope,
                                &target_label,
                                exclude_pid,
                                companion_pid,
                                timestamp_s,
                            );
                            let _ = reply.send(res);
                        }
                        WorkerReq::GrabFrameOnly { timestamp_s, reply } => {
                            let res = do_grab_only(
                                &mut cap,
                                scope,
                                exclude_pid,
                                companion_pid,
                                timestamp_s,
                            );
                            let _ = reply.send(res);
                        }
                        WorkerReq::CropLatest { x, y, w, h, reply } => {
                            let _ = reply.send(cap.crop_latest_jpeg(x, y, w, h));
                        }
                        WorkerReq::PostEvents { events, reply } => {
                            let target = match scope {
                                CaptureScope::Private { target } => Some(target),
                                CaptureScope::FullScreen { .. } => None,
                            };
                            let _ = reply.send(inp.post(&events, mode, target));
                        }
                        WorkerReq::ActElement {
                            element,
                            action,
                            reply,
                        } => {
                            let _ = reply.send(ax.act(&element, &action, mode == Mode::Background));
                        }
                        WorkerReq::OpenTarget { target, reply } => {
                            let _ = reply.send(probe::open_target(&target));
                        }
                        WorkerReq::SetWindowState { maximize, reply } => {
                            let res = match scope {
                                CaptureScope::Private { target } if target.hwnd != 0 => {
                                    probe::set_window_state(target.hwnd, maximize)
                                }
                                CaptureScope::Private { target } => {
                                    let wins = probe::windows();
                                    if let Some(w) = wins.iter().find(|w| w.pid == target.pid) {
                                        probe::set_window_state(w.hwnd, maximize)
                                    } else {
                                        Err("Bound window not found.".into())
                                    }
                                }
                                CaptureScope::FullScreen { .. } => {
                                    Err("restore/maximize requires single-window Drive mode."
                                        .into())
                                }
                            };
                            let _ = reply.send(res);
                        }
                        WorkerReq::LetGo { reply } => {
                            let _ = reply.send(inp.let_go());
                        }
                        WorkerReq::Shutdown => break,
                    }
                }

                let _ = inp.let_go();
                drop(ax);
                drop(cap);
                unsafe { CoUninitialize() };
            })
            .map_err(|e| format!("computer worker thread failed: {e}"))?;

        ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| "computer worker failed to start")??;

        Ok(Self {
            mode,
            scope,
            target_name,
            tx,
            overlay_cb,
            _monitor: Arc::new(Mutex::new(monitor)),
        })
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerReq::Shutdown);
        if let Ok(mut guard) = self._monitor.lock() {
            guard.take();
        }
    }
}

fn mask_rects_for_scope(
    scope: CaptureScope,
    windows: &[zest_core::computer::WindowInfo],
    companion_pid: Option<u32>,
) -> Vec<[f64; 4]> {
    let mut masks = Vec::new();
    for w in windows {
        if w.minimized || w.cloaked {
            continue;
        }
        let is_companion = companion_pid.is_some_and(|pid| w.pid == pid)
            || w.title.starts_with("Zest  /  Computer");
        let is_excluded = matches!(scope, CaptureScope::FullScreen { .. })
            && winlist::is_excluded_process(&w.app);
        if is_companion || is_excluded {
            masks.push(w.bounds);
        }
    }
    masks
}

#[allow(clippy::too_many_arguments)]
fn do_observe(
    cap: &mut WinCapture,
    ax: &mut WinAx,
    inp: &WinInput,
    scope: CaptureScope,
    target_label: &str,
    exclude_pid: u32,
    companion_pid: Option<u32>,
    timestamp_s: f64,
) -> Result<Observation, String> {
    let live_windows = probe::windows();
    let display_bounds = match scope {
        CaptureScope::FullScreen { display_id } => cap
            .display_bounds(display_id)
            .ok_or("Selected monitor is no longer available.")?,
        CaptureScope::Private { .. } => [0.0, 0.0, 1920.0, 1080.0],
    };

    // Check if single-window target is currently minimized!
    if let CaptureScope::Private { target } = scope {
        let matched: Vec<_> = live_windows
            .iter()
            .filter(|w| {
                !w.cloaked
                    && w.pid == target.pid
                    && (target.start_time == 0 || w.start_time == target.start_time)
                    && (target.hwnd == 0 || w.hwnd == target.hwnd)
            })
            .collect();
        if matched.is_empty() {
            return Err("Bound window is no longer available. Reconnect to retry.".into());
        }
        if matched.iter().all(|w| w.minimized) {
            return Ok(Observation {
                frame: None,
                elements: Vec::new(),
                cursor_global: probe::cursor_pos(),
                held: inp.held_names(),
                minimized: true,
                password_visible: false,
                target_title: target_label.to_string(),
            });
        }
    }

    let masks = mask_rects_for_scope(scope, &live_windows, companion_pid);
    let plan = plan_capture(scope, display_bounds, &live_windows, &masks)?;
    let frame = cap.grab(&plan, timestamp_s)?;
    let (elements, password_visible) = ax.read_tree(
        scope,
        frame.region,
        [frame.width, frame.height],
        exclude_pid,
    )?;

    // Withhold screenshot pixels if a password control is visible!
    let final_frame = if password_visible { None } else { Some(frame) };

    Ok(Observation {
        frame: final_frame,
        elements,
        cursor_global: probe::cursor_pos(),
        held: inp.held_names(),
        minimized: false,
        password_visible,
        target_title: target_label.to_string(),
    })
}

fn do_grab_only(
    cap: &mut WinCapture,
    scope: CaptureScope,
    _exclude_pid: u32,
    companion_pid: Option<u32>,
    timestamp_s: f64,
) -> Result<Option<Frame>, String> {
    let live_windows = probe::windows();
    let display_bounds = match scope {
        CaptureScope::FullScreen { display_id } => match cap.display_bounds(display_id) {
            Some(b) => b,
            None => return Ok(None),
        },
        CaptureScope::Private { .. } => [0.0, 0.0, 1920.0, 1080.0],
    };
    let masks = mask_rects_for_scope(scope, &live_windows, companion_pid);
    let Ok(plan) = plan_capture(scope, display_bounds, &live_windows, &masks) else {
        return Ok(None);
    };
    cap.grab(&plan, timestamp_s).map(Some)
}

#[async_trait]
impl ComputerBackend for WindowsBackend {
    fn mode(&self) -> Mode {
        self.mode
    }

    fn target_name(&self) -> String {
        self.target_name.clone()
    }

    fn is_private(&self) -> bool {
        matches!(self.scope, CaptureScope::Private { .. })
    }

    async fn observe(&self, timestamp_s: f64) -> Result<Observation, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::Observe { timestamp_s, reply })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn grab_frame_only(&self, timestamp_s: f64) -> Result<Option<Frame>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::GrabFrameOnly { timestamp_s, reply })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn crop_latest_jpeg(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::CropLatest { x, y, w, h, reply })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn post_events(&self, events: &[PlannedEvent]) -> Result<&'static str, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::PostEvents {
                events: events.to_vec(),
                reply,
            })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn act_element(
        &self,
        element: &AxElement,
        action: &AxAction,
    ) -> Result<&'static str, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::ActElement {
                element: element.clone(),
                action: action.clone(),
                reply,
            })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn open_target(&self, target: &str) -> Result<String, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::OpenTarget {
                target: target.to_string(),
                reply,
            })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn set_window_state(&self, maximize: bool) -> Result<String, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::SetWindowState { maximize, reply })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    async fn show_overlay(&self, overlay: GuideOverlay) -> Result<(), String> {
        if let Some(cb) = &self.overlay_cb {
            cb(overlay);
        }
        Ok(())
    }

    async fn let_go(&self) -> Result<Vec<String>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerReq::LetGo { reply })
            .map_err(|_| "Computer backend disconnected")?;
        rx.await.map_err(|_| "Computer backend disconnected")?
    }

    fn kill_triggered(&self) -> bool {
        hooks::kill_triggered()
    }

    fn user_input_count(&self) -> u64 {
        hooks::user_input_count()
    }

    fn user_idle_secs(&self) -> f64 {
        hooks::user_idle_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reads_live_process_start_time_and_monitors() {
        let me = std::process::id();
        let st = probe::start_time(me).expect("own start time");
        assert!(st > 0);
        assert_eq!(probe::start_time(me), Some(st));
        assert!(probe::app_name(me).len() > 0);
        assert!(!probe::monitors().is_empty());
    }

    #[test]
    fn frame_thumbnail_detects_visible_change() {
        let a = frame::Bgra::black(128, 72);
        let mut b = frame::Bgra::black(128, 72);
        for px in b.data.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 200;
            px[2] = 200;
        }
        let fa = Frame {
            jpeg: vec![],
            width: 128,
            height: 72,
            region: [0.0, 0.0, 128.0, 72.0],
            display_id: 1,
            owner: None,
            timestamp_s: 0.0,
            thumb: a.thumbnail(),
        };
        let fb = Frame {
            jpeg: vec![],
            width: 128,
            height: 72,
            region: [0.0, 0.0, 128.0, 72.0],
            display_id: 1,
            owner: None,
            timestamp_s: 0.1,
            thumb: b.thumbnail(),
        };
        assert_eq!(fa.thumb_mad(&fa), 0.0);
        assert!(fa.thumb_mad(&fb) > 100.0);
    }

    #[test]
    fn wic_jpeg_encoder_produces_valid_jpeg_header() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let enc = jpeg::Jpeg::new().expect("WIC factory");
        let img = frame::Bgra::black(64, 64);
        let bytes = enc.encode(&img).expect("JPEG encode");
        assert!(bytes.len() > 100);
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
    }

    #[tokio::test]
    async fn live_wgc_capture_uia_and_inspect_crop_work_on_primary_display() {
        let backend = WindowsBackend::start(
            Mode::Watch,
            CaptureScope::FullScreen { display_id: 1 },
            "Monitor 1".into(),
            None,
            None,
        )
        .expect("WindowsBackend start");

        let t0 = std::time::Instant::now();
        let obs = backend.observe(0.0).await.expect("first observe");
        let first_ms = t0.elapsed().as_millis();

        // Second observe reuses open WGC stream and should be fast.
        let t1 = std::time::Instant::now();
        let obs2 = backend.observe(0.1).await.expect("second observe");
        let second_ms = t1.elapsed().as_millis();

        assert!(!obs.minimized);
        if !obs.password_visible {
            let f = obs.frame.expect("captured frame");
            assert!(f.width > 0 && f.width <= frame::MAX_EDGE);
            assert!(f.height > 0 && f.height <= frame::MAX_EDGE);
            assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8]);
            assert_eq!(f.thumb.len(), (frame::THUMB_W * frame::THUMB_H) as usize);

            // Verify inspect zoom crop on latest frame
            let crop = backend
                .crop_latest_jpeg(10, 10, 160, 120)
                .await
                .expect("inspect crop");
            assert_eq!(&crop[..2], &[0xFF, 0xD8]);
        }
        assert!(obs2.frame.is_some() || obs2.password_visible);
        eprintln!(
            "WGC+UIA timing: first={}ms second={}ms elements={}",
            first_ms,
            second_ms,
            obs.elements.len()
        );
    }

    #[test]
    fn low_level_input_hooks_install_and_uninstall_cleanly() {
        let mon = hooks::InputMonitor::start().expect("InputMonitor start");
        assert!(!hooks::kill_triggered());
        drop(mon);
    }

    #[tokio::test]
    #[ignore = "live Windows benchmark: reads Discord (if open) strictly read-only without any input"]
    async fn live_discord_readonly_wgc_and_uia_benchmark() {
        let wins = probe::picker_windows(std::process::id());
        let Some(discord) = wins
            .into_iter()
            .find(|w| w.app.eq_ignore_ascii_case("Discord") && !w.minimized)
        else {
            eprintln!("Discord not open/visible; skipping Discord benchmark");
            return;
        };
        let target = discord.binding();
        let backend = WindowsBackend::start(
            Mode::Watch,
            CaptureScope::Private { target },
            discord.title.clone(),
            None,
            None,
        )
        .expect("WindowsBackend start for Discord");

        let t0 = std::time::Instant::now();
        let obs1 = backend.observe(0.0).await.expect("Discord observe #1");
        let ms1 = t0.elapsed().as_millis();

        let t1 = std::time::Instant::now();
        let obs2 = backend.observe(0.1).await.expect("Discord observe #2");
        let ms2 = t1.elapsed().as_millis();

        let frame = obs2.frame.expect("Discord WGC Private frame");
        let table = zest_core::computer::build_element_table(
            &obs2.elements,
            frame.width,
            frame.height,
            zest_core::computer::CoordSpace::Norm1000,
        );
        eprintln!(
            "Discord Private WGC+UIA: first={}ms second={}ms frame={}x{} jpeg={}KB raw_nodes={} table_elements={} truncated={}",
            ms1,
            ms2,
            frame.width,
            frame.height,
            frame.jpeg.len() / 1024,
            obs2.elements.len(),
            table.elements.len(),
            table.truncated
        );
        assert!(obs1.frame.is_some());
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
        assert!(
            !obs2.elements.is_empty(),
            "Discord single-RPC UIA should return nodes"
        );
    }

    #[tokio::test]
    #[ignore = "live Windows E2E test: spawns an isolated WinForms test window and exercises maximize, password guard, UIA, SendInput drag/right-click/type, and EVENT_TAG hooks"]
    async fn live_winforms_e2e_maximize_password_uia_drive_drag_and_hooks() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        use zest_core::computer::{
            AxAction, CoordSpace, MouseButton, PlannedEvent, build_element_table,
        };

        let log_path =
            std::env::temp_dir().join(format!("zest-freefall-e2e-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log_path);
        let title = format!("ZestFreefallE2E_{}", std::process::id());

        let ps = format!(
            r#"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$log = '{log}'
function Log($m) {{ [IO.File]::AppendAllText($log, "$m`n") }}
$f = New-Object Windows.Forms.Form
$f.Text = '{title}'
$f.Width = 700; $f.Height = 520
$f.StartPosition = 'CenterScreen'
$f.WindowState = 'Minimized'

$btn = New-Object Windows.Forms.Button
$btn.Text = 'RunAction'
$btn.Location = New-Object Drawing.Point(20, 20)
$btn.Size = New-Object Drawing.Size(120, 36)
$btn.Add_Click({{ Log 'BTN_CLICKED' }})

$txt = New-Object Windows.Forms.TextBox
$txt.Name = 'NoteBox'
$txt.AccessibleName = 'NoteBox'
$txt.Location = New-Object Drawing.Point(160, 24)
$txt.Size = New-Object Drawing.Size(220, 28)
$txt.Add_TextChanged({{ Log ("TXT:" + $txt.Text) }})

$pw = New-Object Windows.Forms.TextBox
$pw.Name = 'SecretBox'
$pw.AccessibleName = 'SecretBox'
$pw.UseSystemPasswordChar = $true
$pw.Text = 'supersecret'
$pw.Location = New-Object Drawing.Point(400, 24)
$pw.Size = New-Object Drawing.Size(160, 28)

$hidePw = New-Object Windows.Forms.Button
$hidePw.Text = 'HideSecret'
$hidePw.Location = New-Object Drawing.Point(570, 20)
$hidePw.Size = New-Object Drawing.Size(100, 36)
$hidePw.Add_Click({{ $pw.Visible = $false; Log 'PW_HIDDEN' }})

$canvas = New-Object Windows.Forms.Panel
$canvas.BackColor = [Drawing.Color]::FromArgb(40, 44, 52)
$canvas.Location = New-Object Drawing.Point(20, 80)
$canvas.Size = New-Object Drawing.Size(640, 360)
$script:dragging = $false
$script:moves = 0
$canvas.Add_MouseDown({{
    param($s, $e)
    if ($e.Button -eq [Windows.Forms.MouseButtons]::Right) {{
        Log ("RCLICK:" + $e.X + "," + $e.Y)
    }} elseif ($e.Button -eq [Windows.Forms.MouseButtons]::Left) {{
        $script:dragging = $true
        $script:moves = 0
        Log ("DRAG_START:" + $e.X + "," + $e.Y)
    }}
}})
$canvas.Add_MouseMove({{
    param($s, $e)
    if ($script:dragging -and $e.Button -eq [Windows.Forms.MouseButtons]::Left) {{
        $script:moves++
    }}
}})
$canvas.Add_MouseUp({{
    param($s, $e)
    if ($script:dragging -and $e.Button -eq [Windows.Forms.MouseButtons]::Left) {{
        $script:dragging = $false
        Log ("DRAG_END:" + $e.X + "," + $e.Y + ":moves=" + $script:moves)
    }}
}})

$f.Controls.AddRange(@($btn, $txt, $pw, $hidePw, $canvas))
$f.Add_Shown({{ Log 'READY' }})
[Windows.Forms.Application]::Run($f)
"#,
            log = log_path.to_string_lossy().replace('\'', "''"),
            title = title
        );

        let mut child = Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-STA", "-Command", &ps])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn WinForms test window");

        // Wait up to 8s for the minimized window to appear in native probe::windows()
        let mut target_win = None;
        for _ in 0..80 {
            if let Some(w) = probe::windows().into_iter().find(|w| w.title == title) {
                target_win = Some(w);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let win = target_win.expect("WinForms test window appeared");
        assert!(win.minimized, "Window should start minimized");

        let backend = WindowsBackend::start(
            Mode::Drive,
            CaptureScope::Private {
                target: win.binding(),
            },
            win.title.clone(),
            None,
            None,
        )
        .expect("WindowsBackend start");

        // 1. Observe minimized -> minimized=true, frame=None
        let obs_min = backend.observe(0.0).await.expect("observe minimized");
        assert!(obs_min.minimized);
        assert!(obs_min.frame.is_none());

        // 2. Restore / maximize minimized window via native Drive command!
        backend
            .set_window_state(false)
            .await
            .expect("restore window");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // 3. Observe while password box is visible -> password_visible=true, screenshot withheld, password omitted from elements!
        let obs_pw = backend.observe(0.2).await.expect("observe with password");
        assert!(!obs_pw.minimized);
        assert!(
            obs_pw.password_visible,
            "Password field must be detected and withhold screenshot"
        );
        assert!(
            obs_pw.frame.is_none(),
            "Screenshot must be withheld while password visible"
        );
        assert!(
            !obs_pw
                .elements
                .iter()
                .any(|n| n.name == "SecretBox" || n.value.contains("supersecret")),
            "Password field and value must never enter elements"
        );

        // 4. Click HideSecret button via cached UIA InvokePattern!
        let table_pw = build_element_table(&obs_pw.elements, 700, 520, CoordSpace::Pixels);
        let hide_el = table_pw
            .elements
            .iter()
            .find(|e| e.node.name == "HideSecret")
            .expect("HideSecret button in cached UIA table");
        let via = backend
            .act_element(hide_el, &AxAction::Press)
            .await
            .expect("UIA press HideSecret");
        assert_eq!(via, "ax-press");
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;

        // 5. Observe again -> password gone, WGC Private JPEG succeeds!
        let obs = backend
            .observe(0.5)
            .await
            .expect("observe without password");
        assert!(!obs.password_visible);
        let frame = obs.frame.expect("WGC Private frame captured");
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
        let table = build_element_table(
            &obs.elements,
            frame.width,
            frame.height,
            CoordSpace::Norm1000,
        );

        // 6. UIA press RunAction + UIA insert text into NoteBox
        let run_el = table
            .elements
            .iter()
            .find(|e| e.node.name == "RunAction")
            .expect("RunAction button");
        backend
            .act_element(run_el, &AxAction::Press)
            .await
            .expect("UIA press RunAction");

        let note_el = table
            .elements
            .iter()
            .find(|e| e.node.name == "NoteBox")
            .expect("NoteBox field");
        backend
            .act_element(note_el, &AxAction::Insert("UIA_OK".into()))
            .await
            .expect("UIA SetValue NoteBox");

        // 7. Drive SendInput: right-click + smooth drag on the canvas + verify EVENT_TAG didn't bump user_input_count!
        let mapping = frame.mapping();
        let (rx, ry) = mapping.to_global(frame.width as f64 * 0.35, frame.height as f64 * 0.55);
        let (dx1, dy1) = mapping.to_global(frame.width as f64 * 0.25, frame.height as f64 * 0.65);
        let (dx2, dy2) = mapping.to_global(frame.width as f64 * 0.70, frame.height as f64 * 0.72);

        let user_before = backend.user_input_count();
        backend
            .post_events(&[
                PlannedEvent::Move { x: rx, y: ry },
                PlannedEvent::Pause { ms: 20 },
                PlannedEvent::MouseDown {
                    x: Some(rx),
                    y: Some(ry),
                    button: MouseButton::Right,
                },
                PlannedEvent::Pause { ms: 20 },
                PlannedEvent::MouseUp {
                    x: Some(rx),
                    y: Some(ry),
                    button: MouseButton::Right,
                },
                PlannedEvent::Pause { ms: 40 },
                PlannedEvent::Drag {
                    x1: dx1,
                    y1: dy1,
                    x2: dx2,
                    y2: dy2,
                    button: MouseButton::Left,
                },
            ])
            .await
            .expect("Drive right-click + drag");
        let user_after = backend.user_input_count();
        assert_eq!(
            user_before, user_after,
            "EVENT_TAG must prevent low-level hooks from counting Zest's own SendInput as user takeover!"
        );

        // 8. Drive SendInput paced UTF-16 typing into NoteBox
        backend
            .act_element(note_el, &AxAction::Focus)
            .await
            .expect("focus NoteBox");
        backend
            .post_events(&[PlannedEvent::TypeText {
                text: " + Freefall".into(),
            }])
            .await
            .expect("Drive paced typing");
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        let _ = backend.let_go().await;
        let _ = child.kill();
        let _ = child.wait();

        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        let _ = std::fs::remove_file(&log_path);
        eprintln!("WinForms E2E event log:\n{log}");

        assert!(
            log.contains("PW_HIDDEN"),
            "HideSecret UIA press failed:\n{log}"
        );
        assert!(
            log.contains("BTN_CLICKED"),
            "RunAction UIA press failed:\n{log}"
        );
        assert!(
            log.contains("TXT:UIA_OK"),
            "NoteBox UIA SetValue failed:\n{log}"
        );
        assert!(log.contains("RCLICK:"), "Drive right-click failed:\n{log}");
        assert!(
            log.contains("DRAG_START:"),
            "Drive drag start failed:\n{log}"
        );
        assert!(log.contains("DRAG_END:"), "Drive drag end failed:\n{log}");
        // Verify smooth multi-step moves arrived during drag!
        let drag_moves: usize = log
            .lines()
            .find_map(|l| l.split("moves=").nth(1)?.trim().parse().ok())
            .unwrap_or(0);
        assert!(
            drag_moves >= 5,
            "Expected >= 5 drag move steps, got {drag_moves}:\n{log}"
        );
        assert!(
            log.contains("UIA_OK + Freefall") || log.contains(" + Freefall"),
            "Drive paced UTF-16 typing failed:\n{log}"
        );
        let _ = Write::flush(&mut std::io::stderr());
    }
}
