//! The Zest Browser beside the chat. The browser stays its own process
//! (`web_window.rs`). On Windows its window becomes a child of the Zest window,
//! placed over the Workbench's Browser panel, so it reads as a pane and not as
//! a second window. Elsewhere it keeps a window of its own.
use serde::{Deserialize, Serialize};

/// Set on a browser process that should wait, hidden, to be placed in a pane.
pub const EMBED_ENV: &str = "ZEST_BROWSER_EMBED";

/// Whether this platform shows the browser inside Zest's window.
pub const EMBEDS: bool = cfg!(windows);

/// Where the browser's window goes: inside the window `host`, at physical
/// pixels from the top left of its client area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub host: isize,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Place {
    /// The pane at `origin` and `size`, in the logical pixels GPUI lays out in,
    /// on a display at `scale`. `None` when nothing of it would show.
    pub fn new(host: isize, origin: (f32, f32), size: (f32, f32), scale: f32) -> Option<Self> {
        let x = (origin.0 * scale).round();
        let y = (origin.1 * scale).round();
        let right = ((origin.0 + size.0) * scale).round();
        let bottom = ((origin.1 + size.1) * scale).round();
        let (width, height) = (right - x, bottom - y);
        (width >= 1. && height >= 1.).then_some(Self {
            host,
            x: x as i32,
            y: y as i32,
            width: width as u32,
            height: height as u32,
        })
    }
}

/// The line that moves the browser's window to `place`, or hides it.
pub fn place_line(place: Option<Place>) -> Vec<u8> {
    let mut line = serde_json::to_vec(&serde_json::json!({ "place": place }))
        .expect("a placement always serializes");
    line.push(b'\n');
    line
}

/// A step the person takes in the browser, from the toolbar, the address
/// field or a chat link. No reply comes back: the page says where it went in a
/// [`PageNote`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Go {
    Back,
    Forward,
    Reload,
    Open(String),
}

/// The line that takes the step `go`.
pub fn go_line(go: &Go) -> Vec<u8> {
    let mut line = serde_json::to_vec(&serde_json::json!({ "go": go }))
        .expect("a step always serializes");
    line.push(b'\n');
    line
}

/// The most of a page's title and address a note carries; the page sets both.
const NOTE_TITLE: usize = 300;
const NOTE_URL: usize = 4096;

/// What the browser's page says on its own, one line on stderr each: where it
/// is, its title, and whether it is loading. A note holds only what changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageNote {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loading: Option<bool>,
}

impl PageNote {
    pub fn line(mut self) -> String {
        self.url = self.url.map(|url| url.chars().take(NOTE_URL).collect());
        self.title = self.title.map(|title| title.chars().take(NOTE_TITLE).collect());
        format!("{}\n", serde_json::json!({ "page": self }))
    }

    /// The note on one line of the browser's stderr. Anything else the
    /// webview writes there is not one.
    pub fn read(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        serde_json::from_value(value.get("page")?.clone()).ok()
    }
}

/// The page the browser shows, as its notes have told it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub loading: bool,
}

impl Page {
    pub fn apply(&mut self, note: PageNote) {
        if let Some(url) = note.url {
            if url != self.url {
                self.title.clear();
            }
            self.url = url;
        }
        if let Some(title) = note.title {
            self.title = title;
        }
        if let Some(loading) = note.loading {
            self.loading = loading;
        }
    }
}

/// What the address field opens: an address as typed, with `https://` added
/// when it has no scheme (`http://` for this computer), or a search for
/// anything that is not an address.
pub fn address(typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return None;
    }
    let scheme = typed.starts_with("http://") || typed.starts_with("https://");
    let local = ["localhost", "127.", "[::1]"].iter().any(|host| typed.starts_with(host));
    let host_like = !typed.contains(char::is_whitespace) && (typed.contains('.') || local);
    let candidate = match (scheme, host_like) {
        (true, _) => typed.to_owned(),
        (false, true) => format!("{}://{typed}", if local { "http" } else { "https" }),
        (false, false) => String::new(),
    };
    if let Ok(url) = url::Url::parse(&candidate)
        && matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
    {
        return Some(url.into());
    }
    if scheme {
        return None;
    }
    let query: String = url::form_urlencoded::byte_serialize(typed.as_bytes()).collect();
    Some(format!("https://duckduckgo.com/?q={query}"))
}

/// The browser process's side: makes `window` a child of the placement's host
/// the first time, then moves it there and shows it; `None` hides it.
#[cfg(windows)]
pub fn apply(window: &tao::window::Window, place: Option<&Place>, parent: &mut Option<isize>) {
    use tao::platform::windows::WindowExtWindows;

    const GWL_STYLE: i32 = -16;
    const GWL_EXSTYLE: i32 = -20;
    const WS_CHILD: isize = 0x4000_0000;
    const WS_CLIPSIBLINGS: isize = 0x0400_0000;
    const WS_POPUP: isize = 0x8000_0000u32 as i32 as isize;
    const WS_OVERLAPPEDWINDOW: isize = 0x00CF_0000;
    const WS_EX_APPWINDOW: isize = 0x0004_0000;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SW_HIDE: i32 = 0;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
        fn SetParent(child: isize, parent: isize) -> isize;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn ShowWindow(hwnd: isize, command: i32) -> i32;
        fn GetFocus() -> isize;
        fn SetFocus(hwnd: isize) -> isize;
        fn IsChild(parent: isize, hwnd: isize) -> i32;
    }

    let hwnd = window.hwnd();
    // SAFETY: `hwnd` is this process's live window; `host` is a window handle,
    // and the calls fail harmlessly if it has gone.
    unsafe {
        let Some(place) = place else {
            // A hidden window cannot type: give Zest the keyboard first.
            let focus = GetFocus();
            if let Some(host) = *parent
                && (focus == hwnd || IsChild(hwnd, focus) != 0)
            {
                SetFocus(host);
            }
            ShowWindow(hwnd, SW_HIDE);
            return;
        };
        if *parent != Some(place.host) {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let style = (style & !(WS_POPUP | WS_OVERLAPPEDWINDOW)) | WS_CHILD | WS_CLIPSIBLINGS;
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !WS_EX_APPWINDOW);
            SetParent(hwnd, place.host);
            *parent = Some(place.host);
        }
        SetWindowPos(
            hwnd,
            0,
            place.x,
            place.y,
            place.width as i32,
            place.height as i32,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
    }
}

/// Gives Zest's window back the keyboard from the browser inside it. A click
/// on Zest's own controls leaves Windows' keyboard focus in the page, so
/// typing after using the page would still go there. Run outside any event
/// Zest is handling: taking focus makes Windows tell Zest's window at once.
pub fn take_keyboard(host: isize) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetFocus() -> isize;
            fn SetFocus(hwnd: isize) -> isize;
        }
        // SAFETY: plain calls on a window handle; both fail harmlessly if it has gone.
        unsafe {
            if GetFocus() != host {
                SetFocus(host);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = host;
}

/// The Zest window's handle, for the browser to become a child of.
pub fn host_of(window: &gpui::Window) -> Option<isize> {
    use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_is_placed_in_physical_pixels() {
        let place = Place::new(7, (300., 90.5), (520., 600.), 1.5).unwrap();
        assert_eq!(place, Place { host: 7, x: 450, y: 136, width: 780, height: 900 });
    }

    #[test]
    fn a_pane_with_nothing_to_show_has_no_place() {
        assert_eq!(Place::new(7, (10., 10.), (0., 300.), 1.), None);
        assert_eq!(Place::new(7, (10., 10.), (300., 0.2), 1.), None);
    }

    #[test]
    fn steps_are_one_line_each() {
        assert_eq!(&go_line(&Go::Back)[..], b"{\"go\":\"back\"}\n");
        assert_eq!(
            &go_line(&Go::Open("https://example.com/".into()))[..],
            b"{\"go\":{\"open\":\"https://example.com/\"}}\n"
        );
    }

    #[test]
    fn the_page_is_what_its_notes_say_and_other_output_is_ignored() {
        let mut page = Page::default();
        for line in [
            PageNote { url: Some("https://a.test/".into()), loading: Some(true), ..Default::default() }.line(),
            "[0101/WebView2] some warning".into(),
            PageNote { title: Some("A".into()), ..Default::default() }.line(),
            PageNote { url: Some("https://a.test/".into()), loading: Some(false), ..Default::default() }.line(),
        ] {
            if let Some(note) = PageNote::read(&line) {
                page.apply(note);
            }
        }
        assert_eq!(page, Page { url: "https://a.test/".into(), title: "A".into(), loading: false });
        // A new address drops the old title until the new one comes.
        page.apply(PageNote { url: Some("https://b.test/".into()), ..Default::default() });
        assert_eq!(page.title, "");
        let long = PageNote { title: Some("x".repeat(5000)), ..Default::default() }.line();
        assert_eq!(PageNote::read(&long).unwrap().title.unwrap().len(), NOTE_TITLE);
    }

    #[test]
    fn the_address_field_opens_addresses_and_searches_the_rest() {
        assert_eq!(address("example.com").as_deref(), Some("https://example.com/"));
        assert_eq!(address(" https://a.test/x?y=1 ").as_deref(), Some("https://a.test/x?y=1"));
        assert_eq!(address("localhost:3000/app").as_deref(), Some("http://localhost:3000/app"));
        assert_eq!(
            address("why is my wifi slow").as_deref(),
            Some("https://duckduckgo.com/?q=why+is+my+wifi+slow")
        );
        assert_eq!(
            address("javascript:alert(1)").as_deref(),
            Some("https://duckduckgo.com/?q=javascript%3Aalert%281%29")
        );
        assert_eq!(address("http://"), None);
        assert_eq!(address("   "), None);
    }

    #[test]
    fn placement_lines_say_where_or_hide() {
        let place = Place { host: 7, x: 1, y: 2, width: 3, height: 4 };
        let line = place_line(Some(place));
        assert_eq!(line.last(), Some(&b'\n'));
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(serde_json::from_value::<Option<Place>>(value["place"].clone()).unwrap(), Some(place));
        assert_eq!(&place_line(None)[..], b"{\"place\":null}\n");
    }
}
