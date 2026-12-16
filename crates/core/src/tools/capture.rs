//! Reading a child process's output without letting it decide how much memory
//! we use.
//!
//! Every consumer of a subprocess here already clips what it keeps — a build log
//! is truncated to both ends, a worker's stderr is truncated to a few hundred
//! characters. Reading the whole thing into a `Vec` first and clipping
//! afterwards makes that a display bound rather than a memory bound, which is
//! the same as having no bound at all: `yes`, a build loop, or a binary written
//! to stdout by accident will produce gigabytes, and the reason that was
//! survivable is only that nothing had done it yet.
//!
//! So the clipping happens while reading. Both ends are kept and the middle is
//! discarded, which is what the consumers wanted anyway — the useful parts of a
//! log are the first error and the final summary.

use tokio::io::{AsyncRead, AsyncReadExt};

/// One stream's output, already bounded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Captured {
    /// The start and end of the stream, joined. Never larger than the ceiling.
    pub bytes: Vec<u8>,
    /// Bytes seen and discarded from the middle. Zero when nothing was lost.
    pub dropped: usize,
}

impl Captured {
    pub fn to_lossy_string(&self) -> String {
        console_text(&self.bytes)
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// A command's output as text. UTF-8 is kept as it is. On Windows, output that
/// is not UTF-8 and holds no UTF-8 letters is in the console's code page: cmd's
/// own messages, `ipconfig`, `netsh` and most tools older than Windows 10 write
/// "Configuración" as `Configuraci\xA2n` in code page 850, which a UTF-8 decode
/// shows as "Configuraci�n". A few, such as `chcp`, write in the ANSI code
/// page instead (`P\xE1gina` in 1252), so both readings are tried and the one
/// with more letters wins. Output that mixes UTF-8 letters with bad bytes is
/// UTF-8 cut short, so it stays UTF-8.
pub fn console_text(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(windows)]
    if !has_utf8_letters(bytes) {
        let oem = windows_code_page::decode(bytes, windows_code_page::oem());
        let ansi = windows_code_page::decode(bytes, windows_code_page::ansi());
        if let Some(text) = likelier_reading(oem, ansi) {
            return text;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Of two readings of the same bytes, the one where more of the non-ASCII
/// characters are letters: "Página" over "Pßgina" or "P\u{2592}gina". A tie keeps
/// the first, the console's own code page.
#[cfg_attr(not(windows), allow(dead_code))]
fn likelier_reading(first: Option<String>, second: Option<String>) -> Option<String> {
    let letters = |text: &str| {
        text.chars()
            .filter(|c| !c.is_ascii() && c.is_alphabetic())
            .count()
    };
    match (first, second) {
        (Some(first), Some(second)) if letters(&second) > letters(&first) => Some(second),
        (Some(first), _) => Some(first),
        (None, second) => second,
    }
}

/// Whether the valid parts of `bytes` hold a character beyond ASCII.
#[cfg_attr(not(windows), allow(dead_code))]
fn has_utf8_letters(bytes: &[u8]) -> bool {
    bytes.utf8_chunks().any(|chunk| !chunk.valid().is_ascii())
}

#[cfg(windows)]
pub(crate) mod windows_code_page {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetOEMCP() -> u32;
        fn GetACP() -> u32;
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte: *const u8,
            multi_byte_len: i32,
            wide: *mut u16,
            wide_len: i32,
        ) -> i32;
    }

    /// The code page console programs write in when no one has changed it.
    pub fn oem() -> u32 {
        unsafe { GetOEMCP() }
    }

    /// The code page a few console programs write in anyway, such as `chcp`.
    pub fn ansi() -> u32 {
        unsafe { GetACP() }
    }

    /// `bytes` read in `code_page`, or `None` if Windows cannot read them.
    pub fn decode(bytes: &[u8], code_page: u32) -> Option<String> {
        let len = i32::try_from(bytes.len()).ok()?;
        let wide_len = unsafe {
            MultiByteToWideChar(code_page, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
        };
        if wide_len <= 0 {
            return None;
        }
        let mut wide = vec![0u16; wide_len as usize];
        let written = unsafe {
            MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                len,
                wide.as_mut_ptr(),
                wide_len,
            )
        };
        (written == wide_len).then(|| String::from_utf16_lossy(&wide))
    }
}

/// Read to EOF while holding at most `limit` bytes.
///
/// A read error ends the capture rather than failing it: whatever arrived
/// before the pipe broke is still the most informative thing available, and a
/// command that produced output and then died is exactly when you want it.
pub async fn drain_bounded<R>(reader: Option<&mut R>, limit: usize) -> Captured
where
    R: AsyncRead + Unpin,
{
    let Some(reader) = reader else {
        return Captured::default();
    };

    let head_cap = limit / 2;
    let tail_cap = limit - head_cap;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut dropped = 0usize;
    let mut chunk = vec![0u8; 8 * 1024];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut rest = &chunk[..n];
                if head.len() < head_cap {
                    let take = rest.len().min(head_cap - head.len());
                    head.extend_from_slice(&rest[..take]);
                    rest = &rest[take..];
                }
                for byte in rest {
                    tail.push_back(*byte);
                    if tail.len() > tail_cap {
                        tail.pop_front();
                        dropped += 1;
                    }
                }
            }
        }
    }

    head.extend(tail);
    Captured {
        bytes: head,
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn utf8_output_is_kept_as_it_is() {
        assert_eq!(
            console_text("Configuración ✓".as_bytes()),
            "Configuración ✓"
        );
    }

    #[test]
    fn utf8_cut_short_stays_utf8() {
        let mut bytes = "Configuración ".as_bytes().to_vec();
        bytes.extend_from_slice(&"✓".as_bytes()[..2]);
        assert_eq!(console_text(&bytes), "Configuración �");
    }

    #[cfg(windows)]
    #[test]
    fn console_code_page_output_reads_as_its_letters() {
        assert_eq!(
            windows_code_page::decode(b"Configuraci\xA2n IP de Windows", 850).as_deref(),
            Some("Configuración IP de Windows")
        );
        assert!(!has_utf8_letters(b"Configuraci\xA2n"));
        // `chcp` writes in the ANSI code page while `ipconfig` uses the console's.
        let read = |bytes: &[u8]| {
            likelier_reading(
                windows_code_page::decode(bytes, 850),
                windows_code_page::decode(bytes, 1252),
            )
        };
        assert_eq!(
            read(b"P\xE1gina de c\xF3digos activa: 850").as_deref(),
            Some("Página de códigos activa: 850")
        );
        assert_eq!(
            read(b"Configuraci\xA2n IP de Windows").as_deref(),
            Some("Configuración IP de Windows")
        );
        assert_eq!(read(b"Gr\x94\xE1e").as_deref(), Some("Größe"));
        // On this machine's own code page, whatever it is, nothing is lost.
        if !matches!(windows_code_page::oem(), 65001) {
            assert!(!console_text(b"Configuraci\xA2n").contains('\u{FFFD}'));
        }
    }

    #[test]
    fn the_reading_with_more_letters_wins_and_a_tie_keeps_the_console_page() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            likelier_reading(some("Pßgina c¾digos"), some("Página códigos")),
            some("Página códigos")
        );
        assert_eq!(
            likelier_reading(some("Configuración"), some("Configuraci¢n")),
            some("Configuración")
        );
        assert_eq!(
            likelier_reading(some("a\u{2592}b"), some("a\u{2593}b")),
            some("a\u{2592}b")
        );
        assert_eq!(likelier_reading(None, some("Página")), some("Página"));
    }

    async fn through_pipe(write: Vec<u8>, limit: usize) -> Captured {
        let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let _ = writer.write_all(&write).await;
            let _ = writer.shutdown().await;
        });
        drain_bounded(Some(&mut reader), limit).await
    }

    #[tokio::test]
    async fn output_that_fits_is_kept_whole() {
        let captured = through_pipe(b"hello world".to_vec(), 1024).await;
        assert_eq!(captured.bytes, b"hello world");
        assert_eq!(captured.dropped, 0);
    }

    #[tokio::test]
    async fn a_flood_is_bounded_while_it_is_read() {
        // Ten times the ceiling goes in through a real pipe; the ceiling is
        // what is held, and nothing is unaccounted for.
        let limit = 4 * 1024;
        let captured = through_pipe(vec![b'x'; limit * 10], limit).await;
        assert_eq!(captured.bytes.len(), limit);
        assert_eq!(captured.bytes.len() + captured.dropped, limit * 10);
    }

    #[tokio::test]
    async fn both_ends_survive() {
        // The ends are the point: the first error and the final summary.
        let limit = 4 * 1024;
        let mut payload = b"FIRST".to_vec();
        payload.extend(vec![b'-'; limit * 2]);
        payload.extend(b"LAST");

        let captured = through_pipe(payload, limit).await;
        assert!(captured.bytes.starts_with(b"FIRST"));
        assert!(captured.bytes.ends_with(b"LAST"));
        assert!(captured.dropped > 0);
    }

    #[tokio::test]
    async fn an_odd_limit_still_splits_cleanly() {
        // head + tail must add up to the limit exactly, or the ceiling drifts.
        let captured = through_pipe(vec![b'z'; 1000], 7).await;
        assert_eq!(captured.bytes.len(), 7);
        assert_eq!(captured.dropped, 993);
    }

    #[tokio::test]
    async fn a_stream_that_was_never_piped_is_empty_not_an_error() {
        let captured = drain_bounded(Option::<&mut tokio::io::DuplexStream>::None, 1024).await;
        assert!(captured.is_empty());
        assert_eq!(captured.dropped, 0);
    }
}
