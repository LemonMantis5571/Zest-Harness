//! Process-tree kill for commands Zest spawned.
//!
//! `TerminateProcess` on `cmd.exe` leaves its children running. Windows job
//! objects are the kernel's tree: children started after assignment die with
//! the job. Unix already uses a process group.

use std::process::Stdio;

/// Job that owns a spawned command and every child it starts afterwards.
pub struct ProcessJob {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for ProcessJob {}
#[cfg(windows)]
unsafe impl Sync for ProcessJob {}

impl ProcessJob {
    pub fn new() -> Option<Self> {
        #[cfg(windows)]
        {
            windows_job()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    pub fn assign(&self, pid: u32) -> bool {
        #[cfg(windows)]
        {
            assign_pid(self.handle, pid)
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            false
        }
    }

    pub fn terminate(&self) {
        #[cfg(windows)]
        {
            terminate_job(self.handle);
        }
    }
}

impl Drop for ProcessJob {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            close_handle(self.handle);
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Start a console program without a console window of its own.
///
/// The desktop app has no console, so Windows gives each console child it
/// starts a new one, which Windows 11 shows as a Windows Terminal window: a
/// turn that ran `git`, `reg.exe` or an MCP server opened one window each.
/// Every spawn goes through this or [`windows_creation_flags`]; the
/// `every_spawn_hides_its_console_window` test holds the crate to that.
pub trait HideConsoleWindow {
    fn hide_console_window(&mut self) -> &mut Self;
}

impl HideConsoleWindow for std::process::Command {
    fn hide_console_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

impl HideConsoleWindow for tokio::process::Command {
    fn hide_console_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        self.creation_flags(CREATE_NO_WINDOW);
        self
    }
}

/// Flags for a GUI-hosted command that must not flash a console, and that
/// stays suspended until it is in a job — otherwise `cmd` can start `ping`
/// before assignment and that child survives the timeout.
#[cfg(windows)]
pub fn windows_creation_flags() -> u32 {
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    CREATE_NO_WINDOW | CREATE_SUSPENDED
}

#[cfg(windows)]
pub fn resume_process(pid: u32) {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if !valid_handle(snapshot) {
        return;
    }

    let mut entry = unsafe { std::mem::zeroed::<THREADENTRY32>() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut ok = unsafe { Thread32First(snapshot, &mut entry) };
    while ok != 0 {
        if entry.th32OwnerProcessID == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if valid_handle(thread) {
                unsafe {
                    let _ = ResumeThread(thread);
                    let _ = CloseHandle(thread);
                }
            }
        }
        ok = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }
}

/// Whether a process with this id is running. Used to tell a crashed
/// owner's leftovers from a live one's.
pub fn process_is_running(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if !valid_handle(process) {
            return false;
        }
        let mut code = 0u32;
        let ok = unsafe { GetExitCodeProcess(process, &mut code) };
        unsafe {
            let _ = CloseHandle(process);
        }
        ok != 0 && code == STILL_ACTIVE as u32
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

pub fn terminate_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .hide_console_window()
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let process_group = format!("-{pid}");
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &process_group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(windows)]
fn windows_job() -> Option<ProcessJob> {
    use std::mem::size_of;
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if !valid_handle(handle) {
        return None;
    }

    let mut info = unsafe { std::mem::zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        close_handle(handle);
        return None;
    }
    Some(ProcessJob { handle })
}

#[cfg(windows)]
fn assign_pid(job: windows_sys::Win32::Foundation::HANDLE, pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    if !valid_handle(process) {
        return false;
    }
    let ok = unsafe { AssignProcessToJobObject(job, process) };
    unsafe {
        let _ = CloseHandle(process);
    }
    ok != 0
}

#[cfg(windows)]
fn terminate_job(handle: windows_sys::Win32::Foundation::HANDLE) {
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;
    unsafe {
        let _ = TerminateJobObject(handle, 1);
    }
}

#[cfg(windows)]
fn close_handle(handle: windows_sys::Win32::Foundation::HANDLE) {
    use windows_sys::Win32::Foundation::CloseHandle;
    if valid_handle(handle) {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(windows)]
fn valid_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    !handle.is_null() && handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Spawns that never run on Windows, or whose callers set the flags.
    const EXEMPT: &[&str] = &[
        // `bash::shell_command`: every caller applies `windows_creation_flags`.
        "tokio::process::Command::new(\"cmd\")",
        "Command::new(\"sh\")",
        "Command::new(\"kill\")",
        "Command::new(\"open\")",
        "Command::new(\"xdg-open\")",
    ];

    const HIDDEN: &[&str] = &[
        "hide_console_window",
        "creation_flags",
        "prepare_sync_external_command",
        "spawn_command",
        // `codex_models::run_discovery` sets the flags on the command it is given.
        "run_discovery(",
    ];

    /// A spawn's builder ends before the next spawn or the next function.
    fn starts_next_spawn_or_function(line: &str) -> bool {
        let line = line.trim_start();
        let line = line.strip_prefix("pub ").unwrap_or(line);
        let line = line
            .strip_prefix("pub(crate) ")
            .or_else(|| line.strip_prefix("pub(super) "))
            .unwrap_or(line);
        let line = line.strip_prefix("async ").unwrap_or(line);
        line.starts_with("fn ") || line.contains("Command::new(")
    }

    fn production_source(text: &str) -> &str {
        text.find("#[cfg(test)]\nmod tests")
            .map_or(text, |end| &text[..end])
    }

    fn unhidden_spawns(dir: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                unhidden_spawns(&path, found);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".rs") || name.ends_with("_test.rs") || name == "tests.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .unwrap()
                .replace("\r\n", "\n");
            let lines: Vec<&str> = production_source(&text).lines().collect();
            for (index, line) in lines.iter().enumerate() {
                if !line.contains("Command::new(") || line.trim_start().starts_with("//") {
                    continue;
                }
                if EXEMPT.iter().any(|exempt| line.contains(exempt)) {
                    continue;
                }
                let end = (index + 1..lines.len().min(index + 45))
                    .find(|&next| starts_next_spawn_or_function(lines[next]))
                    .unwrap_or_else(|| lines.len().min(index + 45));
                let window = &lines[index..end];
                if !window
                    .iter()
                    .any(|line| HIDDEN.iter().any(|hidden| line.contains(hidden)))
                {
                    found.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
                }
            }
        }
    }

    /// The desktop app runs code from all three crates. A console window that a child opens
    /// takes the foreground, and when it closes Windows activates the next window, which can
    /// be Zest's own.
    #[test]
    fn every_spawn_hides_its_console_window() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        for source in ["core/src", "coordinator/src", "desktop/src"] {
            unhidden_spawns(&crates.join(source), &mut found);
        }
        assert!(
            found.is_empty(),
            "these spawns open a console window from the desktop app; call \
             `.hide_console_window()` on them:\n{}",
            found.join("\n")
        );
    }
}
