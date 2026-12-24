//! Safety recorder: writes the console's inputs to disk inside the driver, before any audio server or
//! recording app is involved. It also remembers the last seconds before "record" was pressed.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::health::{duration_text, local_time, unix_ms, EventLog, Kind};
use crate::ringbuf::AudioRing;
use crate::wav::{pack, PackedFrame, WavWriter};

/// Ten seconds at 96 kHz: how long the disk may be busy before audio is lost.
const RING_FRAMES: usize = 1 << 20;
const CHECKPOINT: Duration = Duration::from_secs(2);
/// Recording ends when the disk has less than this left.
const MIN_FREE_BYTES: u64 = 200 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderConfig {
    pub dir: PathBuf,
    pub preroll_s: u32,
    /// Start a new file after this many minutes (0 = one file).
    pub split_min: u32,
}

#[derive(Default)]
struct Control {
    want: bool,
    markers: Vec<String>,
    format: Option<(u32, usize)>,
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
    pub tap: Arc<AudioRing>,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Recorder {
    pub fn start(config: RecorderConfig, log: Arc<EventLog>) -> io::Result<Self> {
        let tap = Arc::new(AudioRing::with_capacity(RING_FRAMES));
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
            preroll: VecDeque::new(),
            take: None,
            last_audio: None,
            fill_gap: false,
            free_bytes: 0,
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

    /// Call before a streaming session starts to fill [`Recorder::tap`].
    pub fn session_starts(&self, rate: u32, channels: usize) {
        self.request(|c| c.format = Some((rate, channels)));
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
            "free_seconds": s.free_bytes.saturating_sub(MIN_FREE_BYTES) / s.bytes_per_s.max(1),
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
    base: String,
    part: u32,
    /// Frames in earlier parts.
    earlier: u64,
    started_ms: u64,
    first_event: u64,
    overruns_before: u64,
    /// Per part, relative to its start.
    markers: Vec<(u64, String)>,
    all_markers: Vec<(f64, String)>,
    peak: [u32; 4],
    next_checkpoint: Instant,
}

struct Worker {
    tap: Arc<AudioRing>,
    shared: Arc<Shared>,
    log: Arc<EventLog>,
    config: RecorderConfig,
    rate: u32,
    channels: usize,
    preroll: VecDeque<PackedFrame>,
    take: Option<Take>,
    last_audio: Option<Instant>,
    /// The stream was interrupted: replace the missing time by silence.
    fill_gap: bool,
    free_bytes: u64,
    error: Option<String>,
    next_disk_check: Instant,
}

impl Worker {
    fn run(&mut self) {
        let mut buf = vec![[0i32; 4]; 8192];
        while !self.shared.stop.load(Ordering::Acquire) {
            self.drain(&mut buf);
            let (want, markers, format, config) = {
                let mut c = self.shared.ctl.lock().unwrap();
                (
                    c.want,
                    std::mem::take(&mut c.markers),
                    c.format.take(),
                    c.config.take(),
                )
            };
            if let Some(c) = config {
                self.config = c;
            }
            if let Some((rate, channels)) = format {
                self.new_format(rate, channels);
            }
            let mut give_up = false;
            if want && self.take.is_none() {
                if let Err(e) = self.begin() {
                    self.fail(format!("Recording could not start: {e}"));
                    give_up = true;
                }
            } else if !want && self.take.is_some() {
                self.end();
            }
            for m in markers {
                self.mark(m);
            }
            give_up |= self.housekeeping();
            self.publish(give_up);
            thread::sleep(Duration::from_millis(20));
        }
        self.drain(&mut buf);
        self.end();
    }

    fn publish(&mut self, give_up: bool) {
        let mut c = self.shared.ctl.lock().unwrap();
        if give_up {
            c.want = false;
        }
        c.status = Status {
            recording: self.take.is_some(),
            file: self.take.as_ref().map(|t| t.path.clone()),
            seconds: self.take.as_ref().map_or(0.0, |t| {
                (t.earlier + t.wav.frames()) as f64 / self.rate as f64
            }),
            lost: self
                .take
                .as_ref()
                .map_or(0, |t| self.overruns() - t.overruns_before),
            markers: self.take.as_ref().map_or(0, |t| t.all_markers.len()),
            free_bytes: self.free_bytes,
            bytes_per_s: self.rate as u64 * self.channels as u64 * 3,
            error: self.error.clone(),
        };
        c.round += 1;
        self.shared.changed.notify_all();
    }

    fn overruns(&self) -> u64 {
        self.tap.overruns.load(Ordering::Relaxed)
    }

    fn fail(&mut self, text: String) {
        self.log.add(Kind::Problem, text.clone());
        self.error = Some(text);
    }

    fn new_format(&mut self, rate: u32, channels: usize) {
        if (rate, channels) != (self.rate, self.channels) {
            // A file has one sample rate, so a running recording continues in a new one.
            if self.take.is_some() {
                self.end();
            }
            self.preroll.clear();
            self.rate = rate;
            self.channels = channels;
        } else if self.last_audio.is_some() {
            self.fill_gap = true;
        }
    }

    fn drain(&mut self, buf: &mut [[i32; 4]]) {
        loop {
            let n = self.tap.available_read().min(buf.len());
            if n == 0 {
                return;
            }
            self.tap.pop_slice(&mut buf[..n]);
            if std::mem::take(&mut self.fill_gap) {
                self.fill_interruption(n);
            }
            self.last_audio = Some(Instant::now());
            self.store(&buf[..n]);
        }
    }

    fn fill_interruption(&mut self, just_received: usize) {
        let Some(last) = self.last_audio else { return };
        let missing = (last.elapsed().as_secs_f64() * self.rate as f64) as usize;
        let missing = missing.saturating_sub(just_received);
        if self.take.is_some() {
            self.log.add(
                Kind::Problem,
                format!(
                    "The recording has {:.1} s of silence where the console was disconnected",
                    missing as f64 / self.rate as f64
                ),
            );
            let silence = [[0i32; 4]; 4096];
            let mut left = missing;
            while left > 0 && self.take.is_some() {
                let n = left.min(silence.len());
                self.store(&silence[..n]);
                left -= n;
            }
        } else {
            self.preroll.clear();
        }
    }

    fn store(&mut self, frames: &[[i32; 4]]) {
        let Some(t) = &mut self.take else {
            let keep = self.config.preroll_s as usize * self.rate as usize;
            if keep > 0 {
                self.preroll.extend(frames.iter().map(pack));
            }
            let excess = self.preroll.len().saturating_sub(keep);
            self.preroll.drain(..excess);
            return;
        };
        for f in frames {
            for (p, v) in t.peak.iter_mut().zip(f) {
                *p = (*p).max(v.unsigned_abs());
            }
        }
        // Split exactly on a sample, so that the parts join without a gap.
        let limit = match self.config.split_min {
            0 => u64::MAX,
            m => m as u64 * 60 * self.rate as u64,
        };
        let room = usize::try_from(limit.saturating_sub(t.wav.frames())).unwrap_or(usize::MAX);
        let (now, later) = frames.split_at(room.min(frames.len()));
        let mut res = t.wav.write(now.iter().map(pack));
        if res.is_ok() && !later.is_empty() {
            res = self.next_part();
            if res.is_ok() {
                self.store(later);
                return;
            }
        }
        if let Err(e) = res {
            self.fail(format!("Recording stopped, the disk reports: {e}"));
            self.end();
            self.shared.ctl.lock().unwrap().want = false;
        }
    }

    fn part_path(&self, base: &str, part: u32) -> PathBuf {
        let name = if part == 1 {
            format!("{base}.wav")
        } else {
            format!("{base}_part{part:02}.wav")
        };
        self.config.dir.join(name)
    }

    fn next_part(&mut self) -> io::Result<()> {
        let Some(t) = &self.take else { return Ok(()) };
        let path = self.part_path(&t.base, t.part + 1);
        let wav = WavWriter::create(&path, self.rate, self.channels)?;
        let t = self.take.as_mut().unwrap();
        let old = std::mem::replace(&mut t.wav, wav);
        t.earlier += old.frames();
        t.part += 1;
        t.path = path;
        old.finish(&std::mem::take(&mut t.markers))
    }

    fn begin(&mut self) -> io::Result<()> {
        self.error = None;
        fs::create_dir_all(&self.config.dir)?;
        self.free_bytes = free_bytes(&self.config.dir)?;
        if self.free_bytes < MIN_FREE_BYTES {
            return Err(io::Error::other("the disk is almost full"));
        }
        let started_ms =
            unix_ms().saturating_sub(self.preroll.len() as u64 * 1000 / self.rate as u64);
        let stamp = local_time(started_ms / 1000, "Dynacord_%Y-%m-%d_%H-%M-%S");
        // Two takes can begin within one second of pre-roll.
        let base = (0..)
            .map(|i| match i {
                0 => stamp.clone(),
                _ => format!("{stamp}_{i}"),
            })
            .find(|b| !self.part_path(b, 1).exists())
            .unwrap();
        let path = self.part_path(&base, 1);
        let mut wav = WavWriter::create(&path, self.rate, self.channels)?;
        let first_event = self.log.last_id();
        let preroll = self.preroll.len();
        let mut peak = [0u32; 4];
        for f in &self.preroll {
            for (p, v) in peak.iter_mut().zip(f.chunks_exact(3)) {
                *p = (*p).max(i32::from_le_bytes([0, v[0], v[1], v[2]]).unsigned_abs());
            }
        }
        wav.write(std::mem::take(&mut self.preroll).into_iter())?;
        self.log.add(
            Kind::Info,
            format!(
                "Recording to {} (includes the last {:.0} s)",
                path.display(),
                preroll as f64 / self.rate as f64
            ),
        );
        self.take = Some(Take {
            wav,
            path,
            base,
            part: 1,
            earlier: 0,
            started_ms,
            first_event,
            overruns_before: self.overruns(),
            markers: Vec::new(),
            all_markers: Vec::new(),
            peak,
            next_checkpoint: Instant::now(),
        });
        Ok(())
    }

    fn mark(&mut self, name: String) {
        let rate = self.rate as f64;
        if let Some(t) = &mut self.take {
            let name = if name.is_empty() {
                format!("Marker {}", t.all_markers.len() + 1)
            } else {
                name
            };
            let at = t.wav.frames();
            t.all_markers
                .push(((t.earlier + at) as f64 / rate, name.clone()));
            t.markers.push((at, name));
        }
    }

    /// Returns `true` if recording had to stop.
    fn housekeeping(&mut self) -> bool {
        let now = Instant::now();
        if now >= self.next_disk_check {
            self.next_disk_check = now + Duration::from_secs(1);
            // The folder may not exist before the first recording.
            let dir = self.config.dir.ancestors().find(|d| d.exists());
            self.free_bytes = dir.and_then(|d| free_bytes(d).ok()).unwrap_or(0);
            if self.take.is_some() && self.free_bytes < MIN_FREE_BYTES {
                self.fail("Recording stopped: the disk is almost full".into());
                self.end();
                return true;
            }
        }
        if let Some(t) = &mut self.take {
            if now >= t.next_checkpoint {
                t.next_checkpoint = now + CHECKPOINT;
                if let Err(e) = t.wav.checkpoint() {
                    self.fail(format!("Recording stopped, the disk reports: {e}"));
                    self.end();
                    return true;
                }
            }
        }
        false
    }

    fn end(&mut self) {
        let Some(t) = self.take.take() else { return };
        let frames = t.earlier + t.wav.frames();
        let lost = self.overruns() - t.overruns_before;
        let events = self.log.since(t.first_event);
        if let Err(e) = t.wav.finish(&t.markers) {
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
            if problems == 0 && lost == 0 { "none".into() } else { problems.to_string() },
        );
        if lost > 0 {
            text += &format!("Lost:     {lost} samples because the disk was too slow\n");
        }
        text += "Peaks:   ";
        for p in &t.peak[..self.channels] {
            text += &match p {
                0 => " silent".to_string(),
                p => format!(" {:.1}", 20.0 * (*p as f64 / 2f64.powi(31)).log10()),
            };
        }
        text += " dBFS\n";
        if !t.all_markers.is_empty() {
            text += "\nMarkers\n";
            for (at, name) in &t.all_markers {
                let s = *at as u64;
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
        let report = self.config.dir.join(format!("{}.txt", t.base));
        if let Err(e) = fs::write(&report, text) {
            self.fail(format!("Writing {} failed: {e}", report.display()));
        }
        self.log.add(
            Kind::Info,
            format!("Recording finished: {}", duration_text(seconds)),
        );
    }
}

fn free_bytes(dir: &Path) -> io::Result<u64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // 32-bit on some platforms
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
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

    #[test]
    fn preroll_splits_markers_and_interruptions_keep_every_sample_in_place() {
        let dir = std::env::temp_dir().join(format!("dynacord_rec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log = Arc::new(EventLog::new(None));
        // 100 Hz "sample rate", so that a one-minute part has 6000 frames.
        let cfg = RecorderConfig {
            dir: dir.clone(),
            preroll_s: 10,
            split_min: 1,
        };
        let r = Recorder::start(cfg, Arc::clone(&log)).unwrap();
        r.session_starts(100, 4);
        let push = |range: std::ops::Range<u32>| {
            r.tap.push_slice(&range.map(frame).collect::<Vec<_>>());
        };
        push(0..5000);
        r.set_recording(true).unwrap();
        push(5000..19_000);
        r.mark("Song 2".into());
        // The console disappears for a moment.
        thread::sleep(Duration::from_millis(500));
        r.session_starts(100, 4);
        push(20_000..20_100);
        r.set_recording(false).unwrap();
        assert!(!r.is_recording());

        let x = read_take(&dir);
        for (i, f) in x[..15_000].iter().enumerate() {
            assert_eq!(*f, pack(&frame(4000 + i as u32)), "frame {i}");
        }
        let gap = x[15_000..].iter().take_while(|f| **f == [0; 12]).count();
        assert_eq!(x.len(), 15_000 + gap + 100);
        assert_eq!(x[15_000 + gap], pack(&frame(20_000)));
        let report = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "txt"))
            .unwrap();
        let report = fs::read_to_string(report).unwrap();
        assert!(report.contains("0:02:30  Song 2"), "{report}");
        assert!(report.contains("Files:    3"), "{report}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_reported() {
        let log = Arc::new(EventLog::new(None));
        let cfg = RecorderConfig {
            dir: PathBuf::from("/proc/no-such-folder"),
            preroll_s: 0,
            split_min: 0,
        };
        let r = Recorder::start(cfg, log).unwrap();
        assert!(r.set_recording(true).is_err());
        assert!(!r.is_recording());
    }
}
