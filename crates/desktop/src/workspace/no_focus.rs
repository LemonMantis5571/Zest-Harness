//! Windows opened with `--no-focus`, for automation. They open behind the user's windows and
//! Windows never activates them, so a test run cannot take the keyboard from the user's app.

use gpui::Window;

/// Keep `window` out of the user's way: behind their windows, and never activated by Windows.
///
/// GPUI shows a window opened with `focus: false` with `SW_SHOWNOACTIVATE`. That does not
/// activate it, but it still puts the window on top of the user's windows. When the foreground
/// window then closes or minimizes, Windows activates the next window in the z-order, which was
/// Zest. `WS_EX_NOACTIVATE` stops Windows from activating it then or when it is clicked, and
/// `HWND_BOTTOM` moves it behind the other windows. UI Automation and `PrintWindow` still reach
/// it there. On other platforms the window only opens without focus.
pub(super) fn keep_in_background(window: &Window) {
    #[cfg(windows)]
    {
        use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        // GPUI's own `Window::window_handle` returns its handle type, not the native one.
        if let Ok(handle) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            win32::keep_behind(handle.hwnd.get());
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

#[cfg(windows)]
mod win32 {
    pub(super) const GWL_EXSTYLE: i32 = -20;
    pub(super) const WS_EX_NOACTIVATE: isize = 0x0800_0000;
    const HWND_BOTTOM: isize = 1;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_NOOWNERZORDER: u32 = 0x0200;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub(super) fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    }

    pub(super) fn keep_behind(hwnd: isize) {
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE);
            SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::win32::{GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_NOACTIVATE, keep_behind};

    const GW_HWNDNEXT: u32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *const std::ffi::c_void,
        ) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn GetWindow(hwnd: isize, command: u32) -> isize;
        fn IsWindowVisible(hwnd: isize) -> i32;
    }

    /// A hidden top-level window, so the test opens nothing on screen.
    fn hidden_window() -> isize {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(0, class.as_ptr(), [0u16].as_ptr(), 0, 0, 0, 100, 100, 0, 0, 0, std::ptr::null())
        };
        assert_ne!(hwnd, 0, "create a hidden test window");
        hwnd
    }

    fn below(upper: isize, lower: isize) -> bool {
        let mut next = upper;
        loop {
            next = unsafe { GetWindow(next, GW_HWNDNEXT) };
            if next == 0 {
                return false;
            }
            if next == lower {
                return true;
            }
        }
    }

    #[test]
    fn a_no_focus_window_goes_behind_other_windows_and_cannot_be_activated() {
        let older = hidden_window();
        let newer = hidden_window();
        assert!(below(newer, older), "a new window starts above older ones");

        keep_behind(newer);

        let style = unsafe { GetWindowLongPtrW(newer, GWL_EXSTYLE) };
        assert_ne!(style & WS_EX_NOACTIVATE, 0, "Windows must never activate it");
        assert!(below(older, newer), "it moved behind the other window");
        assert_eq!(unsafe { IsWindowVisible(newer) }, 0, "moving it must not show it");
        unsafe {
            DestroyWindow(newer);
            DestroyWindow(older);
        }
    }
}
