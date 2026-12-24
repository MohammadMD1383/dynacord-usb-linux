//! On-demand realtime priority. Nothing is installed or changed permanently: when the driver needs
//! it, polkit asks for the password once and `chrt` raises this one running thread.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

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
