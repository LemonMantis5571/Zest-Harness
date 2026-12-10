//! Shell-free JSONL process transport shared by CLI-owned providers.
//!
//! The transport deliberately knows nothing about Claude or Codex messages.
//! It owns only process lifetime, bounded stderr, line framing, timeout, and
//! cancellation. Provider adapters remain responsible for protocol semantics.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::cancel::{wait_cancel, CancelToken};
use crate::error::{HarnessError, Result};

const MAX_STDERR_BYTES: usize = 64 * 1024;

pub struct JsonlProcess {
    child: Child,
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
    stderr: Option<JoinHandle<Vec<u8>>>,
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
            .map_err(|error| HarnessError::Other(format!("could not start `{label}`: {error}")))?;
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
        let stderr = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = MAX_STDERR_BYTES.saturating_sub(bytes.len());
                        if remaining > 0 {
                            bytes.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
            bytes
        });

        Ok(Self {
            child,
            #[cfg(windows)]
            pid,
            #[cfg(windows)]
            tree_owned,
            job,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr: Some(stderr),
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

    pub async fn next(
        &mut self,
        timeout_duration: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<Value>> {
        let Some(line) = self.next_line(timeout_duration, cancel).await? else {
            return Ok(None);
        };
        let value = serde_json::from_str(line.trim()).map_err(|error| HarnessError::Stream {
            kind: "invalid_jsonl".into(),
            message: error.to_string(),
        })?;
        Ok(Some(value))
    }

    pub async fn next_line(
        &mut self,
        timeout_duration: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<String>> {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line);
        let result = tokio::select! {
            result = timeout(timeout_duration, read) => result
                .map_err(|_| HarnessError::StreamIdleTimeout)?,
            _ = wait_cancel(cancel) => return Err(HarnessError::Cancelled),
        };
        let count = result
            .map_err(|error| HarnessError::Other(format!("provider stdout failed: {error}")))?;
        if count == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(&['\r', '\n'][..]).to_string()))
    }

    pub async fn stderr_text(mut self) -> String {
        let bytes = match self.stderr.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => Vec::new(),
        };
        String::from_utf8_lossy(&bytes).trim().to_string()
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
        if let Some(stderr) = self.stderr.take() {
            stderr.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
