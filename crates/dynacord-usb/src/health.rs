//! Dated list of everything that went wrong, or that explains a recording later.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Normal operation: connected, recording started, ...
    Info,
    /// Audio was damaged or lost.
    Problem,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub id: u64,
    pub unix_ms: u64,
    pub kind: Kind,
    pub text: String,
}

impl Event {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "unix_ms": self.unix_ms,
            "time": local_time(self.unix_ms / 1000, "%H:%M:%S"),
            "problem": self.kind == Kind::Problem,
            "text": self.text,
        })
    }

    pub fn to_line(&self) -> String {
        format!(
            "{}  {}  {}",
            local_time(self.unix_ms / 1000, "%Y-%m-%d %H:%M:%S"),
            if self.kind == Kind::Problem {
                "PROBLEM"
            } else {
                "info   "
            },
            self.text
        )
    }
}

const KEEP: usize = 500;
const MAX_FILE_BYTES: u64 = 1 << 20;

pub struct EventLog {
    events: Mutex<(u64, VecDeque<Event>)>,
    file: Option<PathBuf>,
}

impl EventLog {
    /// Also appends to `file`, which is kept below 2 MB together with its predecessor.
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            events: Mutex::default(),
            file,
        }
    }

    pub fn add(&self, kind: Kind, text: impl Into<String>) {
        let mut guard = self.events.lock().unwrap();
        guard.0 += 1;
        let event = Event {
            id: guard.0,
            unix_ms: unix_ms(),
            kind,
            text: text.into(),
        };
        let line = event.to_line();
        eprintln!("[dynacord-usb] {}", event.text);
        guard.1.push_back(event);
        if guard.1.len() > KEEP {
            guard.1.pop_front();
        }
        if let Some(path) = &self.file {
            // The log must never disturb the audio, so a full disk is ignored here.
            let _ = append(path, &line);
        }
    }

    pub fn last_id(&self) -> u64 {
        self.events.lock().unwrap().0
    }

    /// Events after `id`, oldest first.
    pub fn since(&self, id: u64) -> Vec<Event> {
        let guard = self.events.lock().unwrap();
        guard.1.iter().filter(|e| e.id > id).cloned().collect()
    }
}

fn append(path: &PathBuf, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
        fs::rename(path, path.with_extension("old.log"))?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

pub fn default_log_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("dynacord-usb").join("health.log"))
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `strftime` in the user's time zone.
pub fn local_time(unix_s: u64, format: &str) -> String {
    let format = std::ffi::CString::new(format).unwrap_or_default();
    let mut buf = [0u8; 64];
    let len = unsafe {
        let t = unix_s as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// "2 h 05 min 09 s", without leading zero units.
pub fn duration_text(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (h, m) {
        (0, 0) => format!("{s} s"),
        (0, _) => format!("{m} min {s:02} s"),
        _ => format!("{h} h {m:02} min {s:02} s"),
    }
}
