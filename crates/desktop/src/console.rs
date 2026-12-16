//! Terminal output for a windowed app.
//!
//! On Windows Zest is built as a windowed program, so Windows gives it no console window of its
//! own when it starts from a shortcut, Explorer or `Start-Process`. A terminal that starts it
//! (`npm run dev`, `cargo run`) still hands it the terminal's console handles. Zest joins that
//! console, so Ctrl+C in the terminal stops it and its output shows there as before. Output that
//! the launcher sent to a file or a pipe stays there, and nothing joins a console then.

#![cfg_attr(not(windows), allow(dead_code))]

/// Join the console of the terminal that started Zest, if it gave Zest that console.
pub fn attach_to_launching_terminal() {
    #[cfg(windows)]
    if gave_us_its_console(win32::std_handle_types()) {
        win32::attach_to_parent();
    }
}

/// A console handle on stdout or stderr is how a terminal hands Zest its console.
fn gave_us_its_console(types: [u32; 2]) -> bool {
    types.contains(&FILE_TYPE_CHAR)
}

const FILE_TYPE_CHAR: u32 = 2;

#[cfg(windows)]
mod win32 {
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> isize;
        fn GetFileType(handle: isize) -> u32;
        fn AttachConsole(process: u32) -> i32;
    }

    pub(super) fn std_handle_types() -> [u32; 2] {
        // A missing handle answers FILE_TYPE_UNKNOWN.
        [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| unsafe { GetFileType(GetStdHandle(id)) })
    }

    pub(super) fn attach_to_parent() {
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE_TYPE_UNKNOWN: u32 = 0;
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_TYPE_PIPE: u32 = 3;

    #[test]
    fn a_terminal_that_hands_over_its_console_gets_the_output() {
        assert!(gave_us_its_console([FILE_TYPE_CHAR, FILE_TYPE_CHAR]));
        assert!(gave_us_its_console([FILE_TYPE_PIPE, FILE_TYPE_CHAR]));
    }

    #[test]
    fn a_shortcut_or_redirected_launch_joins_no_console() {
        // A shortcut, Explorer or Start-Process: no handles at all.
        assert!(!gave_us_its_console([FILE_TYPE_UNKNOWN, FILE_TYPE_UNKNOWN]));
        // gpui-control and CI: output goes to a log file or a pipe.
        assert!(!gave_us_its_console([FILE_TYPE_DISK, FILE_TYPE_DISK]));
        assert!(!gave_us_its_console([FILE_TYPE_PIPE, FILE_TYPE_PIPE]));
    }
}
