//! State of the running driver, and the private socket through which the command line and the
//! control center read and change it.
//!
//! Protocol: one JSON object per line in each direction. Every request has a `cmd`; every answer has
//! `ok`, and `error` if that is false. See `docs/control_socket.md`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dynacord_proto::{CAPTURE_CHANNEL_NAMES, PLAYBACK_CHANNEL_NAMES};
use serde_json::{json, Value};

use crate::engine::{Levels, StreamQueues};
use crate::health::{EventLog, Kind};
use crate::priority::{watch_cpu_limit, Realtime};
use crate::recorder::Recorder;
use crate::settings::Settings;
use crate::virtual_usb;

/// How often levels and counters are collected.
const TICK: Duration = Duration::from_millis(33);
const MAX_CLIENTS: usize = 16;
const MAX_REQUEST_BYTES: u64 = 4096;
/// Problems of the same kind within this time become one entry in the log.
const GROUP: Duration = Duration::from_secs(1);

/// Level of one channel with the usual meter behaviour: jumps up, falls slowly.
#[derive(Clone, Copy)]
struct Meter {
    db: f32,
    hold_db: f32,
    hold_until: Option<Instant>,
    clips: u64,
}

const FLOOR_DB: f32 = -90.0;

impl Default for Meter {
    fn default() -> Self {
        Self {
            db: FLOOR_DB,
            hold_db: FLOOR_DB,
            hold_until: None,
            clips: 0,
        }
    }
}

impl Meter {
    fn update(&mut self, peak: u32, clips: u32, dt: f32, now: Instant) {
        let db = if peak == 0 {
            FLOOR_DB
        } else {
            (20.0 * (peak as f32 / 2f32.powi(31)).log10()).max(FLOOR_DB)
        };
        self.db = db.max(self.db - 24.0 * dt).max(FLOOR_DB);
        if db >= self.hold_db || self.hold_until.map_or(true, |t| now >= t) {
            self.hold_db = self.db;
            self.hold_until = Some(now + Duration::from_millis(1500));
        }
        self.clips += clips as u64;
    }

    fn to_json(self) -> Value {
        let round = |v: f32| (v * 10.0).round() / 10.0;
        json!({ "db": round(self.db), "hold_db": round(self.hold_db), "clips": self.clips })
    }
}

/// Everything that is counted over the whole run, across reconnects.
#[derive(Clone, Copy, Default, PartialEq)]
struct Counters {
    /// The computer was too late for the USB playback.
    dropouts: u64,
    /// The console stopped by itself.
    halts: u64,
    capture_lost: u64,
    usb_errors: u64,
    clicks: u64,
    /// The audio server was late or an app paused; both look the same from here.
    playback_rebuffers: u64,
    capture_rebuffers: u64,
}

impl Counters {
    fn read(q: &StreamQueues) -> Self {
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let s = &q.stats;
        Self {
            dropouts: get(&s.dropouts),
            halts: get(&s.halts),
            capture_lost: get(&s.capture_lost),
            usb_errors: get(&s.capture_urb_errors) + get(&s.playback_urb_errors),
            clicks: get(&s.clicks),
            playback_rebuffers: get(&s.playback_rebuffers),
            capture_rebuffers: get(&s.capture_rebuffers),
        }
    }

    fn zip(self, o: Self, f: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            dropouts: f(self.dropouts, o.dropouts),
            halts: f(self.halts, o.halts),
            capture_lost: f(self.capture_lost, o.capture_lost),
            usb_errors: f(self.usb_errors, o.usb_errors),
            clicks: f(self.clicks, o.clicks),
            playback_rebuffers: f(self.playback_rebuffers, o.playback_rebuffers),
            capture_rebuffers: f(self.capture_rebuffers, o.capture_rebuffers),
        }
    }
}

struct Session {
    queues: Arc<StreamQueues>,
    device: String,
    rate: u32,
    channels: usize,
    started: Instant,
    seen: Counters,
    was_driving: bool,
    /// The console has sent something, so the connection works.
    connected: bool,
    /// Frames received and sent so far, and when each last increased.
    progress: [(u64, Instant); 2],
}

/// After this time without a single sample something is wrong, whatever the reason is.
const SILENT: Duration = Duration::from_millis(1500);
/// The same for the start, which can take a while.
const SILENT_START: Duration = Duration::from_secs(4);

impl Session {
    /// Why there is no sound although the console is connected.
    fn trouble(&self, now: Instant) -> Option<&'static str> {
        let [input, output] = self.progress;
        let limit = if self.connected { SILENT } else { SILENT_START };
        if now.saturating_duration_since(input.1) >= limit {
            Some("The console sends no sound. If this goes on, switch it off and on")
        } else if now.saturating_duration_since(output.1) >= limit {
            Some("The console takes no sound. If this goes on, switch it off and on")
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Inner {
    session: Option<Session>,
    totals: Counters,
    meters: [[Meter; 4]; 2],
    /// Not yet logged problems and when to log them.
    pending: Counters,
    log_at: Option<Instant>,
    last_problem: Option<Instant>,
    clean_since: Option<Instant>,
    message: String,
    /// The error that ended the last session, if that one brought no audio at all.
    failing: Option<String>,
    /// Why there is no PipeWire.
    no_audio_server: Option<String>,
    /// What [`Service::trouble`] said last.
    trouble: Option<String>,
}

impl Inner {
    /// What keeps the sound from working right now.
    fn find_trouble(&self, now: Instant) -> Option<String> {
        let s = self.session.as_ref()?;
        s.trouble(now).map(str::to_string).or_else(|| {
            let why = self.no_audio_server.as_ref()?;
            Some(format!(
                "PipeWire is not available, so programs have no sound ({why}). The recorder works"
            ))
        })
    }
}

pub struct Service {
    pub log: Arc<EventLog>,
    pub recorder: Recorder,
    settings: Mutex<Settings>,
    inner: Mutex<Inner>,
    /// Ends the current session: the settings changed or the driver stops.
    pub interrupt: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    clients: AtomicUsize,
}

impl Service {
    pub fn start(
        settings: Settings,
        log: EventLog,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Arc<Self>> {
        let log = Arc::new(log);
        let recorder = Recorder::start(settings.recorder(), Arc::clone(&log))?;
        let service = Arc::new(Self {
            log,
            recorder,
            settings: Mutex::new(settings),
            inner: Mutex::new(Inner {
                message: "Starting".into(),
                ..Default::default()
            }),
            interrupt: Arc::new(AtomicBool::new(false)),
            stop,
            clients: AtomicUsize::new(0),
        });
        let s = Arc::clone(&service);
        thread::Builder::new()
            .name("dynacord-status".into())
            .spawn(move || {
                let mut last = Instant::now();
                let mut next_check = last;
                while !s.stop.load(Ordering::Relaxed) {
                    thread::sleep(TICK);
                    let now = Instant::now();
                    s.collect(now, now - last);
                    last = now;
                    if now >= next_check {
                        next_check = now + Duration::from_secs(1);
                        s.check_priority();
                    }
                }
                s.interrupt.store(true, Ordering::Release);
            })?;
        Ok(service)
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    pub fn set_message(&self, text: impl Into<String>) {
        self.inner.lock().unwrap().message = text.into();
    }

    pub fn session_started(
        &self,
        queues: &Arc<StreamQueues>,
        device: &str,
        rate: u32,
        channels: usize,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.clean_since = Some(now);
        inner.session = Some(Session {
            queues: Arc::clone(queues),
            device: device.into(),
            rate,
            channels,
            started: now,
            seen: Counters::default(),
            was_driving: false,
            connected: false,
            progress: [(0, now); 2],
        });
    }

    /// `None` = connected, otherwise the reason why not.
    pub fn set_audio_server(&self, error: Option<String>) {
        self.inner.lock().unwrap().no_audio_server = error;
    }

    fn check_priority(&self) {
        let Some(usb_thread) = watch_cpu_limit() else {
            return;
        };
        if usb_thread {
            if let Some(s) = &self.inner.lock().unwrap().session {
                s.queues.realtime.store(0, Ordering::Relaxed);
            }
        }
        self.log.add(
            Kind::Problem,
            "The computer was blocked for a moment, so the sound has no priority until the driver is restarted",
        );
    }

    pub fn session_ended(&self, reason: Result<bool, String>) {
        self.collect(Instant::now(), Duration::ZERO);
        let mut inner = self.inner.lock().unwrap();
        inner.log_at = inner.log_at.map(|_| Instant::now());
        self.log_pending(&mut inner, Instant::now());
        let started = inner.session.take().is_some_and(|s| s.progress[0].0 > 0);
        inner.trouble = None;
        inner.meters.iter_mut().flatten().for_each(|m| {
            *m = Meter {
                clips: m.clips,
                ..Default::default()
            }
        });
        inner.message = match &reason {
            Ok(true) => "The console was disconnected".into(),
            Ok(false) => "Stopped".into(),
            Err(e) => e.clone(),
        };
        let text = inner.message.clone();
        // The driver tries again every second, so list an error that stays only once.
        let failing = (!started && reason.is_err()).then(|| text.clone());
        let known = failing.is_some() && inner.failing == failing;
        inner.failing = failing;
        drop(inner);
        if !known && !matches!(reason, Ok(false)) {
            self.log.add(Kind::Problem, text);
        }
    }

    fn collect(&self, now: Instant, dt: Duration) {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        let Some(s) = &mut inner.session else {
            return;
        };
        for (meters, levels) in inner.meters.iter_mut().zip(&s.queues.levels) {
            for (c, m) in meters.iter_mut().enumerate() {
                let Levels { peak, clips } = levels;
                let peak = peak[c].swap(0, Ordering::Relaxed);
                let clips = clips[c].swap(0, Ordering::Relaxed);
                m.update(peak, clips, dt.as_secs_f32(), now);
            }
        }
        let st = &s.queues.stats;
        for (p, frames) in s
            .progress
            .iter_mut()
            .zip([&st.capture_frames, &st.playback_frames])
        {
            let frames = frames.load(Ordering::Relaxed);
            if frames != p.0 {
                *p = (frames, now);
            }
        }
        if !s.connected && s.progress[0].0 > 0 {
            s.connected = true;
            let text = format!("Connected: {}, {} Hz", s.device, s.rate);
            self.log.add(Kind::Info, text);
        }
        let driving = s.queues.console_driving.load(Ordering::Relaxed);
        if driving != s.was_driving {
            s.was_driving = driving;
            self.log.add(
                Kind::Info,
                if driving {
                    "The console is now the clock: no resampling"
                } else {
                    "Another clock leads: audio is resampled to follow it"
                },
            );
        }

        let current = Counters::read(&s.queues);
        let new = current.zip(s.seen, |a, b| a.saturating_sub(b));
        s.seen = current;
        inner.totals = inner.totals.zip(new, |a, b| a + b);
        // The audio server's waits are only counted: an app that pauses causes them too. While the
        // console is the clock, a wait at the input means that the apps missed a block.
        let audible = Counters {
            playback_rebuffers: 0,
            capture_rebuffers: if driving { new.capture_rebuffers } else { 0 },
            ..new
        };
        if audible != Counters::default() {
            inner.pending = inner.pending.zip(audible, |a, b| a + b);
            inner.log_at.get_or_insert(now + GROUP);
            // Repaired clicks are harmless; everything else was audible.
            if audible.dropouts + audible.halts + audible.capture_lost + audible.usb_errors > 0 {
                inner.last_problem = Some(now);
                inner.clean_since = Some(now);
            }
        }
        self.log_pending(inner, now);
        let trouble = inner.find_trouble(now);
        if trouble.is_some() {
            inner.clean_since = Some(now);
        }
        if trouble != inner.trouble {
            match &trouble {
                Some(text) => self.log.add(Kind::Problem, text.clone()),
                None => self.log.add(Kind::Info, "The sound works again"),
            }
            inner.trouble = trouble;
        }
    }

    fn log_pending(&self, inner: &mut Inner, now: Instant) {
        if !inner.log_at.is_some_and(|t| now >= t) {
            return;
        }
        inner.log_at = None;
        let rate = inner.session.as_ref().map_or(48_000, |s| s.rate);
        let p = std::mem::take(&mut inner.pending);
        if p.dropouts > 0 {
            self.log.add(
                Kind::Problem,
                format!(
                    "Output dropout: the computer was too busy ({}x)",
                    p.dropouts
                ),
            );
        }
        if p.halts > 0 {
            self.log.add(
                Kind::Problem,
                format!(
                    "The console stopped, probably because audio reached it too late, and was started again ({}x)",
                    p.halts
                ),
            );
        }
        if p.capture_lost > 0 {
            self.log.add(
                Kind::Problem,
                format!(
                    "Input lost: {:.1} ms ({} samples)",
                    p.capture_lost as f64 * 1000.0 / rate as f64,
                    p.capture_lost
                ),
            );
        }
        if p.usb_errors > 0 {
            self.log.add(
                Kind::Problem,
                format!("{} USB transfers failed", p.usb_errors),
            );
        }
        if p.capture_rebuffers > 0 {
            self.log.add(
                Kind::Info,
                format!(
                    "An application was too slow or has just started ({} blocks missed)",
                    p.capture_rebuffers
                ),
            );
        }
        if p.clicks > 0 {
            let done = if self.settings.lock().unwrap().repair {
                "repaired"
            } else {
                "found, repair is off"
            };
            self.log.add(
                Kind::Info,
                format!("{} clicks from the console {done}", p.clicks),
            );
        }
    }

    pub fn status(&self) -> Value {
        let settings = self.settings();
        let recorder = self.recorder.to_json();
        let inner = self.inner.lock().unwrap();
        let t = inner.totals;
        let problems = t.dropouts + t.halts + t.capture_lost.min(1) + t.usb_errors;
        let mut v = json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "state": "waiting",
            "message": inner.message,
            "virtual": virtual_usb::installed().is_some(),
            "health": {
                "dropouts": t.dropouts,
                "halts": t.halts,
                "lost_input_samples": t.capture_lost,
                "usb_errors": t.usb_errors,
                "clicks": t.clicks,
                "playback_waits": t.playback_rebuffers,
                "capture_waits": t.capture_rebuffers,
                "clean": problems == 0,
                "clean_seconds": inner.clean_since.map_or(0, |t| t.elapsed().as_secs()),
            },
            "levels": {
                "in": inner.meters[0].map(Meter::to_json),
                "out": inner.meters[1].map(Meter::to_json),
            },
            "channels": { "in": CAPTURE_CHANNEL_NAMES, "out": PLAYBACK_CHANNEL_NAMES },
            "recorder": recorder,
            "settings": settings.to_json(),
        });
        if let Some(s) = &inner.session {
            let q = &s.queues;
            let driving = q.console_driving.load(Ordering::Relaxed);
            v["state"] = "streaming".into();
            v["message"] = match &inner.trouble {
                Some(text) => text.as_str(),
                None if s.connected => "Working",
                None => "Connecting",
            }
            .into();
            v["trouble"] = inner.trouble.clone().into();
            v["session"] = json!({
                "device": s.device,
                "rate": s.rate,
                "channels": s.channels,
                "seconds": s.started.elapsed().as_secs(),
                "realtime": Realtime::label(q.realtime.load(Ordering::Relaxed)),
                "console_clock": driving,
                "clock_offset_ppm": q.stats.capture_ppm.load(Ordering::Relaxed) as i64,
                "block": q.backend_block.load(Ordering::Relaxed),
                "latency_ms": q
                    .latency()
                    .map(|l| (l.round_trip() as f64 * 10_000.0 / s.rate as f64).round() / 10.0),
            });
        }
        v
    }

    /// Text for people, also attached to problem reports.
    pub fn report(&self) -> String {
        let s = self.status();
        let mut out = format!(
            "dynacord-usb {}\n{}\n\nStatus\n{}\n\nEvents\n",
            env!("CARGO_PKG_VERSION"),
            crate::health::local_time(crate::health::unix_ms() / 1000, "%Y-%m-%d %H:%M:%S %Z"),
            serde_json::to_string_pretty(&s).unwrap_or_default(),
        );
        for e in self.log.since(0) {
            out += &e.to_line();
            out.push('\n');
        }
        out += "\nUSB devices from Dynacord\n";
        for d in crate::usbdevfs::list_vendor_devices() {
            out += &d;
            out.push('\n');
        }
        out
    }

    /// Change one setting, save it, and restart the stream if it needs that.
    fn set(&self, key: &str, value: &str) -> Result<Value, String> {
        let old = self.settings();
        let mut new = old.clone();
        new.set(key, value)?;
        if new == old {
            return Ok(json!({ "ok": true, "restarted": false }));
        }
        let restart = new.stream_differs(&old);
        if restart && self.recorder.is_recording() {
            return Err("Stop the recording first: this setting interrupts the audio".into());
        }
        // Options given on the command line are not saved along with this.
        let mut saved = Settings::load();
        saved.set(key, value)?;
        saved.save().map_err(|e| format!("Could not save: {e}"))?;
        *self.settings.lock().unwrap() = new.clone();
        if new.recorder() != old.recorder() {
            self.recorder.configure(new.recorder());
        }
        if new.record_auto && !old.record_auto && self.inner.lock().unwrap().session.is_some() {
            self.recorder.set_recording(true)?;
        }
        if restart {
            self.log
                .add(Kind::Info, format!("Setting changed: {key} = {value}"));
            self.interrupt.store(true, Ordering::Release);
        }
        Ok(json!({ "ok": true, "restarted": restart }))
    }

    fn handle(&self, req: &Value) -> Result<Value, String> {
        let text = |k: &str| req[k].as_str().unwrap_or_default();
        let done = Ok(json!({ "ok": true }));
        match text("cmd") {
            "status" => {
                let mut v = self.status();
                let after = req["events_after"].as_u64().unwrap_or(0);
                v["events"] = self.log.since(after).iter().map(|e| e.to_json()).collect();
                Ok(v)
            }
            "set" => self.set(text("key"), text("value")),
            "record" => {
                let on = req["on"].as_bool().ok_or("'on' must be true or false")?;
                self.recorder.set_recording(on)?;
                self.remember_recording(on);
                Ok(json!({ "ok": true, "recorder": self.recorder.to_json() }))
            }
            "mark" => {
                if !self.recorder.is_recording() {
                    return Err("Nothing is being recorded".into());
                }
                self.recorder.mark(text("name").chars().take(100).collect());
                done
            }
            "clear" => {
                let mut inner = self.inner.lock().unwrap();
                inner.totals = Counters::default();
                inner.clean_since = Some(Instant::now());
                inner.meters.iter_mut().flatten().for_each(|m| m.clips = 0);
                done
            }
            "report" => Ok(json!({ "ok": true, "text": self.report() })),
            "fault" => {
                let console =
                    virtual_usb::installed().ok_or("Only the virtual console has faults")?;
                let f = &console.faults;
                let n = req["n"].as_u64().unwrap_or(0) as u32;
                let switch = match text("kind") {
                    "stop-input" => Some(&f.stop_input),
                    "halt" => Some(&f.halt),
                    _ => None,
                };
                if let Some(s) = switch {
                    s.store(true, Ordering::Relaxed);
                    return done;
                }
                let refuse = match text("kind") {
                    "busy" => libc::EBUSY,
                    "no-answer" => libc::ETIMEDOUT,
                    "no-bandwidth" => libc::ENOSPC,
                    _ => 0,
                };
                if refuse != 0 {
                    f.fail_setup_errno.store(refuse as u32, Ordering::Relaxed);
                    f.fail_setup.store(n, Ordering::Relaxed);
                    return done;
                }
                let which = match text("kind") {
                    "unplug" => &f.unplug_ms,
                    "lose-input" => &f.lose_capture_blocks,
                    "lose-feedback" => &f.lose_feedback_every,
                    "stale-byte" => &f.stale_byte_every,
                    "fail-transfers" => &f.fail_capture_urbs,
                    other => return Err(format!("Unknown fault '{other}'")),
                };
                which.store(n, Ordering::Relaxed);
                done
            }
            other => Err(format!("Unknown command '{other}'")),
        }
    }

    /// Note outside of this process that a recording was started by hand.
    fn remember_recording(&self, on: bool) {
        let Some(path) = resume_path() else { return };
        // Best effort: without it a recording is only not resumed after a crash.
        let _ = match on {
            true => std::fs::write(path, ""),
            false => std::fs::remove_file(path),
        };
    }

    /// The driver starts. If it crashed during a recording, go on with that.
    pub fn resume_recording(&self) {
        if resume_path().is_some_and(|p| p.exists()) {
            self.log.add(
                Kind::Problem,
                "The driver stopped unexpectedly: the recording goes on in a new file",
            );
            let _ = self.recorder.set_recording(true);
        }
    }

    /// The driver ends in the normal way.
    pub fn shut_down(&self) {
        self.recorder.shut_down();
        self.remember_recording(false);
    }

    /// Accept clients until the driver stops.
    pub fn listen(self: &Arc<Self>) -> io::Result<SocketGuard> {
        let path = socket_path().ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
        if UnixStream::connect(&path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "The driver is already running, usually as the background service. Use that one, or stop it first: systemctl --user stop dynacord-usb",
            ));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let service = Arc::clone(self);
        thread::Builder::new()
            .name("dynacord-socket".into())
            .spawn(move || {
                for client in listener.incoming().flatten() {
                    if service.clients.fetch_add(1, Ordering::AcqRel) >= MAX_CLIENTS {
                        service.clients.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    let s = Arc::clone(&service);
                    let spawned =
                        thread::Builder::new()
                            .name("dynacord-client".into())
                            .spawn(move || {
                                let _ = s.serve(client);
                                s.clients.fetch_sub(1, Ordering::AcqRel);
                            });
                    if spawned.is_err() {
                        service.clients.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            })?;
        Ok(SocketGuard(path))
    }

    fn serve(&self, stream: UnixStream) -> io::Result<()> {
        if !same_user(&stream) {
            return Ok(());
        }
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            let n = reader
                .by_ref()
                .take(MAX_REQUEST_BYTES)
                .read_line(&mut line)?;
            if n == 0 || !line.ends_with('\n') {
                return Ok(());
            }
            let answer = serde_json::from_str::<Value>(&line)
                .map_err(|e| format!("Not valid JSON: {e}"))
                .and_then(|req| self.handle(&req))
                .unwrap_or_else(|e| json!({ "ok": false, "error": e }));
            writer.write_all(format!("{answer}\n").as_bytes())?;
        }
    }
}

/// The socket lies in a private folder; this also refuses other users who got hold of it.
fn same_user(stream: &UnixStream) -> bool {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    rc == 0 && (cred.uid == unsafe { libc::geteuid() } || cred.uid == 0)
}

pub struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn socket_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(dir).join("dynacord-usb").join("control.sock"))
}

fn resume_path() -> Option<PathBuf> {
    socket_path().map(|p| p.with_file_name("recording"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_problems_over_the_socket() {
        let stop = Arc::new(AtomicBool::new(false));
        let settings = Settings {
            record_dir: Some("/proc/no-such-folder".into()),
            ..Default::default()
        };
        let service = Service::start(settings, EventLog::new(None), Arc::clone(&stop)).unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        let s = Arc::clone(&service);
        let t = thread::spawn(move || s.serve(server));
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut ask = |line: &str| -> Value {
            (&client).write_all(format!("{line}\n").as_bytes()).unwrap();
            let mut answer = String::new();
            reader.read_line(&mut answer).unwrap();
            serde_json::from_str(&answer).unwrap()
        };

        assert_eq!(ask("not json")["ok"], false);
        assert_eq!(ask(r#"{"cmd":"format-disk"}"#)["ok"], false);
        assert_eq!(
            ask(r#"{"cmd":"set","key":"rate","value":"12"}"#)["ok"],
            false
        );
        assert_eq!(ask(r#"{"cmd":"mark","name":"x"}"#)["ok"], false);
        assert_eq!(ask(r#"{"cmd":"record","on":true}"#)["ok"], false);
        assert_eq!(ask(r#"{"cmd":"status"}"#)["state"], "waiting");

        let queues = StreamQueues::new();
        service.session_started(&queues, "Test", 48_000, 4);
        queues.stats.dropouts.fetch_add(2, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(100));
        queues.stats.dropouts.fetch_add(3, Ordering::Relaxed);
        queues.levels[0].peak[1].store(1 << 30, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(100));
        let v = ask(r#"{"cmd":"status"}"#);
        assert_eq!(v["health"]["dropouts"], 5);
        assert_eq!(v["health"]["clean"], false);
        let db = v["levels"]["in"][1]["hold_db"].as_f64().unwrap();
        assert!((-6.1..=-6.0).contains(&db), "{db}");
        thread::sleep(GROUP);
        let v = ask(r#"{"cmd":"status","events_after":0}"#);
        let texts: Vec<_> = v["events"].as_array().unwrap().iter().collect();
        let dropouts: Vec<_> = texts
            .iter()
            .filter(|e| e["text"].as_str().unwrap().contains("(5x)"))
            .collect();
        assert_eq!(dropouts.len(), 1, "{texts:?}");
        assert_eq!(ask(r#"{"cmd":"clear"}"#)["ok"], true);
        assert_eq!(ask(r#"{"cmd":"status"}"#)["health"]["dropouts"], 0);

        // A client that never ends its line is dropped.
        let _ = (&client).write_all(&[b'x'; MAX_REQUEST_BYTES as usize + 1]);
        assert!(t.join().unwrap().is_ok());
        stop.store(true, Ordering::Relaxed);
    }
}
