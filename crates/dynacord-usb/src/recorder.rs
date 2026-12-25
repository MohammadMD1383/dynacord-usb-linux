//! Safety recorder: writes the console's inputs to disk inside the driver, before any audio server or
//! recording app is involved. It also remembers the last seconds before "record" was pressed.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::health::{duration_text, local_time, unix_ms, EventLog, Kind};
use crate::tap::{Event, Note, Tap};
use crate::wav::{pack, PackedFrame, WavWriter};

const CHECKPOINT: Duration = Duration::from_secs(2);
/// Recording ends when the disk has less than this left.
const MIN_FREE_BYTES: u64 = 200 << 20;
/// Interruptions up to this length become silence. After a longer one a new file begins: the
/// console may have been off for days.
const LONGEST_GAP: Duration = Duration::from_secs(30);
/// The newest audio waits this long in memory, because lost input is only noticed later.
const HOLD: Duration = Duration::from_secs(1);
/// Kept in memory in any case, for a recording that has to go on in another folder.
const MIN_PREROLL_S: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderConfig {
    pub dir: PathBuf,
    pub preroll_s: u32,
    /// Start a new file after this many minutes (0 = one file).
    pub split_min: u32,
    /// Recording starts by itself, so nobody may be there to notice a problem.
    pub auto: bool,
}

#[derive(Default)]
struct Control {
    want: bool,
    markers: Vec<String>,
    config: Option<RecorderConfig>,
    /// Published by the recorder thread.
    status: Status,
    /// Increased whenever the thread has taken over all requests.
    round: u64,
}

#[derive(Default, Clone)]
struct Status {
    recording: bool,
    file: Option<PathBuf>,
    seconds: f64,
    lost: u64,
    markers: usize,
    free_bytes: u64,
    min_free: u64,
    bytes_per_s: u64,
    error: Option<String>,
}

struct Shared {
    ctl: Mutex<Control>,
    changed: Condvar,
    stop: AtomicBool,
}

pub struct Recorder {
    /// The USB thread writes the captured audio here.
    pub tap: Arc<Tap>,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Recorder {
    pub fn start(config: RecorderConfig, log: Arc<EventLog>) -> io::Result<Self> {
        let tap = Arc::new(Tap::new());
        let shared = Arc::new(Shared {
            ctl: Mutex::default(),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let mut worker = Worker {
            tap: Arc::clone(&tap),
            shared: Arc::clone(&shared),
            log,
            config,
            rate: 48_000,
            channels: 4,
            want: false,
            preroll: VecDeque::new(),
            notes: Vec::new(),
            take: None,
            go_on: false,
            avoid: Vec::new(),
            last_audio: Instant::now(),
            free_bytes: 0,
            min_free: MIN_FREE_BYTES,
            error: None,
            next_disk_check: Instant::now(),
        };
        let thread = thread::Builder::new()
            .name("dynacord-rec".into())
            .spawn(move || worker.run())?;
        Ok(Self {
            tap,
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Hand a request to the thread and wait until it has been taken over.
    fn request(&self, f: impl FnOnce(&mut Control)) {
        let mut ctl = self.shared.ctl.lock().unwrap();
        f(&mut ctl);
        let round = ctl.round;
        // The request may arrive in the middle of a round, so wait for the end of the next one.
        let _ = self
            .shared
            .changed
            .wait_timeout_while(ctl, Duration::from_secs(3), |c| c.round < round + 2)
            .unwrap();
    }

    /// The file is created when the first audio arrives.
    pub fn set_recording(&self, on: bool) -> Result<(), String> {
        self.request(|c| c.want = on);
        let ctl = self.shared.ctl.lock().unwrap();
        match &ctl.status.error {
            Some(e) if on && !ctl.status.recording => Err(e.clone()),
            _ => Ok(()),
        }
    }

    pub fn mark(&self, name: String) {
        self.request(|c| c.markers.push(name));
    }

    pub fn configure(&self, config: RecorderConfig) {
        self.request(|c| c.config = Some(config));
    }

    /// Write out and close a running recording. Nothing is recorded afterwards.
    pub fn shut_down(&self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }

    pub fn is_recording(&self) -> bool {
        let ctl = self.shared.ctl.lock().unwrap();
        ctl.want || ctl.status.recording
    }

    pub fn to_json(&self) -> Value {
        let s = self.shared.ctl.lock().unwrap().status.clone();
        json!({
            "recording": s.recording,
            "file": s.file.map(|f| f.display().to_string()),
            "seconds": s.seconds,
            "lost": s.lost,
            "markers": s.markers,
            "free_bytes": s.free_bytes,
            "free_seconds": s.free_bytes.saturating_sub(s.min_free) / s.bytes_per_s.max(1),
            "error": s.error,
        })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// One recording, possibly split into several files.
struct Take {
    wav: WavWriter,
    path: PathBuf,
    /// Stays the same if the settings change meanwhile.
    dir: PathBuf,
    base: String,
    part: u32,
    /// Frames in earlier parts.
    earlier: u64,
    started_ms: u64,
    first_event: u64,
    lost: u64,
    /// In frames from the start of the take.
    markers: Vec<(u64, String)>,
    peak: [u32; 4],
    next_checkpoint: Instant,
    warned_about_space: bool,
    _awake: Option<Awake>,
}

impl Take {
    fn frames(&self) -> u64 {
        self.earlier + self.wav.frames()
    }

    /// Markers of the current part, relative to its start. If it is the last part, also those that
    /// were set at the very end.
    fn part_markers(&self, last: bool) -> Vec<(u64, String)> {
        let (from, to) = (self.earlier, self.frames());
        let here = self.markers.iter().filter(|(at, _)| *at >= from);
        here.filter(|(at, _)| last || *at < to)
            .map(|(at, name)| ((at - from).min(self.wav.frames()), name.clone()))
            .collect()
    }
}

/// Keeps the computer from going to sleep while it exists.
struct Awake(Child);

impl Awake {
    fn new() -> Option<Self> {
        // `cat` ends together with this process, whatever happens to it.
        let child = Command::new("systemd-inhibit")
            .arg("--what=sleep:idle:handle-lid-switch")
            .args(["--who=Dynacord recorder", "--why=A recording is running"])
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        child.ok().map(Self)
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Worker {
    tap: Arc<Tap>,
    shared: Arc<Shared>,
    log: Arc<EventLog>,
    config: RecorderConfig,
    rate: u32,
    channels: usize,
    /// Recording is switched on. There is a file only while there is audio.
    want: bool,
    /// The last seconds, also during a recording.
    preroll: VecDeque<PackedFrame>,
    /// Not yet reached by the audio.
    notes: Vec<Note>,
    take: Option<Take>,
    /// The next take continues one that was cut off, so it begins with all audio in memory.
    go_on: bool,
    /// Folders that failed since recording was switched on.
    avoid: Vec<PathBuf>,
    last_audio: Instant,
    free_bytes: u64,
    min_free: u64,
    error: Option<String>,
    next_disk_check: Instant,
}

impl Worker {
    fn run(&mut self) {
        let mut buf = vec![[0i32; 4]; 8192];
        while !self.shared.stop.load(Ordering::Acquire) {
            let (want, markers, config) = {
                let mut c = self.shared.ctl.lock().unwrap();
                (c.want, std::mem::take(&mut c.markers), c.config.take())
            };
            if let Some(c) = config {
                self.config = c;
            }
            if want && !self.want {
                self.switch_on();
            } else if !want && self.want {
                self.drain(&mut buf, 0);
                self.end();
                self.want = false;
                self.preroll.clear();
            }
            // Nothing can turn out to be lost any more once the stream has stopped.
            let hold = match self.last_audio.elapsed() < 2 * HOLD {
                true => HOLD.as_secs() as usize * self.rate as usize,
                false => 0,
            };
            self.drain(&mut buf, hold);
            for m in markers {
                self.mark(m);
            }
            self.housekeeping();
            // Unless the user has changed it in the meantime.
            self.publish(want);
            thread::sleep(Duration::from_millis(20));
        }
        self.drain(&mut buf, 0);
        self.end();
    }

    fn publish(&mut self, wanted: bool) {
        let mut c = self.shared.ctl.lock().unwrap();
        if wanted && !self.want {
            c.want = false;
        }
        let take = self.take.as_ref();
        let held = self.tap.audio.available_read() as u64;
        c.status = Status {
            recording: self.want,
            file: take.map(|t| t.path.clone()),
            seconds: take.map_or(0.0, |t| (t.frames() + held) as f64 / self.rate as f64),
            lost: take.map_or(0, |t| t.lost),
            markers: take.map_or(0, |t| t.markers.len()),
            free_bytes: self.free_bytes,
            min_free: self.min_free,
            bytes_per_s: self.bytes_per_s(),
            error: self.error.clone(),
        };
        c.round += 1;
        self.shared.changed.notify_all();
    }

    fn bytes_per_s(&self) -> u64 {
        self.rate as u64 * self.channels as u64 * 3
    }

    fn fail(&mut self, text: String) {
        self.log.add(Kind::Problem, text.clone());
        notify(&text);
        self.error = Some(text);
    }

    fn switch_on(&mut self) {
        self.error = None;
        self.go_on = false;
        self.avoid.clear();
        // Tell the user at once if the folder does not work.
        match self.find_dir(false) {
            Ok(_) => self.want = true,
            Err(e) => self.fail(format!("Recording could not start: {e}")),
        }
    }

    /// The folder from the settings, or the default one if a running or unattended recording would
    /// be lost otherwise.
    fn find_dir(&mut self, tell: bool) -> io::Result<PathBuf> {
        let wanted = self.config.dir.clone();
        let mut res = Err(io::Error::other("it failed or is full"));
        if !self.avoid.contains(&wanted) {
            res = self.check_dir(&wanted);
        }
        let other = default_dir();
        if let Err(e) = &res {
            if (self.config.auto || self.go_on) && wanted != other && !self.avoid.contains(&other) {
                let text = format!(
                    "Cannot record to {} ({e}). Using {} instead",
                    wanted.display(),
                    other.display()
                );
                if self.check_dir(&other).is_ok() {
                    if tell {
                        self.log.add(Kind::Problem, text.clone());
                        notify(&text);
                    }
                    return Ok(other);
                }
            }
        }
        res.map(|()| wanted)
    }

    fn check_dir(&mut self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
        if unsafe { libc::access(path.as_ptr(), libc::W_OK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.check_space(dir)
    }

    fn check_space(&mut self, dir: &Path) -> io::Result<()> {
        let (free, total) = disk_space(dir)?;
        self.free_bytes = free;
        // An unattended recorder must not fill the computer up.
        self.min_free = match self.config.auto {
            true => (total / 20).clamp(MIN_FREE_BYTES, 2 << 30),
            false => MIN_FREE_BYTES,
        };
        if self.free_bytes < self.min_free {
            return Err(io::Error::other("the disk is almost full"));
        }
        Ok(())
    }

    /// Take over what the USB thread has delivered, except for the last `hold` frames.
    fn drain(&mut self, buf: &mut [[i32; 4]], hold: usize) {
        loop {
            // In this order: a note is written before the audio behind it.
            let mut n = self.tap.audio.available_read();
            while let Some(note) = self.tap.notes.pop_one() {
                self.notes.push(note);
            }
            // At the end of a session there is nothing to wait for.
            let ends = |n: &Note| matches!(n.event, Event::Session { .. });
            if !self.notes.iter().any(ends) {
                n = n.saturating_sub(hold);
            }
            let read = self.tap.audio.read();
            let distance = |n: &Note| (n.at.wrapping_sub(read) as isize).max(0) as usize;
            let next = (0..self.notes.len()).min_by_key(|i| distance(&self.notes[*i]));
            if let Some(i) = next {
                match distance(&self.notes[i]) {
                    0 => {
                        let note = self.notes.remove(i);
                        self.apply(note.event);
                        continue;
                    }
                    d => n = n.min(d),
                }
            }
            let n = n.min(buf.len());
            if n == 0 {
                return;
            }
            self.tap.audio.pop_slice(&mut buf[..n]);
            self.last_audio = Instant::now();
            self.store(&buf[..n]);
        }
    }

    fn apply(&mut self, event: Event) {
        let ms = |frames: u64, rate: u32| frames as f64 * 1000.0 / rate as f64;
        match event {
            Event::None => {}
            Event::Session { rate, channels } => {
                let channels = channels as usize;
                if (rate, channels) != (self.rate, self.channels) {
                    // A file has one sample rate, so a running recording continues in a new one.
                    self.end();
                    self.preroll = VecDeque::new();
                    self.rate = rate;
                    self.channels = channels;
                }
            }
            Event::Gap(frames) => {
                if frames > LONGEST_GAP.as_secs() * self.rate as u64 {
                    self.end();
                    self.preroll.clear();
                    return;
                }
                if self.take.is_some() {
                    self.log.add(
                        Kind::Problem,
                        format!(
                            "The recording has {:.1} s of silence where the console was away",
                            ms(frames, self.rate) / 1000.0
                        ),
                    );
                } else if self.preroll.is_empty() {
                    return;
                }
                // Also in the audio from before a recording, so that it survives a short stop.
                self.silence(frames);
            }
            // Logged by the service.
            Event::Lost(frames) => self.silence(frames),
            Event::Overflow(frames) => {
                if let Some(t) = &mut self.take {
                    t.lost += frames;
                    self.fail(format!(
                        "The disk is too slow: {:.0} ms of the recording are lost (silence)",
                        ms(frames, self.rate)
                    ));
                }
                self.silence(frames);
            }
        }
    }

    fn silence(&mut self, frames: u64) {
        let zeros = [[0i32; 4]; 4096];
        let mut left = frames;
        while left > 0 {
            let n = left.min(zeros.len() as u64);
            self.store(&zeros[..n as usize]);
            left -= n;
        }
    }

    fn store(&mut self, frames: &[[i32; 4]]) {
        if self.want && self.take.is_none() {
            if let Err(e) = self.begin() {
                self.fail(format!("Recording could not start: {e}"));
                self.want = false;
            }
        }
        if self.take.is_some() {
            if let Err(e) = self.write(frames) {
                self.save_the_rest(e, frames);
            }
        }
        let keep = self.config.preroll_s.max(MIN_PREROLL_S) as usize * self.rate as usize;
        if self.preroll.capacity() < keep + frames.len() {
            let more = keep + 8192 - self.preroll.len().min(keep);
            self.preroll.reserve_exact(more);
        }
        self.preroll.extend(frames.iter().map(pack));
        let excess = self.preroll.len().saturating_sub(keep);
        self.preroll.drain(..excess);
    }

    fn write(&mut self, frames: &[[i32; 4]]) -> io::Result<()> {
        let mut rest = frames;
        while let (Some(t), false) = (&mut self.take, rest.is_empty()) {
            // Split exactly on a sample, so that the parts join without a gap.
            let limit = match self.config.split_min {
                0 => u64::MAX,
                m => m as u64 * 60 * self.rate as u64,
            };
            let room = usize::try_from(limit.saturating_sub(t.wav.frames())).unwrap_or(usize::MAX);
            if room == 0 {
                self.next_part()?;
                continue;
            }
            let (now, later) = rest.split_at(room.min(rest.len()));
            match t.wav.write(now.iter().map(pack)) {
                // FAT32, as on most USB sticks: no file can be larger than 4 GB.
                Err(e) if e.raw_os_error() == Some(libc::EFBIG) && t.wav.frames() > 0 => {
                    self.next_part()?;
                    continue;
                }
                res => res?,
            }
            for f in now {
                for (p, v) in t.peak.iter_mut().zip(f) {
                    *p = (*p).max(v.unsigned_abs());
                }
            }
            rest = later;
        }
        Ok(())
    }

    /// The disk failed or is full. Go on in another folder, beginning with the audio that is still
    /// in memory: what was written last may not have reached the disk.
    fn save_the_rest(&mut self, e: io::Error, frames: &[[i32; 4]]) {
        self.fail(format!("The recording was cut off, the disk reports: {e}"));
        if let Some(t) = &self.take {
            self.avoid.push(t.dir.clone());
        }
        self.end();
        self.go_on = true;
        if let Err(e) = self.begin().and_then(|()| self.write(frames)) {
            self.fail(format!("Recording stopped: {e}"));
            self.end();
            self.want = false;
        }
        self.go_on = false;
    }

    fn next_part(&mut self) -> io::Result<()> {
        let Some(t) = &mut self.take else {
            return Ok(());
        };
        let path = t.dir.join(format!("{}_part{:02}.wav", t.base, t.part + 1));
        let wav = WavWriter::create(&path, self.rate, self.channels)?;
        let markers = t.part_markers(false);
        let old = std::mem::replace(&mut t.wav, wav);
        t.earlier += old.frames();
        t.part += 1;
        let old_path = std::mem::replace(&mut t.path, path);
        if let Err(e) = old.finish(&markers) {
            // Its audio is there; a missing marker is no reason to stop.
            self.log.add(
                Kind::Problem,
                format!("Closing {} failed: {e}", old_path.display()),
            );
        }
        Ok(())
    }

    fn begin(&mut self) -> io::Result<()> {
        let dir = self.find_dir(true)?;
        let skip = match self.go_on {
            true => 0,
            false => {
                let wanted = self.config.preroll_s as usize * self.rate as usize;
                self.preroll.len().saturating_sub(wanted)
            }
        };
        let preroll = self.preroll.len() - skip;
        let in_memory = (preroll + self.tap.audio.available_read()) as u64;
        let started_ms = unix_ms().saturating_sub(in_memory * 1000 / self.rate as u64);
        let stamp = local_time(started_ms / 1000, "Dynacord_%Y-%m-%d_%H-%M-%S");
        // Two takes can begin within one second of pre-roll.
        let base = (0..)
            .map(|i| match i {
                0 => stamp.clone(),
                _ => format!("{stamp}_{i}"),
            })
            .find(|b| !dir.join(format!("{b}.wav")).exists())
            .unwrap();
        let path = dir.join(format!("{base}.wav"));
        let mut wav = WavWriter::create(&path, self.rate, self.channels)?;
        let first_event = self.log.last_id();
        let mut peak = [0u32; 4];
        for f in self.preroll.range(skip..) {
            for (p, v) in peak.iter_mut().zip(f.chunks_exact(3)) {
                *p = (*p).max(i32::from_le_bytes([0, v[0], v[1], v[2]]).unsigned_abs());
            }
        }
        for from in (skip..self.preroll.len()).step_by(8192) {
            let to = self.preroll.len().min(from + 8192);
            if let Err(e) = wav.write(self.preroll.range(from..to).copied()) {
                let _ = wav.finish(&[]);
                return Err(e);
            }
        }
        self.log.add(
            Kind::Info,
            format!(
                "Recording to {} (includes the last {:.0} s)",
                path.display(),
                in_memory as f64 / self.rate as f64
            ),
        );
        self.take = Some(Take {
            wav,
            path,
            dir,
            base,
            part: 1,
            earlier: 0,
            started_ms,
            first_event,
            lost: 0,
            markers: Vec::new(),
            peak,
            next_checkpoint: Instant::now(),
            warned_about_space: false,
            _awake: Awake::new(),
        });
        Ok(())
    }

    fn mark(&mut self, name: String) {
        // The audio of this moment is still on its way.
        let held = self.tap.audio.available_read() as u64;
        if let Some(t) = &mut self.take {
            let name = if name.is_empty() {
                format!("Marker {}", t.markers.len() + 1)
            } else {
                name
            };
            t.markers.push((t.frames() + held, name));
        }
    }

    fn housekeeping(&mut self) {
        let now = Instant::now();
        if now >= self.next_disk_check {
            self.next_disk_check = now + Duration::from_secs(1);
            // The folder may not exist before the first recording.
            let dir = self.take.as_ref().map_or(&self.config.dir, |t| &t.dir);
            let dir = dir.ancestors().find(|d| d.exists()).map(Path::to_path_buf);
            let space = dir.map_or(Ok(()), |d| self.check_space(&d));
            if let (Err(e), true) = (space, self.take.is_some()) {
                self.save_the_rest(e, &[]);
            }
            self.warn_about_space();
        }
        let Some(t) = &mut self.take else { return };
        if self.last_audio.elapsed() > LONGEST_GAP {
            self.log.add(
                Kind::Info,
                "No audio from the console: the recording goes on in a new file when it is back",
            );
            self.end();
            self.preroll.clear();
        } else if now >= t.next_checkpoint {
            t.next_checkpoint = now + CHECKPOINT;
            if let Err(e) = t.wav.checkpoint() {
                self.save_the_rest(e, &[]);
            }
        }
    }

    fn warn_about_space(&mut self) {
        let left = self.free_bytes.saturating_sub(self.min_free) / self.bytes_per_s();
        if let Some(t) = self.take.as_mut().filter(|t| !t.warned_about_space) {
            if left < 3600 {
                t.warned_about_space = true;
                let text = format!("The disk has room for {} only", duration_text(left));
                self.log.add(Kind::Problem, text.clone());
                notify(&text);
            }
        }
    }

    fn end(&mut self) {
        let Some(t) = self.take.take() else { return };
        let frames = t.frames();
        let events = self.log.since(t.first_event);
        let markers = t.part_markers(true);
        if let Err(e) = t.wav.finish(&markers) {
            self.fail(format!("Closing {} failed: {e}", t.path.display()));
        }
        let problems = events.iter().filter(|e| e.kind == Kind::Problem).count();
        let seconds = frames / self.rate as u64;
        let mut text = format!(
            "Dynacord recording\nStart:    {}\nLength:   {} ({frames} samples)\nFormat:   {} Hz, 24 bit, {} channels\nFiles:    {}\nProblems: {}\n",
            local_time(t.started_ms / 1000, "%Y-%m-%d %H:%M:%S"),
            duration_text(seconds),
            self.rate,
            self.channels,
            t.part,
            if problems == 0 { "none".into() } else { problems.to_string() },
        );
        if t.lost > 0 {
            text += &format!(
                "Lost:     {} samples because the disk was too slow (silence)\n",
                t.lost
            );
        }
        text += "Peaks:   ";
        for p in &t.peak[..self.channels] {
            text += &match p {
                0 => " silent".to_string(),
                p => format!(" {:.1}", 20.0 * (*p as f64 / 2f64.powi(31)).log10()),
            };
        }
        text += " dBFS\n";
        if !t.markers.is_empty() {
            text += "\nMarkers\n";
            for (at, name) in &t.markers {
                let s = at / self.rate as u64;
                text += &format!("{}:{:02}:{:02}  {name}\n", s / 3600, s / 60 % 60, s % 60);
            }
        }
        if !events.is_empty() {
            text += "\nEvents\n";
            for e in &events {
                text += &e.to_line();
                text.push('\n');
            }
        }
        let report = t.dir.join(format!("{}.txt", t.base));
        if let Err(e) = fs::write(&report, text) {
            self.fail(format!("Writing {} failed: {e}", report.display()));
        }
        self.log.add(
            Kind::Info,
            format!("Recording finished: {}", duration_text(seconds)),
        );
    }
}

/// Show a message on the desktop, if there is one.
fn notify(text: &str) {
    if cfg!(test) {
        return;
    }
    let mut cmd = Command::new("notify-send");
    cmd.args(["--urgency=critical", "Dynacord recorder", text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    thread::spawn(move || cmd.status());
}

/// Free and total bytes.
fn disk_space(dir: &Path) -> io::Result<(u64, u64)> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // 32-bit on some platforms
    Ok((
        s.f_bavail as u64 * s.f_frsize as u64,
        s.f_blocks as u64 * s.f_frsize as u64,
    ))
}

/// The user's music folder, whatever its name is in their language.
pub fn default_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from);
    let music = fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|l| l.starts_with("XDG_MUSIC_DIR="))?;
            let dir = line.split_once('=')?.1.trim_matches('"');
            Some(match dir.strip_prefix("$HOME/") {
                Some(rest) => home.join(rest),
                None => PathBuf::from(dir),
            })
        })
        .filter(|d| d.is_absolute() && *d != home)
        .unwrap_or_else(|| home.join("Music"));
    music.join("Dynacord")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u32) -> [i32; 4] {
        std::array::from_fn(|c| ((n * 4 + c as u32) << 8) as i32)
    }

    /// Samples of all parts in order.
    fn read_take(dir: &Path) -> Vec<[u8; 12]> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "wav"))
            .collect();
        files.sort();
        // "x.wav" sorts after "x_part02.wav".
        let first = files
            .iter()
            .position(|f| !f.to_str().unwrap().contains("part"));
        let first = files.remove(first.unwrap());
        files.insert(0, first);
        let mut out = Vec::new();
        for f in files {
            let b = fs::read(f).unwrap();
            let len = u32::from_le_bytes(b[100..104].try_into().unwrap()) as usize;
            out.extend(
                b[104..104 + len]
                    .chunks_exact(12)
                    .map(|c| <[u8; 12]>::try_from(c).unwrap()),
            );
        }
        out
    }

    /// 100 Hz "sample rate", so that a one-minute part has 6000 frames.
    fn start(name: &str, split_min: u32) -> (PathBuf, Recorder) {
        let dir = std::env::temp_dir().join(format!("dynacord_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = RecorderConfig {
            dir: dir.clone(),
            preroll_s: 10,
            split_min,
            auto: false,
        };
        let r = Recorder::start(cfg, Arc::new(EventLog::new(None))).unwrap();
        r.tap.session(100, 4);
        (dir, r)
    }

    fn push(r: &Recorder, range: std::ops::Range<u32>) {
        r.tap.push(&range.map(frame).collect::<Vec<_>>());
    }

    #[test]
    fn preroll_splits_markers_and_interruptions_keep_every_sample_in_place() {
        let (dir, r) = start("rec", 1);
        push(&r, 0..5000);
        thread::sleep(Duration::from_millis(100));
        r.set_recording(true).unwrap();
        push(&r, 5000..18_950);
        // Noticed late: 24 samples are missing in front of number 18_900.
        r.tap.lost(24, 50);
        let stopped = Instant::now();
        push(&r, 18_950..19_000);
        r.mark("Song 2".into());
        // The console disappears for a moment.
        thread::sleep(Duration::from_millis(500));
        r.tap.session(100, 4);
        push(&r, 20_000..20_010);
        let most = stopped.elapsed().as_millis() as usize / 10; // busy test machines are slow
        push(&r, 20_010..20_100);
        r.set_recording(false).unwrap();
        assert!(!r.is_recording());

        let x = read_take(&dir);
        // Ten seconds, and one that waits for late news.
        let first = 5000 - 1000 - 100;
        let mut want: Vec<_> = (first..18_900).map(|n| pack(&frame(n))).collect();
        want.extend([[0; 12]; 24]);
        want.extend((18_900..19_000).map(|n| pack(&frame(n))));
        let marker = want.len();
        let gap = x[want.len()..].iter().take_while(|f| **f == [0; 12]);
        let gap = gap.count();
        assert!((40..=most).contains(&gap), "{gap}");
        want.extend(vec![[0; 12]; gap]);
        want.extend((20_000..20_100).map(|n| pack(&frame(n))));
        assert!(x == want);
        let report = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "txt"))
            .unwrap();
        let report = fs::read_to_string(report).unwrap();
        let at = marker / 100;
        let line = format!("0:{:02}:{:02}  Song 2", at / 60, at % 60);
        assert!(report.contains(&line), "{line}\n{report}");
        assert!(report.contains("Files:    3"), "{report}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_short_stop_keeps_the_audio_from_before_the_recording() {
        let (dir, r) = start("preroll", 0);
        let stopped = Instant::now();
        push(&r, 0..500);
        thread::sleep(Duration::from_millis(300));
        r.tap.session(100, 4);
        push(&r, 1000..1010);
        let most = stopped.elapsed().as_millis() as usize / 10;
        push(&r, 1010..1200);
        thread::sleep(Duration::from_millis(100));
        r.set_recording(true).unwrap();
        push(&r, 1200..1300);
        r.set_recording(false).unwrap();
        let x = read_take(&dir);
        assert_eq!(x[0], pack(&frame(0)));
        let gap = x[500..].iter().take_while(|f| **f == [0; 12]).count();
        assert!((19..=most).contains(&gap), "{gap}");
        assert_eq!(x.len(), 500 + gap + 300);
        assert_eq!(x[500 + gap], pack(&frame(1000)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_console_that_was_off_for_long_begins_a_new_file() {
        let files = |dir: &Path| {
            let all = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
            let wav = all.filter(|p| p.extension().is_some_and(|e| e == "wav"));
            let mut len: Vec<_> = wav.map(|p| fs::metadata(p).unwrap().len()).collect();
            len.sort();
            len.iter().map(|l| (l - 104) / 12).collect::<Vec<_>>()
        };
        let (dir, r) = start("gap", 0);
        r.set_recording(true).unwrap();
        assert!(files(&dir).is_empty(), "no file without audio");
        push(&r, 0..500);
        thread::sleep(Duration::from_millis(100));
        let at = r.tap.audio.written();
        let event = Event::Gap(3 * 24 * 3600 * 100);
        r.tap.notes.push_one(Note { at, event });
        push(&r, 1000..1700);
        r.set_recording(false).unwrap();
        assert_eq!(files(&dir), [500, 700]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_reported() {
        let log = Arc::new(EventLog::new(None));
        let cfg = RecorderConfig {
            dir: PathBuf::from("/proc/no-such-folder"),
            preroll_s: 0,
            split_min: 0,
            auto: false,
        };
        let r = Recorder::start(cfg, log).unwrap();
        assert!(r.set_recording(true).is_err());
        assert!(!r.is_recording());
    }
}
