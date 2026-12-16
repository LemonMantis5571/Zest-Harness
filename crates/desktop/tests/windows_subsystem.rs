//! Zest starts on Windows without a console window.
//!
//! A console program gets a console window when it starts from a shortcut, Explorer or
//! `Start-Process`, and that window can come in front of the user's app before Zest's own
//! window opens. The PE header's subsystem field says which kind of program Windows sees.

#[cfg(windows)]
#[test]
fn the_app_is_a_windowed_program_so_windows_opens_no_console() {
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    let exe = std::fs::read(env!("CARGO_BIN_EXE_zest-desktop")).unwrap();
    let pe = u32::from_le_bytes(exe[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&exe[pe..pe + 4], b"PE\0\0");
    // The subsystem field sits 68 bytes into the optional header, after the 20-byte COFF header.
    let at = pe + 4 + 20 + 68;
    let subsystem = u16::from_le_bytes(exe[at..at + 2].try_into().unwrap());
    assert_eq!(subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI, "zest-desktop is built as a console program");
}
