//! Windows Computer-Use controller: owns the native Freefall backend
//! (`computer_win::WindowsBackend`) plus the lightweight WPF companion UI
//! (picker, compact bar, voice input, TTS, and Guide visual overlay).
//!
//! All capture (WGC + WIC JPEG), accessibility (cached single-RPC UIA),
//! input (`SendInput` / `PostMessageW`), and low-level hooks run natively in Rust.

use crate::computer_win::{WindowsBackend, probe};
use crate::{Root, native, native_view::ChatChanged};
use gpui::Context;
use serde_json::{Value, json};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
};
use zest_core::computer::{CaptureScope, GuideOverlay, Mode, TargetBinding};
use zest_core::tools::computer::ComputerSession;

const HOST: &str = include_str!("computer.cs");
const BOOT: &str = r#"$ErrorActionPreference='Stop'
[Console]::InputEncoding=[Console]::OutputEncoding=New-Object Text.UTF8Encoding($false)
$source=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::ReadLine()))
$wpf="$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\WPF"
Add-Type -TypeDefinition $source -ReferencedAssemblies System,System.Core,System.Drawing,System.Windows.Forms,System.Web.Extensions,System.Xaml,System.Xml,"$wpf\PresentationCore.dll","$wpf\PresentationFramework.dll","$wpf\WindowsBase.dll","$wpf\System.Speech.dll"
try { [ZestComputer]::Run() } catch { [Console]::Error.WriteLine($_.Exception.GetBaseException().StackTrace); exit 1 }"#;

struct Connection {
    session: Arc<ComputerSession>,
    grant: Option<Arc<str>>,
    label: String,
    tx: mpsc::UnboundedSender<Value>,
}

#[derive(Default)]
pub struct Controller {
    session: Mutex<Option<Connection>>,
    ui_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    job: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Controller {
    pub fn current(
        &self,
        label: &str,
    ) -> Option<(Arc<ComputerSession>, Option<std::sync::Weak<str>>)> {
        self.session
            .lock()
            .ok()?
            .as_ref()
            .filter(|s| s.label == label && !s.tx.is_closed())
            .map(|s| (s.session.clone(), s.grant.as_ref().map(Arc::downgrade)))
    }

    pub fn active(&self) -> bool {
        self.job.lock().unwrap().is_some()
    }

    pub fn close(&self) {
        self.session.lock().unwrap().take();
        self.ui_tx.lock().unwrap().take();
        if let Some(job) = self.job.lock().unwrap().take() {
            job.abort();
        }
    }

    fn notify(&self, message: Value) {
        if let Some(tx) = self.ui_tx.lock().unwrap().as_ref() {
            let _ = tx.send(message);
        }
    }

    pub fn progress(&self, message: &str) {
        self.notify(json!({"progress": message}));
    }

    pub fn answer(&self, text: &str, first: bool) {
        self.notify(json!({"answer": text, "first": first}));
    }

    pub fn finish_answer(&self) {
        self.notify(json!({"finished": true}));
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.close();
    }
}

fn command() -> Command {
    let mut cmd = Command::new(
        std::path::Path::new(
            &std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()),
        )
        .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
    );
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-STA",
        "-Command",
        BOOT,
    ])
    .creation_flags(0x08000000)
    .kill_on_drop(true)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped());
    cmd
}

fn layout() -> String {
    let p = crate::theme::palette();
    let mut template = include_str!("computer.xaml").to_owned();
    for (name, color) in [
        ("foreground", p.foreground),
        ("subtle", p.secondary_foreground),
        ("muted", p.muted_foreground),
        ("border", p.border),
        ("canvas", p.canvas),
        ("secondary", p.secondary),
        ("accent", p.accent),
        ("card", p.card),
        ("popover", p.popover),
        ("primary", p.primary),
    ] {
        template = template.replace(&format!("#{name}"), &format!("#{color:06x}"));
    }
    template
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    pub auto_send: bool,
    pub read_aloud: bool,
    pub whisper: bool,
    pub shortcut: usize,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            auto_send: true,
            read_aloud: false,
            shortcut: 0,
            whisper: dirs::data_local_dir()
                .is_some_and(|dir| dir.join("Zest/voice/zest_voice.py").is_file()),
        }
    }
}

static PREFS: std::sync::OnceLock<Mutex<Preferences>> = std::sync::OnceLock::new();
impl Preferences {
    fn file() -> std::io::Result<std::path::PathBuf> {
        dirs::data_local_dir()
            .map(|d| d.join("Zest/computer.json"))
            .ok_or_else(|| std::io::Error::other("Missing local settings folder"))
    }
    pub fn get() -> Self {
        *PREFS
            .get_or_init(|| {
                Mutex::new(
                    Self::file()
                        .ok()
                        .and_then(|path| std::fs::read(path).ok())
                        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                        .unwrap_or_default(),
                )
            })
            .lock()
            .unwrap()
    }
    pub fn save(self) -> std::io::Result<()> {
        let file = Self::file()?;
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(file, serde_json::to_vec(&self)?)?;
        *PREFS.get_or_init(|| Mutex::new(self)).lock().unwrap() = self;
        Ok(())
    }
}

/// Build the native target snapshot JSON sent to the companion picker.
fn build_targets_payload() -> Value {
    let my_pid = std::process::id();
    let windows: Vec<Value> = probe::picker_windows(my_pid)
        .into_iter()
        .map(|w| {
            json!({
                "scope": "window",
                "hwnd": w.hwnd,
                "pid": w.pid,
                "startTime": w.start_time.to_string(),
                "title": w.title,
                "app": w.app,
                "minimized": w.minimized,
            })
        })
        .collect();
    let monitors: Vec<Value> = probe::monitors()
        .into_iter()
        .map(|m| {
            json!({
                "scope": "monitor",
                "displayId": m.id,
                "title": m.name,
                "app": format!("Monitor {}", m.id),
                "minimized": false,
            })
        })
        .collect();
    json!({"targets": {"windows": windows, "monitors": monitors}})
}

async fn host(
    label: String,
    mut to_ui: mpsc::UnboundedReceiver<Value>,
    events: mpsc::UnboundedSender<Value>,
) -> Result<(), String> {
    use base64::Engine;
    let mut child = command().spawn().map_err(|e| e.to_string())?;
    let companion_pid = child.id();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let source = base64::engine::general_purpose::STANDARD.encode(HOST);
    input
        .write_all(
            format!(
                "{source}\n{}\n",
                json!({
                    "label": label,
                    "pid": std::process::id(),
                    "layout": layout(),
                    "prefs": Preferences::get(),
                    "noFocus": std::env::args_os().any(|a| a == "--no-focus"),
                })
            )
            .as_bytes(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut started = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline), if !started => {
                return Err("Computer UI timed out. Reconnect to retry.".into());
            }
            line = output.next_line() => {
                let Some(line) = line.map_err(|e| e.to_string())? else {
                    return if started {
                        Ok(())
                    } else {
                        Err("Could not start the Windows companion UI. Check Windows PowerShell and .NET Framework.".into())
                    };
                };
                let mut value: Value = serde_json::from_str(&line)
                    .map_err(|_| "Unexpected companion UI response")?;
                started = true;
                if let Some(pid) = companion_pid {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("_companionPid".into(), json!(pid));
                    }
                }
                if events.send(value).is_err() {
                    return Ok(());
                }
            }
            msg = to_ui.recv() => {
                let Some(value) = msg else { return Ok(()); };
                input.write_all(format!("{value}\n").as_bytes()).await.map_err(|e| e.to_string())?;
            }
        }
    }
}

fn pending_computer_id(front: Option<&crate::interaction::Request>) -> Option<&str> {
    match front {
        Some(crate::interaction::Request::Approval { computer_id, .. }) => computer_id.as_deref(),
        _ => None,
    }
}

impl Root {
    pub(crate) fn sync_computer_card(&self) {
        let Some(chat) = &self.native else { return };
        let message = match self.cards.front().map(|card| &card.request) {
            Some(crate::interaction::Request::Approval {
                computer_id: Some(id),
                preview,
                ..
            }) => json!({"approval": id, "previewText": preview.trim()}),
            Some(_) => json!({"approval": null, "attention": true}),
            None => json!({"approval": null}),
        };
        chat.computer.notify(message);
    }

    pub fn toggle_computer(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.native.as_ref() else {
            return;
        };
        let controller = chat.computer.clone();
        if controller.active() {
            controller.close();
            self.stop(cx);
            self.note = "Computer disconnected".into();
            cx.notify();
            return;
        }
        if self.turn_active {
            self.note = "Connect Computer between turns.".into();
            cx.notify();
            return;
        }
        let label = chat.session_label();
        let (tx, to_ui) = mpsc::unbounded_channel::<Value>();
        let (events, mut rx) = mpsc::unbounded_channel::<Value>();
        *controller.ui_tx.lock().unwrap() = Some(tx.clone());
        let name = label.clone();
        let job = native::executor().spawn(async move {
            let result = host(name, to_ui, events.clone()).await;
            let _ = events.send(json!({
                "closed": result.err().unwrap_or_else(|| "Computer disconnected".into())
            }));
        });
        let id = job.id();
        *controller.job.lock().unwrap() = Some(job);
        self.note = "Opening Computer…".into();
        cx.notify();
        let weak = Arc::downgrade(&controller);
        cx.spawn(async move |this, cx| {
            while let Some(v) = rx.recv().await {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                if controller.job.lock().unwrap().as_ref().map(|j| j.id()) != Some(id) {
                    break;
                }
                let updated = this.update(cx, |root, cx| {
                    if let Some(reason) = v["closed"].as_str() {
                        let connected = controller.session.lock().unwrap().is_some();
                        controller.close();
                        if connected {
                            root.stop(cx);
                        }
                        root.note = reason.into();
                    } else if v["ready"].as_bool() == Some(true)
                        || v["refresh"].as_bool() == Some(true)
                    {
                        let _ = tx.send(build_targets_payload());
                        if v["ready"].as_bool() == Some(true) {
                            root.note = "Select a window or monitor in Computer.".into();
                        }
                    } else if v["connect"].is_object() {
                        let c = &v["connect"];
                        let companion_pid = v["_companionPid"].as_u64().map(|p| p as u32);
                        let mode: Result<Mode, _> = serde_json::from_value(c["mode"].clone());
                        let live = c["live"].as_bool() == Some(true);
                        let app = c["app"].as_str().unwrap_or("Screen").to_string();
                        let scope_kind = c["scope"].as_str().unwrap_or("window");
                        let scope = if scope_kind == "monitor" {
                            let display_id = c["displayId"].as_u64().unwrap_or(1) as u32;
                            CaptureScope::FullScreen { display_id }
                        } else {
                            let hwnd = c["hwnd"].as_i64().unwrap_or(0) as isize;
                            let pid = c["pid"].as_u64().unwrap_or(0) as u32;
                            let start_time = c["startTime"]
                                .as_str()
                                .and_then(|s| s.parse::<u64>().ok())
                                .or_else(|| probe::start_time(pid))
                                .unwrap_or(0);
                            CaptureScope::Private {
                                target: TargetBinding {
                                    pid,
                                    start_time,
                                    hwnd,
                                },
                            }
                        };
                        match mode {
                            Ok(mode) => {
                                let ui_tx = tx.clone();
                                let overlay_cb = Arc::new(move |ov: GuideOverlay| {
                                    let _ = ui_tx.send(json!({"overlay": ov}));
                                });
                                match WindowsBackend::start(
                                    mode,
                                    scope,
                                    app.clone(),
                                    companion_pid,
                                    Some(overlay_cb),
                                ) {
                                    Ok(backend) => {
                                        let session =
                                            Arc::new(ComputerSession::new(Arc::new(backend), live));
                                        *controller.session.lock().unwrap() = Some(Connection {
                                            session,
                                            grant: live.then(|| Arc::<str>::from(app.as_str())),
                                            label: label.clone(),
                                            tx: tx.clone(),
                                        });
                                        let _ = tx.send(json!({"connected": true}));
                                        let access = if live { "Live" } else { "Ask each time" };
                                        root.note = format!(
                                            "{access} · {mode:?} · {app} · Freefall engine · Esc×2 to stop"
                                        );
                                    }
                                    Err(err) => {
                                        let _ = tx.send(json!({"connected": false, "error": err}));
                                        root.note = err;
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = tx.send(json!({"connected": false, "error": "Invalid mode"}));
                            }
                        }
                    } else if let (Some(decision_id), Some(allow)) =
                        (v["decision"].as_str(), v["allow"].as_bool())
                    {
                        use crate::interaction::Response;
                        let front = root.cards.front().map(|c| &c.request);
                        if pending_computer_id(front) == Some(decision_id) {
                            root.respond(
                                if allow {
                                    Response::Allow
                                } else {
                                    Response::Deny
                                },
                                cx,
                            );
                        }
                    } else if let Some(text) = v["prompt"].as_str() {
                        let composer = root.composer.read(cx);
                        let accepted = if root.turn_active
                            || !root.files.is_empty()
                            || !composer.images.is_empty()
                            || !composer.text.is_empty()
                            || root.native.as_ref().is_none_or(|c| c.session_label() != label)
                        {
                            root.note = "Computer request not sent. Finish the turn, clear the draft and check the model.".into();
                            false
                        } else if let Err(e) = root.start_computer_prompt(text) {
                            root.note = e;
                            false
                        } else {
                            cx.emit(ChatChanged);
                            true
                        };
                        let _ = tx.send(json!({"accepted": accepted}));
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    controller.close();
                    break;
                }
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use zest_core::computer::{
        AxAction, AxElement, ComputerBackend, Frame, Observation, PlannedEvent,
    };

    struct DummyBackend;
    #[async_trait]
    impl ComputerBackend for DummyBackend {
        fn mode(&self) -> Mode {
            Mode::Background
        }
        fn target_name(&self) -> String {
            "Test".into()
        }
        fn is_private(&self) -> bool {
            true
        }
        async fn observe(&self, _: f64) -> Result<Observation, String> {
            unimplemented!()
        }
        async fn grab_frame_only(&self, _: f64) -> Result<Option<Frame>, String> {
            Ok(None)
        }
        async fn crop_latest_jpeg(
            &self,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
        ) -> Result<Vec<u8>, String> {
            Ok(vec![])
        }
        async fn post_events(&self, _: &[PlannedEvent]) -> Result<&'static str, String> {
            Ok("ok")
        }
        async fn act_element(&self, _: &AxElement, _: &AxAction) -> Result<&'static str, String> {
            Ok("ok")
        }
        async fn open_target(&self, _: &str) -> Result<String, String> {
            Ok("ok".into())
        }
        async fn set_window_state(&self, _: bool) -> Result<String, String> {
            Ok("ok".into())
        }
        async fn show_overlay(&self, _: GuideOverlay) -> Result<(), String> {
            Ok(())
        }
        async fn let_go(&self) -> Result<Vec<String>, String> {
            Ok(vec![])
        }
    }

    #[test]
    fn disconnect_revokes_live_access_even_if_a_turn_keeps_the_session() {
        let controller = Controller::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        *controller.session.lock().unwrap() = Some(Connection {
            session: Arc::new(ComputerSession::new(Arc::new(DummyBackend), true)),
            grant: Some(Arc::from("Test")),
            label: "flash".into(),
            tx,
        });
        assert!(controller.current("other").is_none());
        let (session, grant) = controller.current("flash").unwrap();
        let grant = grant.unwrap();
        assert!(grant.upgrade().is_some());
        controller.close();
        assert!(grant.upgrade().is_none());
        assert_eq!(session.application(), "Test");
    }

    #[test]
    fn stale_click_cannot_answer_a_new_or_unrelated_card() {
        let card = |computer_id| crate::interaction::Request::Approval {
            computer_id,
            title: String::new(),
            preview: String::new(),
            allow_session: false,
        };
        let current = card(Some("second".into()));
        assert_eq!(pending_computer_id(Some(&current)), Some("second"));
        assert_ne!(pending_computer_id(Some(&current)), Some("first"));
        assert_eq!(pending_computer_id(Some(&card(None))), None);
        assert_eq!(pending_computer_id(None), None);
    }

    #[tokio::test]
    async fn helper_compiles_and_stops_without_opening_a_window() {
        check_helper(false).await;
    }

    #[tokio::test]
    #[ignore = "requires a local Whisper installation and an English Windows synthesis voice"]
    async fn local_voice_transcribes_generated_speech() {
        check_helper(true).await;
    }

    async fn check_helper(voice: bool) {
        use base64::Engine;
        let mut init = json!({"test": true, "layout": layout()});
        if voice {
            init["voiceTest"] = json!(true);
        }
        let mut process = command().stderr(Stdio::piped()).spawn().unwrap();
        let source = base64::engine::general_purpose::STANDARD.encode(HOST);
        process
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{source}\n{init}\n").as_bytes())
            .await
            .unwrap();
        let result = process.wait_with_output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("passed"));
    }
}
