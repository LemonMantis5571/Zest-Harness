//! Per-chat private pipes to system webviews. No web page has a host IPC handler.
use async_trait::async_trait;
use serde_json::Value;
use crate::browser_pane::{Go, Page, PageNote, go_line, place_line};
use std::{
    io,
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::{Mutex, mpsc, watch},
};
use zest_core::{BrowserAction, BrowserAdapter, BrowserRequest, html::HtmlDocument};

pub const BROWSER: &str = "--zest-browser-window";
pub const ARTIFACT: &str = "--zest-artifact-window";
/// The document window drawing a diagram or math with the bundled libraries.
pub const RENDER: &str = "--zest-render-window";
const MAX_REPLY: u64 = 2 * 1024 * 1024;
/// A page note is far shorter; a longer line ends the reading.
const MAX_NOTE: u64 = 64 * 1024;
pub type Reply = Result<Value, String>;

/// Lines for the window's stdin, written in order by one task, so a
/// placement can go out while an action waits for its reply.
type Writer = mpsc::UnboundedSender<Vec<u8>>;

struct Session {
    child: Child,
    input: Writer,
    output: BufReader<ChildStdout>,
    _profile: tempfile::TempDir,
}

impl Session {
    /// `embedded`: the window waits, hidden, to be placed in Zest's window.
    fn launch(mode: &str, embedded: bool) -> io::Result<Self> {
        let profile = tempfile::tempdir()?;
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(mode).current_dir(profile.path()).env_clear();
        // The GUI needs the user's display and packaged libraries, not provider tokens.
        for name in [
            "SYSTEMROOT",
            "WINDIR",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "TZ",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "XAUTHORITY",
            "DBUS_SESSION_BUS_ADDRESS",
            "APPDIR",
            "LD_LIBRARY_PATH",
            "GDK_PIXBUF_MODULE_FILE",
            "GSETTINGS_SCHEMA_DIR",
            "XDG_DATA_DIRS",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        #[cfg(unix)]
        cmd.env("PATH", "/usr/bin:/bin");
        for name in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
        ] {
            cmd.env(name, profile.path());
        }
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        if embedded {
            cmd.env(crate::browser_pane::EMBED_ENV, "1");
        }
        // Only the browser says anything on stderr that Zest reads.
        let notes = if mode == BROWSER { Stdio::piped() } else { Stdio::null() };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(notes)
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped input");
        let (input, mut lines) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(&line).await.is_err() {
                    break;
                }
            }
        });
        let output = BufReader::new(child.stdout.take().expect("piped output"));
        Ok(Self {
            child,
            input,
            output,
            _profile: profile,
        })
    }
    async fn send(&mut self, value: &impl serde::Serialize) -> Result<(), String> {
        let mut line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.input
            .send(line)
            .map_err(|_| "Web window closed".to_string())
    }
    async fn reply(&mut self) -> Reply {
        let mut line = Vec::new();
        (&mut self.output)
            .take(MAX_REPLY + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if line.is_empty() {
            return Err("Web window closed".into());
        }
        if line.len() as u64 > MAX_REPLY {
            return Err("Web window response exceeded its size limit".into());
        }
        serde_json::from_slice::<Reply>(&line)
            .map_err(|_| "Invalid web window response".to_string())?
    }
}

/// Bumped when any browser's page changes, so the panel showing it redraws.
static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

/// Changes when a browser's page or window does.
pub fn page_changes() -> watch::Receiver<u64> {
    CHANGES.subscribe()
}

fn changed() {
    CHANGES.send_modify(|n| *n = n.wrapping_add(1));
}

/// A chat's browser: its window process, and where its window goes in Zest's.
#[derive(Default)]
pub struct Browser {
    session: Mutex<Option<Session>>,
    pane: Arc<std::sync::Mutex<Pane>>,
}

#[derive(Default)]
struct Pane {
    place: Option<crate::browser_pane::Place>,
    writer: Option<Writer>,
    /// The page, while a window is open.
    page: Option<Page>,
    /// Why the last window could not start.
    error: Option<String>,
    /// Counts windows, so an old one closing leaves a newer one be.
    window: u64,
}

impl Browser {
    /// Shows the browser's window at `place` inside Zest's window, or hides it.
    /// Called every frame the Browser panel draws; only a change is sent. With
    /// no window open yet, the place is kept for the next one.
    pub fn place(&self, place: Option<crate::browser_pane::Place>) {
        let Ok(mut pane) = self.pane.lock() else { return };
        if pane.place == place {
            return;
        }
        pane.place = place;
        if let Some(writer) = &pane.writer
            && writer.send(place_line(place)).is_err()
        {
            pane.writer = None;
        }
    }

    /// The page the window shows, or `None` with no window open.
    pub fn page(&self) -> Option<Page> {
        self.pane.lock().ok()?.page.clone()
    }

    /// Why the browser could not start, until one does.
    pub fn error(&self) -> Option<String> {
        self.pane.lock().ok()?.error.clone()
    }

    /// Takes `go` in the open window. False with no window to take it.
    pub fn go(&self, go: &Go) -> bool {
        let Ok(pane) = self.pane.lock() else { return false };
        pane.page.is_some() && pane.writer.as_ref().is_some_and(|writer| writer.send(go_line(go)).is_ok())
    }

    /// Opens `url` for the person, starting the window if none is open.
    /// Nothing waits on the page, so a slow one never times the window out.
    pub fn open(self: &Arc<Self>, url: String) {
        let go = Go::Open(url);
        if self.go(&go) {
            return;
        }
        let browser = self.clone();
        crate::native::executor().spawn(async move {
            let mut slot = browser.session.lock().await;
            if let Err(e) = browser.start_if_needed(&mut slot) {
                if let Ok(mut pane) = browser.pane.lock() {
                    pane.error = Some(e);
                }
                changed();
                return;
            }
            browser.go(&go);
        });
    }

    /// Keeps a live window in `slot`, starting one if it has none.
    fn start_if_needed(&self, slot: &mut Option<Session>) -> Result<(), String> {
        if let Some(existing) = slot.as_mut()
            && existing.child.try_wait().map_err(|e| e.to_string())?.is_some()
        {
            *slot = None;
        }
        if slot.is_none() {
            let mut session = Session::launch(BROWSER, crate::browser_pane::EMBEDS).map_err(|e| e.to_string())?;
            let notes = session.child.stderr.take();
            self.attach(session.input.clone(), notes);
            *slot = Some(session);
        }
        Ok(())
    }

    /// A new window process starts where the panel is, if it is showing, and
    /// its notes keep the page current until it closes.
    fn attach(&self, writer: Writer, notes: Option<ChildStderr>) {
        let Ok(mut pane) = self.pane.lock() else { return };
        if pane.place.is_some() {
            let _ = writer.send(place_line(pane.place));
        }
        pane.writer = Some(writer);
        pane.page = Some(Page::default());
        pane.error = None;
        pane.window += 1;
        let window = pane.window;
        drop(pane);
        changed();
        let Some(notes) = notes else { return };
        let pane = self.pane.clone();
        tokio::spawn(async move {
            let mut notes = BufReader::new(notes);
            loop {
                let mut line = Vec::new();
                match (&mut notes).take(MAX_NOTE).read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.last() != Some(&b'\n') => break,
                    Ok(_) => {}
                }
                let Some(note) = PageNote::read(&String::from_utf8_lossy(&line)) else { continue };
                if let Ok(mut pane) = pane.lock()
                    && pane.window == window
                    && let Some(page) = pane.page.as_mut()
                {
                    page.apply(note);
                }
                changed();
            }
            if let Ok(mut pane) = pane.lock()
                && pane.window == window
            {
                pane.writer = None;
                pane.page = None;
            }
            changed();
        });
    }
}

#[async_trait]
impl BrowserAdapter for Browser {
    async fn execute(&self, request: BrowserRequest) -> Reply {
        let mut slot = self.session.lock().await;
        if request.action == BrowserAction::Open {
            self.start_if_needed(&mut slot)?;
        } else if let Some(existing) = slot.as_mut()
            && existing.child.try_wait().map_err(|e| e.to_string())?.is_some()
        {
            *slot = None;
        }
        let Some(mut session) = slot.take() else {
            return Err("No browser page is open. Open a URL first.".into());
        };
        // Cancellation drops the in-flight window. A later call cannot consume its stale reply.
        let result = tokio::time::timeout(Duration::from_millis(request.timeout_ms()), async {
            loop {
                session.send(&request).await?;
                let value = session.reply().await?;
                if request.action != BrowserAction::Wait
                    || value[if request.locator.is_some() {
                        "found"
                    } else {
                        "ready"
                    }] == true
                {
                    return Ok(value);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| "Browser action timed out".to_string())?;
        // Only retain a synchronized stream after a complete exchange.
        if result.is_ok() {
            *slot = Some(session);
        }
        result
    }
}

pub async fn show_artifact(document: &HtmlDocument) -> Result<(), String> {
    show(ARTIFACT, document).await
}

pub async fn show_visual(visual: &crate::visual::Visual) -> Result<(), String> {
    show(RENDER, visual).await
}

async fn show(mode: &str, request: &impl serde::Serialize) -> Result<(), String> {
    let mut session = Session::launch(mode, false).map_err(|e| e.to_string())?;
    session.send(request).await?;
    tokio::time::timeout(Duration::from_secs(20), session.reply())
        .await
        .map_err(|_| "The interactive document took too long to open".to_owned())??;
    // The child closes on parent EOF or when the viewer window closes.
    session.child.wait().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod pane_tests {
    use super::*;
    use crate::browser_pane::{Place, place_line};

    #[test]
    fn the_window_gets_only_changes_and_a_new_one_starts_where_the_panel_is() {
        let browser = Browser::default();
        let at = |x| Some(Place { host: 7, x, y: 0, width: 100, height: 100 });
        browser.place(at(1));
        let (first, mut sent) = mpsc::unbounded_channel();
        browser.attach(first, None);
        assert_eq!(sent.try_recv().unwrap(), place_line(at(1)));
        browser.place(at(1));
        browser.place(at(2));
        browser.place(None);
        browser.place(None);
        let lines: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(lines, [place_line(at(2)), place_line(None)]);

        // Hidden when its window starts: nothing to send until the panel shows.
        let (second, mut sent) = mpsc::unbounded_channel();
        browser.attach(second, None);
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn steps_go_to_an_open_window_and_wait_for_none() {
        let browser = Browser::default();
        assert!(!browser.go(&Go::Back), "no window, nothing takes it");
        assert_eq!(browser.page(), None);
        let (writer, mut sent) = mpsc::unbounded_channel();
        browser.attach(writer, None);
        assert_eq!(browser.page(), Some(Page::default()));
        assert!(browser.go(&Go::Reload));
        assert_eq!(sent.try_recv().unwrap(), go_line(&Go::Reload));
        drop(sent);
        assert!(!browser.go(&Go::Back), "the window closed");
    }
}
