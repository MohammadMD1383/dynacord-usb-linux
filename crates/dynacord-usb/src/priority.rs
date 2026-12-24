//! Realtime priority for the USB thread. Nothing is installed or changed permanently.
//!
//! 1. Directly, if the system's limits allow it.
//! 2. From RTKit, the desktop service that also serves PipeWire. It needs no password.
//! 3. On demand, polkit asks for the password once and `chrt` raises this one running thread.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How the USB thread got its priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Realtime {
    None = 0,
    Limits = 1,
    RtKit = 2,
}

impl Realtime {
    pub fn label(code: u32) -> &'static str {
        match code {
            1 => "yes, by system limits",
            2 => "yes, from RTKit",
            _ => "no",
        }
    }
}

/// Raise the calling thread without asking the user for anything.
pub fn acquire_realtime(priority: i32) -> Realtime {
    // After a restart of the stream the thread still has it.
    let policy = unsafe { libc::sched_getscheduler(0) } & !libc::SCHED_RESET_ON_FORK;
    if policy == libc::SCHED_RR {
        return Realtime::RtKit;
    }
    if policy == libc::SCHED_FIFO {
        return Realtime::Limits;
    }
    if crate::usbdevfs::try_enable_realtime_priority(priority) {
        Realtime::Limits
    } else if ask_rtkit() {
        Realtime::RtKit
    } else {
        Realtime::None
    }
}

static RT_THREAD: AtomicI32 = AtomicI32::new(0);

/// The kernel sends SIGXCPU when a realtime thread computes for too long without a pause. Go back
/// to normal priority instead of being killed.
extern "C" fn on_cpu_limit(_sig: libc::c_int) {
    let param = libc::sched_param { sched_priority: 0 };
    unsafe {
        libc::sched_setscheduler(RT_THREAD.load(Ordering::SeqCst), libc::SCHED_OTHER, &param)
    };
}

fn ask_rtkit() -> bool {
    /// RTKit's own upper limits.
    const PRIORITY: &str = "20";
    const MAX_BURST_US: libc::rlim_t = 200_000;

    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    let burst = libc::rlimit {
        rlim_cur: MAX_BURST_US / 2,
        rlim_max: MAX_BURST_US,
    };
    unsafe {
        RT_THREAD.store(tid, Ordering::SeqCst);
        libc::signal(
            libc::SIGXCPU,
            on_cpu_limit as *const () as libc::sighandler_t,
        );
        // RTKit refuses programs that could hang the computer.
        libc::setrlimit(libc::RLIMIT_RTTIME, &burst);
    }
    let child = Command::new("busctl")
        .args(["--system", "--timeout=1", "call"])
        .args([
            "org.freedesktop.RealtimeKit1",
            "/org/freedesktop/RealtimeKit1",
        ])
        .args([
            "org.freedesktop.RealtimeKit1",
            "MakeThreadRealtimeWithPID",
            "ttu",
        ])
        .args([std::process::id().to_string(), tid.to_string()])
        .arg(PRIORITY)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// When to ask for realtime priority if the system does not grant it by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriorityMode {
    /// Only after real dropouts were detected.
    #[default]
    Ask,
    /// As soon as streaming starts.
    Always,
    Never,
}

impl PriorityMode {
    pub fn label(self) -> &'static str {
        match self {
            PriorityMode::Ask => "ask",
            PriorityMode::Always => "always",
            PriorityMode::Never => "never",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        [Self::Ask, Self::Always, Self::Never]
            .into_iter()
            .find(|m| m.label().eq_ignore_ascii_case(s))
    }
}

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Ask (at most once per process) to raise the calling thread. Never blocks: streaming goes on
/// while the password dialog is open, and also if it is cancelled.
pub fn request_for_current_thread(priority: i32, reason: &str) {
    if REQUESTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    eprintln!("[dynacord-usb] {reason}; asking for permission to raise the audio priority");
    let child = Command::new("pkexec")
        .args(["/usr/bin/chrt", "--fifo", "--pid"])
        .arg(priority.to_string())
        .arg(tid.to_string())
        .stdin(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            thread::spawn(move || {
                match c.wait() {
                Ok(st) if st.success() => {
                    eprintln!("[dynacord-usb] Audio priority raised until the driver stops");
                }
                _ => eprintln!(
                    "[dynacord-usb] Audio priority not raised; continuing normally. If it crackles, try a slower preset"
                ),
            }
            });
        }
        Err(e) => eprintln!("[dynacord-usb] Could not run pkexec ({e}); continuing normally"),
    }
}
