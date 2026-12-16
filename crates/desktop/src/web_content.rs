//! Per-chat private pipes to system webviews. No web page has a host IPC handler.
use async_trait::async_trait;
use serde_json::Value;
use std::{io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::{Mutex, mpsc},
};
use zest_core::{BrowserAction, BrowserAdapter, BrowserRequest, html::HtmlDocument};

pub const BROWSER: &str = "--zest-browser-window";
pub const ARTIFACT: &str = "--zest-artifact-window";
/// The document window drawing a diagram or math with the bundled libraries.
pub const RENDER: &str = "--zest-render-window";
const MAX_REPLY: u64 = 2 * 1024 * 1024;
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
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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

/// A chat's browser: its window process, and where its window goes in Zest's.
#[derive(Default)]
pub struct Browser {
    session: Mutex<Option<Session>>,
    pane: std::sync::Mutex<Pane>,
}

#[derive(Default)]
struct Pane {
    place: Option<crate::browser_pane::Place>,
    writer: Option<Writer>,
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
        if let Some(writer) = &pane.writer {
            if writer.send(crate::browser_pane::place_line(place)).is_err() {
                pane.writer = None;
            }
        }
    }

    /// A new window process starts where the panel is, if it is showing.
    fn attach(&self, writer: Writer) {
        if let Ok(mut pane) = self.pane.lock() {
            if pane.place.is_some() {
                let _ = writer.send(crate::browser_pane::place_line(pane.place));
            }
            pane.writer = Some(writer);
        }
    }
}

#[async_trait]
impl BrowserAdapter for Browser {
    async fn execute(&self, request: BrowserRequest) -> Reply {
        let mut slot = self.session.lock().await;
        if let Some(existing) = slot.as_mut() {
            if existing
                .child
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_some()
            {
                *slot = None;
            }
        }
        let mut session = match slot.take() {
            Some(existing) => existing,
            _ if request.action == BrowserAction::Open => {
                let session = Session::launch(BROWSER, crate::browser_pane::EMBEDS)
                    .map_err(|e| e.to_string())?;
                self.attach(session.input.clone());
                session
            }
            _ => return Err("No browser page is open. Open a URL first.".into()),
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
        browser.attach(first);
        assert_eq!(sent.try_recv().unwrap(), place_line(at(1)));
        browser.place(at(1));
        browser.place(at(2));
        browser.place(None);
        browser.place(None);
        let lines: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(lines, [place_line(at(2)), place_line(None)]);

        // Hidden when its window starts: nothing to send until the panel shows.
        let (second, mut sent) = mpsc::unbounded_channel();
        browser.attach(second);
        assert!(sent.try_recv().is_err());
    }
}
