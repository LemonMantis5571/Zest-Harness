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
    }

    let hwnd = window.hwnd();
    // SAFETY: `hwnd` is this process's live window; `host` is a window handle,
    // and the calls fail harmlessly if it has gone.
    unsafe {
        let Some(place) = place else {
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
    fn placement_lines_say_where_or_hide() {
        let place = Place { host: 7, x: 1, y: 2, width: 3, height: 4 };
        let line = place_line(Some(place));
        assert_eq!(line.last(), Some(&b'\n'));
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(serde_json::from_value::<Option<Place>>(value["place"].clone()).unwrap(), Some(place));
        assert_eq!(&place_line(None)[..], b"{\"place\":null}\n");
    }
}
