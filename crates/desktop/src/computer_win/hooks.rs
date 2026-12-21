//! Low-level `WH_KEYBOARD_LL` + `WH_MOUSE_LL` monitor thread, 1:1 port of
//! `freefall/clients/windows/src/win/monitor.rs`.
//!
//! Ignores all agent-injected input (`dwExtraInfo == EVENT_TAG`), trips the
//! kill switch on Esc pressed twice within 1 second, and records real user
//! input counts + idle timestamps for live typing-watch and takeover recovery.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
};
use zest_core::computer::{EVENT_TAG, InputArbiter};

const VK_ESCAPE: u32 = 0x1B;

static ARBITER: OnceLock<Mutex<InputArbiter>> = OnceLock::new();
static USER_INPUT: AtomicU64 = AtomicU64::new(0);
static LAST_USER_MS: AtomicU64 = AtomicU64::new(0);
static KILL_TRIPPED: AtomicBool = AtomicBool::new(false);
static LOST: AtomicBool = AtomicBool::new(false);
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn arbiter() -> &'static Mutex<InputArbiter> {
    ARBITER.get_or_init(|| Mutex::new(InputArbiter::default()))
}

fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn user_input_count() -> u64 {
    if LOST.load(Ordering::SeqCst) {
        return u64::MAX;
    }
    USER_INPUT.load(Ordering::SeqCst)
}

pub fn kill_triggered() -> bool {
    KILL_TRIPPED.load(Ordering::SeqCst) || LOST.load(Ordering::SeqCst)
}

pub fn user_idle_secs() -> f64 {
    let last = LAST_USER_MS.load(Ordering::SeqCst);
    if last == 0 {
        return 999.0;
    }
    let cur = now_ms();
    cur.saturating_sub(last) as f64 / 1000.0
}

pub fn reset_kill() {
    KILL_TRIPPED.store(false, Ordering::SeqCst);
    LOST.store(false, Ordering::SeqCst);
    if let Ok(mut arb) = arbiter().lock() {
        arb.kill.reset();
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if k.dwExtraInfo != EVENT_TAG {
                let is_esc = k.vkCode == VK_ESCAPE;
                USER_INPUT.fetch_add(1, Ordering::SeqCst);
                LAST_USER_MS.store(now_ms(), Ordering::SeqCst);
                if let Ok(mut arb) = arbiter().lock() {
                    if arb.observe(k.dwExtraInfo, is_esc, Instant::now()) {
                        KILL_TRIPPED.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = wparam.0 as u32;
        if matches!(
            msg,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
        ) {
            let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if m.dwExtraInfo != EVENT_TAG {
                USER_INPUT.fetch_add(1, Ordering::SeqCst);
                LAST_USER_MS.store(now_ms(), Ordering::SeqCst);
                if let Ok(mut arb) = arbiter().lock() {
                    arb.observe(m.dwExtraInfo, false, Instant::now());
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct InputMonitor {
    thread_id: u32,
}

impl InputMonitor {
    pub fn start() -> Result<Self, String> {
        reset_kill();
        let _ = EPOCH.get_or_init(Instant::now);
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        std::thread::Builder::new()
            .name("zest-computer-hooks".into())
            .spawn(move || unsafe {
                let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
                let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
                let (kb, ms) = match (kb, ms) {
                    (Ok(kb), Ok(ms)) => (kb, ms),
                    (kb, ms) => {
                        if let Ok(h) = kb {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        if let Ok(h) = ms {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        let _ = ready_tx
                            .send(Err("monitor: cannot install low-level input hooks".into()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                let mut msg = MSG::default();
                loop {
                    let r = GetMessageW(&mut msg, None, 0, 0).0;
                    if r == 0 {
                        break;
                    }
                    if r == -1 {
                        LOST.store(true, Ordering::SeqCst);
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(kb);
                let _ = UnhookWindowsHookEx(ms);
            })
            .map_err(|e| format!("monitor: {e}"))?;

        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "monitor: hook thread did not start")??;
        Ok(Self { thread_id })
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}
