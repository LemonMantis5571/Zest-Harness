//! Shell-free JSONL process transport shared by CLI-owned providers.
//!
//! The transport deliberately knows nothing about Claude or Codex messages.
//! It owns only process lifetime, bounded stderr, line framing, timeout, and
//! cancellation. Provider adapters remain responsible for protocol semantics.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::cancel::{wait_cancel, CancelToken};
use crate::error::{HarnessError, Result, PROVIDER_MESSAGE_PREFIX};

/// Stderr kept per process. The *last* bytes, because a CLI that fails writes
/// its reason at the end, after whatever start-up logging came first.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// How long a CLI whose output ended gets to report its exit status, and its
/// stderr reader to take the last line, before Zest describes it without them.
const EXIT_GRACE: Duration = Duration::from_millis(500);
/// Longest stderr excerpt quoted in an error.
const MAX_REASON_CHARS: usize = 400;

/// The `HarnessError::Stream` kind, after [`PROVIDER_MESSAGE_PREFIX`], of a
/// CLI whose output ended before the protocol said it was done.
const PROCESS_EXITED: &str = "process_exited";
/// The kind of a CLI that could not be started at all.
const PROCESS_NOT_STARTED: &str = "process_not_started";

/// Whether `error` is a CLI that stopped mid-protocol: the process is gone, so
/// a warm connection to it has to be replaced, not reused.
pub(crate) fn is_process_exit(error: &HarnessError) -> bool {
    matches!(
        error.root(),
        HarnessError::Stream { kind, .. }
            if kind.strip_prefix(PROVIDER_MESSAGE_PREFIX) == Some(PROCESS_EXITED)
    )
}

/// How many lines in a row that are not JSON messages `next` reads past before
/// it gives up on the stream.
const MAX_STRAY_LINES: usize = 100;

/// The longest stdout line Zest holds. A line still growing past this is not a
/// message, and holding it would grow memory without bound.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

pub struct JsonlProcess {
    child: Child,
    /// The command as configured, used to name the program in errors.
    label: String,
    #[cfg(windows)]
    pid: Option<u32>,
    #[cfg(windows)]
    tree_owned: bool,
    job: Option<crate::process_job::ProcessJob>,
    /// Held open for the life of the turn, then dropped.
    ///
    /// An `Option` because closing stdin is a protocol act for some providers,
    /// not merely cleanup: Claude Code rejects every pending permission request
    /// the moment its stdin closes, so a driver must hold it open until the
    /// turn's terminal event and only then let the CLI see EOF and exit.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// The last [`MAX_STDERR_BYTES`] of stderr, readable while the CLI runs.
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Drains stderr to EOF so a chatty CLI never blocks on a full pipe.
    stderr_reader: Option<JoinHandle<()>>,
    /// The start of a line whose newline has not arrived. It lives here, not
    /// in the read, so a read that times out or is cancelled loses nothing and
    /// the next read carries on from the same byte.
    partial: Vec<u8>,
    /// [`MAX_LINE_BYTES`], lowered only by tests.
    line_limit: usize,
}

impl JsonlProcess {
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn spawn_command(mut command: Command, label: &str) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(crate::process_job::windows_creation_flags());
        #[cfg(windows)]
        let job = crate::process_job::ProcessJob::new();
        #[cfg(not(windows))]
        let job = None;
        let mut child = command
            .spawn()
            .map_err(|error| start_failure(label, &error))?;
        #[cfg(windows)]
        let (pid, tree_owned) = if let Some(pid) = child.id() {
            let tree_owned = job.as_ref().map(|job| job.assign(pid)).unwrap_or(false);
            crate::process_job::resume_process(pid);
            (Some(pid), tree_owned)
        } else {
            (None, false)
        };
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Other("provider stdin was not piped".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Other("provider stdout was not piped".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| HarnessError::Other("provider stderr was not piped".into()))?;
        let tail = Arc::new(Mutex::new(Vec::new()));
        let sink = tail.clone();
        let stderr_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut bytes) = sink.lock() {
                            keep_tail(&mut bytes, &chunk[..n], MAX_STDERR_BYTES);
                        }
                    }
                }
            }
        });

        Ok(Self {
            child,
            label: label.to_string(),
            #[cfg(windows)]
            pid,
            #[cfg(windows)]
            tree_owned,
            job,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr: tail,
            stderr_reader: Some(stderr_reader),
            partial: Vec::new(),
            line_limit: MAX_LINE_BYTES,
        })
    }

    pub async fn send(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| HarnessError::Other("provider stdin is already closed".into()))?;
        stdin
            .write_all(&line)
            .await
            .map_err(|error| HarnessError::Other(format!("provider stdin failed: {error}")))?;
        stdin
            .flush()
            .await
            .map_err(|error| HarnessError::Other(format!("provider stdin flush failed: {error}")))
    }

    /// Let the child see EOF on stdin. Idempotent.
    ///
    /// Call it once the turn has produced its terminal event: a CLI that reads a
    /// request stream waits for EOF before exiting, so a driver that never
    /// closes stdin hangs until its idle timeout fires.
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// The next JSON message on stdout.
    ///
    /// A line that is not a JSON object (a banner, a warning a wrapper printed
    /// on stdout, a blank line) is skipped. One such line used to end the turn.
    /// A stream of nothing else is still an error, after
    /// [`MAX_STRAY_LINES`] in a row.
    pub async fn next(
        &mut self,
        timeout_duration: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<Value>> {
        let mut stray = 0;
        loop {
            let Some(line) = self.next_line(timeout_duration, cancel).await? else {
                return Ok(None);
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) if value.is_object() => return Ok(Some(value)),
                _ => {
                    stray += 1;
                    if stray >= MAX_STRAY_LINES {
                        return Err(HarnessError::Stream {
                            kind: "invalid_jsonl".into(),
                            message: format!(
                                "{stray} lines in a row were not JSON messages; the last was: {}",
                                clip(line, 200)
                            ),
                        });
                    }
                }
            }
        }
    }

    pub async fn next_line(
        &mut self,
        timeout_duration: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<String>> {
        let read = read_line_into(&mut self.stdout, &mut self.partial, self.line_limit);
        let line = tokio::select! {
            result = timeout(timeout_duration, read) => result
                .map_err(|_| HarnessError::StreamIdleTimeout)??,
            _ = wait_cancel(cancel) => return Err(HarnessError::Cancelled),
        };
        Ok(line.map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .trim_end_matches(&['\r', '\n'][..])
                .to_string()
        }))
    }

    /// All the stderr Zest kept, once the CLI has closed it.
    pub async fn stderr_text(mut self) -> String {
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.await;
        }
        self.stderr_tail()
    }

    /// The stderr of a CLI that has exited, once its pipe has closed.
    ///
    /// Stderr is read on its own task, so right after the exit the tail can
    /// still be missing what the CLI wrote last. A grandchild that inherited
    /// the pipe can hold it open, so the wait is bounded.
    pub async fn stderr_after_exit(&mut self) -> String {
        if let Some(reader) = self.stderr_reader.as_mut() {
            if timeout(EXIT_GRACE, reader).await.is_ok() {
                self.stderr_reader = None;
            }
        }
        self.stderr_tail()
    }

    /// The stderr kept so far, without waiting for more.
    pub fn stderr_tail(&self) -> String {
        let bytes = self
            .stderr
            .lock()
            .map(|bytes| bytes.clone())
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// Why the CLI's output ended before the protocol said it was done: its
    /// exit code and the last error it wrote to stderr, as a message the chat
    /// can show.
    ///
    /// Call it where stdout reached EOF mid-turn. Without it the user read
    /// "The provider stopped sending a reply" while the CLI had already said
    /// what was wrong — a bad flag, a broken config, an expired login — on a
    /// pipe nobody looked at.
    pub async fn exited_error(&mut self) -> HarnessError {
        let exit = match timeout(EXIT_GRACE, self.child.wait()).await {
            Ok(Ok(status)) => Exit::Exited(status.code()),
            _ => Exit::StillRunning,
        };
        // Stderr reaches EOF with the process. A grandchild that inherited it
        // can hold it open, so the wait is bounded.
        let drained = match self.stderr_reader.as_mut() {
            Some(reader) => timeout(EXIT_GRACE, reader).await.is_ok(),
            None => false,
        };
        if drained {
            self.stderr_reader = None;
        }
        exit_failure(&self.label, exit, &self.stderr_tail())
    }

    pub async fn kill(&mut self) {
        #[cfg(windows)]
        if !self.tree_owned {
            if let Some(pid) = self.pid {
                crate::process_job::terminate_process_tree(pid);
            }
        }
        if let Some(job) = self.job.as_ref() {
            job.terminate();
        }
        let _ = self.child.kill().await;
    }

    pub async fn wait(&mut self) -> Result<std::process::ExitStatus> {
        self.child
            .wait()
            .await
            .map_err(|error| HarnessError::Other(format!("provider process failed: {error}")))
    }

    /// Close the request stream, reap a normally exiting provider, and fall
    /// back to process-tree termination if it does not exit promptly.
    pub async fn shutdown(&mut self, grace: Duration) {
        self.close_stdin();
        #[cfg(windows)]
        if !self.tree_owned {
            if let Some(pid) = self.pid {
                crate::process_job::terminate_process_tree(pid);
            }
        }
        if !matches!(timeout(grace, self.child.wait()).await, Ok(Ok(_))) {
            self.kill().await;
        }
        #[cfg(windows)]
        if !self.tree_owned {
            if let Some(pid) = self.pid {
                crate::process_job::terminate_process_tree(pid);
            }
        }
        if let Some(job) = self.job.as_ref() {
            job.terminate();
        }
    }
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let clipped: String = text.chars().take(limit.saturating_sub(1)).collect();
    format!("{clipped}\u{2026}")
}

/// Read up to and including a newline, keeping what arrives in `partial`.
///
/// Safe to drop at any await: `fill_buf` consumes nothing until `consume`,
/// and the bytes it returns move into `partial` with no await in between.
/// `read_line` kept them in the future instead, so a timeout or a cancel
/// threw away the start of a line and the next read began in its middle.
async fn read_line_into(
    stdout: &mut BufReader<ChildStdout>,
    partial: &mut Vec<u8>,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    loop {
        let available = stdout
            .fill_buf()
            .await
            .map_err(|error| HarnessError::Other(format!("provider stdout failed: {error}")))?;
        if available.is_empty() {
            // End of output: a last line without a newline is still a line.
            return Ok((!partial.is_empty()).then(|| std::mem::take(partial)));
        }
        let (take, complete) = match available.iter().position(|byte| *byte == b'\n') {
            Some(newline) => (newline + 1, true),
            None => (available.len(), false),
        };
        if partial.len() + take > limit {
            partial.clear();
            return Err(HarnessError::Stream {
                kind: "line_too_long".into(),
                message: format!(
                    "a stdout line passed {} without ending, so Zest stopped reading",
                    if limit >= 1024 * 1024 {
                        format!("{} MiB", limit / (1024 * 1024))
                    } else {
                        format!("{limit} bytes")
                    }
                ),
            });
        }
        partial.extend_from_slice(&available[..take]);
        stdout.consume(take);
        if complete {
            return Ok(Some(std::mem::take(partial)));
        }
    }
}

impl Drop for JsonlProcess {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.tree_owned {
            if let Some(pid) = self.pid {
                crate::process_job::terminate_process_tree(pid);
            }
        }
        if let Some(job) = self.job.as_ref() {
            job.terminate();
        }
        let _ = self.child.start_kill();
        if let Some(reader) = self.stderr_reader.take() {
            reader.abort();
        }
    }
}

/// Append `chunk`, keeping only the last `limit` bytes.
fn keep_tail(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    if chunk.len() >= limit {
        buffer.clear();
        buffer.extend_from_slice(&chunk[chunk.len() - limit..]);
        return;
    }
    buffer.extend_from_slice(chunk);
    if buffer.len() > limit {
        let excess = buffer.len() - limit;
        buffer.drain(..excess);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// The exit code, or `None` when a signal ended it.
    Exited(Option<i32>),
    /// Stdout closed but the process had not exited within [`EXIT_GRACE`].
    StillRunning,
}

/// The program's name as a person would type it: `codex`, not
/// `C:\Users\…\npm\codex.cmd`.
fn program_name(label: &str) -> String {
    Path::new(label.trim())
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| label.trim().to_string())
}

fn provider_error(kind: &str, message: String) -> HarnessError {
    HarnessError::Stream {
        kind: format!("{PROVIDER_MESSAGE_PREFIX}{kind}"),
        message,
    }
}

/// A CLI that could not be started. A missing program is the usual case, and
/// the one with a fix the user can act on, so it says what to do.
fn start_failure(label: &str, error: &std::io::Error) -> HarnessError {
    let program = program_name(label);
    let message = if error.kind() == std::io::ErrorKind::NotFound {
        format!(
            "`{program}` is not installed or not on PATH. Install it, or set the provider's command to its full path."
        )
    } else {
        format!("Zest could not start `{program}`: {error}")
    };
    provider_error(PROCESS_NOT_STARTED, message)
}

fn exit_failure(label: &str, exit: Exit, stderr: &str) -> HarnessError {
    let program = program_name(label);
    let ended = match exit {
        Exit::Exited(Some(code)) => format!("`{program}` exited with code {code}"),
        Exit::Exited(None) => format!("`{program}` was stopped by a signal"),
        Exit::StillRunning => format!("`{program}` closed its output"),
    };
    let message = match stderr_reason(stderr) {
        Some(reason) => format!("{ended} before the turn finished: {reason}"),
        None => format!("{ended} before the turn finished, without saying why."),
    };
    provider_error(PROCESS_EXITED, message)
}

/// The line of a CLI's stderr that says why it failed.
///
/// The last line that reads as an error, not merely the last line: Node ends a
/// crash with its version banner and Rust with a backtrace hint, neither of
/// which is the reason. A reason that ends in `:` continues on the next line,
/// as a Rust panic does.
fn stderr_reason(stderr: &str) -> Option<String> {
    let clean = super::claude_cli_version::strip_ansi(stderr);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_noise(line))
        .collect();
    let index = lines
        .iter()
        .rposition(|line| reads_as_error(line))
        .or_else(|| lines.len().checked_sub(1))?;
    let mut reason = lines[index].to_string();
    if reason.ends_with(':') {
        if let Some(next) = lines.get(index + 1) {
            reason.push(' ');
            reason.push_str(next);
        }
    }
    let reason = crate::error::extract_api_error_message(&reason).unwrap_or(reason);
    Some(clip_chars(&reason, MAX_REASON_CHARS))
}

/// Lines that come with a failure but never explain it.
fn is_noise(line: &str) -> bool {
    line.starts_with("at ")
        || line.starts_with("note: run with `RUST_BACKTRACE")
        || line.starts_with("Node.js v")
}

fn reads_as_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("error")
        || lower.starts_with("fatal")
        || lower.contains("error:")
        || lower.contains(" error ")
        || lower.contains("panicked at")
}

fn clip_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let clipped: String = text.chars().take(limit - 1).collect();
    format!("{clipped}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process running `powershell` on Windows and `sh` elsewhere.
    async fn script(windows: &str, posix: &str, label: &str) -> JsonlProcess {
        let command = if cfg!(windows) {
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", windows]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", posix]);
            cmd
        };
        JsonlProcess::spawn_command(command, label).await.unwrap()
    }

    /// The reported failure: one line that was not JSON (here a shim's
    /// warning, then a blank line and a bare number) ended the turn.
    #[tokio::test]
    async fn lines_that_are_not_json_messages_are_skipped() {
        let mut proc = script(
            "[Console]::Out.WriteLine('npm warn config ignoring workspace config'); [Console]::Out.WriteLine(''); [Console]::Out.WriteLine('42'); [Console]::Out.WriteLine('{\"id\":1}')",
            "printf 'npm warn config ignoring workspace config\\n\\n42\\n{\"id\":1}\\n'",
            "stray-test",
        )
        .await;
        let message = proc
            .next(Duration::from_secs(60), None)
            .await
            .expect("stray lines are not fatal")
            .expect("the JSON message after them");
        assert_eq!(message["id"], 1);
        assert!(proc
            .next(Duration::from_secs(60), None)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_stream_of_nothing_but_noise_is_still_an_error() {
        let mut proc = script(
            "1..150 | ForEach-Object { [Console]::Out.WriteLine(\"noise $_\") }",
            "i=1; while [ $i -le 150 ]; do echo \"noise $i\"; i=$((i+1)); done",
            "noise-test",
        )
        .await;
        let error = proc
            .next(Duration::from_secs(60), None)
            .await
            .expect_err("100 stray lines in a row end the stream");
        assert!(
            error
                .to_string()
                .contains("100 lines in a row were not JSON messages; the last was: noise 100"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn stderr_drains_past_capture_limit_without_blocking() {
        let command = if cfg!(windows) {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoProfile",
                "-Command",
                "[Console]::Error.Write(('x' * 131072)); [Console]::Out.WriteLine('{\"ok\":true}')",
            ]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "head -c 131072 /dev/zero | tr '\\0' 'x' >&2; printf '{\"ok\":true}\\n'",
            ]);
            cmd
        };
        let mut proc = JsonlProcess::spawn_command(command, "stderr-test")
            .await
            .unwrap();
        // A deadlock never answers, so a long limit still catches it; 10 s was
        // less than PowerShell's cold start on a busy Windows CI runner.
        let msg = proc
            .next(Duration::from_secs(60), None)
            .await
            .unwrap()
            .expect("expected stdout json line");
        assert_eq!(msg["ok"], true);
        let _ = proc.wait().await;
        let captured = proc.stderr_text().await;
        assert_eq!(captured.len(), MAX_STDERR_BYTES);
    }

    /// The reported failure: a CLI that rejected its arguments exited at once,
    /// and the chat said only that the provider stopped sending a reply. The
    /// reason was the last thing on stderr, after more start-up noise than the
    /// old head-only capture kept.
    #[tokio::test]
    async fn an_early_exit_names_the_exit_code_and_the_last_error_line() {
        let command = if cfg!(windows) {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoProfile",
                "-Command",
                "[Console]::Error.WriteLine(('x' * 131072)); [Console]::Error.WriteLine('Error: unexpected argument --listen'); [Console]::Error.WriteLine('Node.js v24.16.0'); exit 3",
            ]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "head -c 131072 /dev/zero | tr '\\0' 'x' >&2; printf '\\nError: unexpected argument --listen\\nNode.js v24.16.0\\n' >&2; exit 3",
            ]);
            cmd
        };
        let mut proc = JsonlProcess::spawn_command(command, "C:/tools/codex.cmd")
            .await
            .unwrap();
        let line = proc.next(Duration::from_secs(60), None).await.unwrap();
        assert!(line.is_none(), "the fixture writes nothing on stdout");

        let error = proc.exited_error().await;
        assert!(is_process_exit(&error), "{error}");
        let shown = error
            .provider_user_message()
            .expect("the reason is shown, not replaced with a generic sentence");
        assert_eq!(
            shown,
            "`codex` exited with code 3 before the turn finished: Error: unexpected argument --listen"
        );
        assert_eq!(error.turn_message(), shown);
    }

    #[tokio::test]
    async fn a_missing_program_says_how_to_fix_it() {
        let command = Command::new("zest-test-no-such-cli-7f3a");
        let error = match JsonlProcess::spawn_command(command, "zest-test-no-such-cli-7f3a").await {
            Ok(_) => panic!("a missing program cannot start"),
            Err(error) => error,
        };
        assert_eq!(
            error.turn_message(),
            "`zest-test-no-such-cli-7f3a` is not installed or not on PATH. Install it, or set the provider's command to its full path."
        );
        assert!(!is_process_exit(&error));
    }

    #[test]
    fn stderr_keeps_its_last_bytes() {
        let mut buffer = Vec::new();
        keep_tail(&mut buffer, b"abcdef", 4);
        assert_eq!(buffer, b"cdef");
        keep_tail(&mut buffer, b"gh", 4);
        assert_eq!(buffer, b"efgh");
        keep_tail(&mut buffer, b"i", 4);
        assert_eq!(buffer, b"fghi");
    }

    #[test]
    fn the_reason_is_the_last_error_line_not_the_stack_or_the_banner() {
        let node = "starting up\n\
            Error: Cannot find module 'undici'\n    \
            at Module._resolveFilename (node:internal/modules/cjs/loader:1145:15)\n    \
            at node:internal/main/run_main_module:28:49\n\n\
            Node.js v24.16.0\n";
        assert_eq!(
            stderr_reason(node).as_deref(),
            Some("Error: Cannot find module 'undici'")
        );

        let panic = "thread 'main' panicked at src/main.rs:5:5:\n\
            config file is not valid TOML\n\
            note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n";
        assert_eq!(
            stderr_reason(panic).as_deref(),
            Some("thread 'main' panicked at src/main.rs:5:5: config file is not valid TOML")
        );

        let tracing = "\u{1b}[2m2026-12-14T10:00:00Z\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m codex_core: failed to load auth\n";
        assert_eq!(
            stderr_reason(tracing).as_deref(),
            Some("2026-12-14T10:00:00Z ERROR codex_core: failed to load auth")
        );

        assert_eq!(stderr_reason("only this\n").as_deref(), Some("only this"));
        assert_eq!(stderr_reason("  \n\n"), None);
    }

    #[test]
    fn an_exit_without_stderr_still_says_what_happened() {
        let error = exit_failure("codex", Exit::Exited(Some(1)), "");
        assert_eq!(
            error.turn_message(),
            "`codex` exited with code 1 before the turn finished, without saying why."
        );
        let error = exit_failure("codex", Exit::StillRunning, "");
        assert!(error
            .turn_message()
            .starts_with("`codex` closed its output"));
    }

    #[test]
    fn a_long_reason_is_clipped() {
        let reason = stderr_reason(&format!("Error: {}", "y".repeat(2_000))).unwrap();
        assert_eq!(reason.chars().count(), MAX_REASON_CHARS);
        assert!(reason.ends_with('…'));
    }

    /// A process running `powershell` on Windows and `sh` elsewhere.
    async fn script_process(windows: &str, posix: &str) -> JsonlProcess {
        let command = if cfg!(windows) {
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", windows]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", posix]);
            cmd
        };
        JsonlProcess::spawn_command(command, "partial-line-test")
            .await
            .unwrap()
    }

    /// The reported failure: a read that timed out (or was cancelled) dropped
    /// the start of a line, and the next read began in its middle. No process
    /// could be kept after a timeout because of it.
    #[tokio::test]
    async fn a_line_split_across_a_timeout_arrives_whole() {
        let mut proc = script_process(
            "[Console]::Out.Write('{\"id\":'); [Console]::Out.Flush(); Start-Sleep -Seconds 2; [Console]::Out.WriteLine('7}')",
            "printf '{\"id\":'; sleep 2; printf '7}\\n'",
        )
        .await;
        let started = std::time::Instant::now();
        let mut timed_out_mid_line = false;
        let message = loop {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "no line arrived"
            );
            match proc.next(Duration::from_millis(250), None).await {
                Err(HarnessError::StreamIdleTimeout) => {
                    timed_out_mid_line |= !proc.partial.is_empty();
                }
                Ok(Some(message)) => break message,
                other => panic!("unexpected read: {other:?}"),
            }
        };
        assert!(
            timed_out_mid_line,
            "a read timed out after the first half arrived"
        );
        assert_eq!(message, serde_json::json!({"id": 7}));
    }

    #[tokio::test]
    async fn a_line_that_never_ends_is_cut_off_at_the_limit() {
        let mut proc = script_process(
            "[Console]::Out.Write(('x' * 5000)); [Console]::Out.Flush(); Start-Sleep -Seconds 30",
            "head -c 5000 /dev/zero | tr '\\0' 'x'; sleep 30",
        )
        .await;
        proc.line_limit = 4096;
        let error = proc
            .next_line(Duration::from_secs(60), None)
            .await
            .expect_err("a line past the limit is an error");
        assert!(
            error
                .to_string()
                .contains("a stdout line passed 4096 bytes without ending"),
            "{error}"
        );
        assert!(proc.partial.is_empty(), "the oversized line is not kept");
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_is_still_read() {
        let mut proc = script_process(
            "[Console]::Out.Write('{\"done\":true}')",
            "printf '{\"done\":true}'",
        )
        .await;
        let message = proc.next(Duration::from_secs(60), None).await.unwrap();
        assert_eq!(message, Some(serde_json::json!({"done": true})));
        assert_eq!(
            proc.next(Duration::from_secs(60), None).await.unwrap(),
            None
        );
    }
}
