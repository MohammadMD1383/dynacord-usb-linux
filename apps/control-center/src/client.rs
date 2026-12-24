//! Talks to the driver's control socket (docs/control_socket.md) from a thread of its own, so that a
//! slow answer never blocks the window.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

pub enum Update {
    /// The driver does not run, or its answer cannot be understood.
    NoDriver,
    Status(Value),
    /// A request of the user failed.
    Failed(String),
    Report(PathBuf),
}

pub enum Request {
    Send(Value),
    SaveReport(PathBuf),
}

const POLL: Duration = Duration::from_millis(50);

fn ask(conn: &mut Option<BufReader<UnixStream>>, request: &Value) -> Option<Value> {
    if conn.is_none() {
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        let stream = UnixStream::connect(dir.join("dynacord-usb/control.sock")).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        *conn = Some(BufReader::new(stream));
    }
    let reader = conn.as_mut()?;
    let mut line = String::new();
    let ok = reader
        .get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .and_then(|()| reader.read_line(&mut line));
    let answer = match ok {
        Ok(n) if n > 0 => serde_json::from_str(&line).ok(),
        _ => None,
    };
    if answer.is_none() {
        *conn = None;
    }
    answer
}

/// Starts the thread. Updates arrive on the returned channel.
pub fn start() -> (mpsc::Sender<Request>, async_channel::Receiver<Update>) {
    let (requests, inbox) = mpsc::channel();
    // Small: if the window is busy, old levels are worth nothing.
    let (updates, outbox) = async_channel::bounded(4);
    thread::spawn(move || {
        let mut conn = None;
        let mut last_event = 0;
        let mut wait = Duration::ZERO;
        loop {
            match inbox.recv_timeout(wait) {
                Ok(Request::Send(value)) => {
                    let failure = match ask(&mut conn, &value) {
                        Some(a) if a["ok"] == true => None,
                        Some(a) => Some(a["error"].as_str().unwrap_or("Unknown error").to_string()),
                        None => Some("The driver does not answer".to_string()),
                    };
                    if let Some(text) = failure {
                        if updates.send_blocking(Update::Failed(text)).is_err() {
                            return;
                        }
                    }
                    wait = Duration::ZERO;
                    continue;
                }
                Ok(Request::SaveReport(path)) => {
                    let text = ask(&mut conn, &json!({ "cmd": "report" }))
                        .and_then(|a| Some(a["text"].as_str()?.to_string()));
                    let update = match text.map(|t| std::fs::write(&path, t)) {
                        Some(Ok(())) => Update::Report(path),
                        Some(Err(e)) => Update::Failed(format!("The report was not saved: {e}")),
                        None => Update::Failed("The driver does not answer".into()),
                    };
                    if updates.send_blocking(update).is_err() {
                        return;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let was_connected = conn.is_some();
            let request = json!({ "cmd": "status", "events_after": last_event });
            let update = match ask(&mut conn, &request) {
                Some(status) => {
                    if !was_connected && last_event > 0 {
                        // Probably a new driver process, which counts its events from the start.
                        // `NoDriver` clears the old ones.
                        last_event = 0;
                        if updates.send_blocking(Update::NoDriver).is_err() {
                            return;
                        }
                        wait = Duration::ZERO;
                        continue;
                    }
                    if let Some(e) = status["events"].as_array().and_then(|e| e.last()) {
                        last_event = e["id"].as_u64().unwrap_or(last_event);
                    }
                    wait = POLL;
                    Update::Status(status)
                }
                None => {
                    wait = Duration::from_secs(1);
                    Update::NoDriver
                }
            };
            if updates.send_blocking(update).is_err() {
                return;
            }
        }
    });
    (requests, outbox)
}
