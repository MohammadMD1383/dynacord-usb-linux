//! The commands that talk to the running driver.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::health::duration_text;
use crate::service::socket_path;

const NOT_RUNNING: &str =
    "The driver is not running. Start it with: systemctl --user start dynacord-usb.service";

/// One request to the running driver. `Ok(None)` if none is running.
pub fn ask(request: &Value) -> Result<Option<Value>, String> {
    let Some(stream) = socket_path().and_then(|p| UnixStream::connect(p).ok()) else {
        return Ok(None);
    };
    let io = |e: io::Error| format!("No answer from the driver: {e}");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(io)?;
    (&stream)
        .write_all(format!("{request}\n").as_bytes())
        .map_err(io)?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).map_err(io)?;
    let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    if v["ok"] == true {
        Ok(Some(v))
    } else {
        Err(v["error"].as_str().unwrap_or("unknown error").into())
    }
}

/// The status as a few lines of text.
fn status_text(v: &Value) -> String {
    let s = &v["session"];
    let h = &v["health"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let mut out = if s.is_null() {
        format!("{}\n", v["message"].as_str().unwrap_or_default())
    } else {
        format!(
            "{}: {} Hz, {} channels, for {}\n",
            s["device"].as_str().unwrap_or_default(),
            s["rate"],
            s["channels"],
            duration_text(n(&s["seconds"])),
        ) + &match v["message"].as_str() {
            Some("Working") if h["clean"] == true => {
                format!(
                    "Working, no problems for {}\n",
                    duration_text(n(&h["clean_seconds"]))
                )
            }
            Some("Working") => {
                format!(
                    "Working, fine again for {}\n",
                    duration_text(n(&h["clean_seconds"]))
                )
            }
            other => format!("{}\n", other.unwrap_or_default()),
        }
    };
    out += &format!(
        "Health:    {} output dropouts, {} console stops, {} input samples lost, {} USB errors, {} clicks\n",
        h["dropouts"], h["halts"], h["lost_input_samples"], h["usb_errors"], h["clicks"]
    );
    if !s.is_null() {
        out += &format!(
            "Clock:     {}\nRealtime:  {}\n",
            if s["console_clock"] == true {
                "console, no resampling".to_string()
            } else {
                format!(
                    "audio server, console {:+} ppm",
                    s["clock_offset_ppm"].as_i64().unwrap_or(0)
                )
            },
            s["realtime"].as_str().unwrap_or_default(),
        );
        if let Some(ms) = s["latency_ms"].as_f64() {
            out += &format!("Latency:   {ms:.1} ms round trip (calculated, without the console)\n");
        }
    }
    for (dir, label) in [("in", "Inputs: "), ("out", "Outputs:")] {
        out += label;
        for (name, m) in v["channels"][dir]
            .as_array()
            .into_iter()
            .flatten()
            .zip(v["levels"][dir].as_array().into_iter().flatten())
        {
            out += &format!(
                "  {} {:.0} dB{}",
                name.as_str().unwrap_or_default(),
                m["hold_db"].as_f64().unwrap_or(0.0),
                if n(&m["clips"]) > 0 { " CLIPPED" } else { "" }
            );
        }
        out.push('\n');
    }
    let r = &v["recorder"];
    if r["recording"] == true {
        out += &match r["file"].as_str() {
            Some(file) => format!(
                "Recording: {} to {file}\n",
                duration_text(r["seconds"].as_f64().unwrap_or(0.0) as u64)
            ),
            None => "Recording: starts when audio arrives\n".into(),
        };
    } else {
        out += "Recording: off\n";
    }
    if let Some(e) = r["error"].as_str() {
        out += &format!("Recorder:  {e}\n");
    }
    out
}

fn ask_running(request: &Value) -> io::Result<Value> {
    ask(request)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, NOT_RUNNING))
}

pub fn run_status(as_json: bool, watch: bool, stop: &AtomicBool) -> io::Result<()> {
    let mut seen = 0;
    loop {
        let v = ask_running(&json!({ "cmd": "status", "events_after": seen }))?;
        let events = v["events"].as_array().map_or(&[][..], |e| e);
        if as_json {
            println!("{v}");
        } else {
            if watch {
                print!("\x1b[H\x1b[2J");
            }
            print!("{}", status_text(&v));
            let shown = events.len().saturating_sub(10);
            if events.len() > shown {
                println!("\nLast events:");
            }
            for e in &events[shown..] {
                println!(
                    "  {}  {}{}",
                    e["time"].as_str().unwrap_or_default(),
                    if e["problem"] == true {
                        "PROBLEM: "
                    } else {
                        ""
                    },
                    e["text"].as_str().unwrap_or_default()
                );
            }
        }
        if as_json {
            seen = events.last().and_then(|e| e["id"].as_u64()).unwrap_or(seen);
        }
        if !watch || stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        io::stdout().flush()?;
        thread::sleep(Duration::from_millis(500));
    }
}

pub fn run_record(on: bool) -> io::Result<()> {
    let v = ask_running(&json!({ "cmd": "record", "on": on }))?;
    match v["recorder"]["file"].as_str() {
        Some(file) if on => println!("Recording to {file}"),
        None if on => println!("Recording starts when audio arrives from the console"),
        _ => println!("Recording stopped"),
    }
    Ok(())
}

pub fn run_mark(name: &str) -> io::Result<()> {
    ask_running(&json!({ "cmd": "mark", "name": name })).map(|_| println!("Marker set"))
}

pub fn run_fault(kind: &str, n: u32) -> io::Result<()> {
    ask_running(&json!({ "cmd": "fault", "kind": kind, "n": n })).map(|_| ())
}

pub fn run_report(file: Option<&Path>) -> io::Result<()> {
    let v = ask_running(&json!({ "cmd": "report" }))?;
    let text = v["text"].as_str().unwrap_or_default();
    match file {
        Some(f) => {
            std::fs::write(f, text)?;
            println!("Saved to {}", f.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}
