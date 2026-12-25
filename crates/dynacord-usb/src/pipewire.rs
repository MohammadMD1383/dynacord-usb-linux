//! Safe Rust wrapper over `pipewire_shim.c` exposing the Dynacord interface as native
//! PipeWire `Audio/Source` (Capture) and `Audio/Sink` (Playback) nodes.

use std::io;
#[cfg(feature = "pipewire")]
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use dynacord_proto::{BusSpeed, SampleRate};

#[cfg(feature = "pipewire")]
use crate::clockmatch::{console_cushion_frames, cushion_frames, Capture, Playback, PlaybackStep};
use crate::engine::StreamQueues;
#[cfg(feature = "pipewire")]
use crate::ringbuf::AudioRing;

#[cfg(feature = "pipewire")]
mod ffi {
    use std::ffi::{c_char, c_int, c_void};

    /// `enum dynacord_pw_clock`
    pub const FOLLOW: c_int = 0;
    pub const CONSOLE_START: c_int = 2;

    #[repr(C)]
    pub struct DynacordPwCtx {
        _private: [u8; 0],
    }

    pub type CaptureCb = extern "C" fn(
        userdata: *mut c_void,
        dst: *mut i32,
        frames: usize,
        channels: u32,
        clock: c_int,
    ) -> f64;
    pub type PlaybackCb = extern "C" fn(
        userdata: *mut c_void,
        src: *const i32,
        frames: usize,
        channels: u32,
        clock: c_int,
    ) -> f64;
    pub type AvailableCb =
        extern "C" fn(userdata: *mut c_void, transfer: *mut usize, age_ns: *mut u64) -> usize;
    pub type LatencyCb = extern "C" fn(userdata: *mut c_void, frames: *mut u32);
    pub type LostCb = extern "C" fn(userdata: *mut c_void);

    extern "C" {
        pub fn dynacord_pw_start(
            sample_rate: u32,
            channels: u32,
            quantum_frames: u32,
            split_devices: c_int,
            console_clock: c_int,
            capture_cb: CaptureCb,
            playback_cb: PlaybackCb,
            available_cb: AvailableCb,
            latency_cb: LatencyCb,
            lost_cb: LostCb,
            userdata: *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> *mut DynacordPwCtx;

        pub fn dynacord_pw_capture_ready(ctx: *mut DynacordPwCtx);

        pub fn dynacord_pw_stop(ctx: *mut DynacordPwCtx);
    }
}

/// Shared with the two process callbacks. PipeWire may run them on different data threads, so each
/// direction's controller is only ever touched by its own callback.
#[cfg(feature = "pipewire")]
struct CallbackState {
    queues: Arc<StreamQueues>,
    sample_rate: u32,
    margin_ms: u32,
    /// Position of the current block in everything the console has sent, while it leads.
    block_start: AtomicU64,
    last_round_trip: AtomicUsize,
    capture: std::cell::UnsafeCell<Capture>,
    playback: std::cell::UnsafeCell<Playback>,
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_lost(userdata: *mut std::ffi::c_void) {
    if let Some(state) = unsafe { (userdata as *const CallbackState).as_ref() } {
        state.queues.backend_failed.store(true, Ordering::Release);
    }
}

/// Fill `out` from `ring`, with silence at the end if the ring runs dry. Returns the frames read.
#[cfg(feature = "pipewire")]
fn pop_interleaved(ring: &AudioRing, out: &mut [i32], ch: usize) -> usize {
    let mut chunk = [[0i32; 4]; 64];
    let frames = out.len() / ch;
    let mut done = 0usize;
    while done < frames {
        let n = (frames - done).min(chunk.len());
        let got = ring.pop_slice(&mut chunk[..n]);
        for (i, f) in chunk[..got].iter().enumerate() {
            out[(done + i) * ch..][..ch].copy_from_slice(&f[..ch]);
        }
        done += got;
        if got < n {
            break;
        }
    }
    out[done * ch..].fill(0);
    done
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_available(
    userdata: *mut std::ffi::c_void,
    transfer: *mut usize,
    age_ns: *mut u64,
) -> usize {
    let q = &unsafe { &*(userdata as *const CallbackState) }.queues;
    let mut pushed = q.capture_push_ns.load(Ordering::Acquire);
    // Read again if a transfer arrived in between.
    let available = loop {
        let available = q.capture_audio.available_read();
        let check = q.capture_push_ns.load(Ordering::Acquire);
        if check == pushed {
            break available;
        }
        pushed = check;
    };
    unsafe {
        *transfer = q.urb_frames.load(Ordering::Relaxed);
        *age_ns = q.now_ns().saturating_sub(pushed);
    }
    available
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_latency(userdata: *mut std::ffi::c_void, frames: *mut u32) {
    let state = unsafe { &*(userdata as *const CallbackState) };
    if let Some(l) = state.queues.latency() {
        unsafe {
            // PipeWire adds one block to each direction itself.
            *frames = l.capture as u32;
            *frames.add(1) = l.playback.saturating_sub(l.block) as u32;
        }
    }
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_capture(
    userdata: *mut std::ffi::c_void,
    dst: *mut i32,
    frames: usize,
    channels: u32,
    clock: std::ffi::c_int,
) -> f64 {
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    if dst.is_null() {
        // Drop the block that nobody took, so that everything after it stays in time.
        q.capture_audio.skip_consumer(frames);
        q.stats.capture_rebuffers.fetch_add(1, Ordering::Relaxed);
        return 1.0;
    }
    q.backend_block.store(frames, Ordering::Relaxed);
    let ch = channels as usize;
    let out = unsafe { std::slice::from_raw_parts_mut(dst, frames * ch) };

    let leading = clock != ffi::FOLLOW;
    q.console_driving.store(leading, Ordering::Relaxed);
    if leading {
        let level = q.capture_audio.available_read();
        // Audio from before the pause, or from before a stall that nobody can catch up with.
        if clock == ffi::CONSOLE_START || level > frames + state.sample_rate as usize / 10 {
            q.capture_audio.skip_consumer(level.saturating_sub(frames));
        }
        let start = q.stats.capture_frames.load(Ordering::Relaxed)
            - q.capture_audio.available_read() as u64;
        state.block_start.store(start, Ordering::Relaxed);
        let got = pop_interleaved(&q.capture_audio, out, ch);
        if got < frames {
            q.stats.capture_rebuffers.fetch_add(1, Ordering::Relaxed);
        }
        return 1.0;
    }

    let urb_frames = q.urb_frames.load(Ordering::Acquire);
    q.capture_cushion.store(
        cushion_frames(state.sample_rate, urb_frames),
        Ordering::Relaxed,
    );
    // Safety: only this callback accesses `capture`.
    let step = unsafe { &mut *state.capture.get() }.step(
        q.capture_audio.available_read(),
        frames,
        state.sample_rate,
        urb_frames,
        q.now_ns()
            .saturating_sub(q.capture_push_ns.load(Ordering::Acquire)),
    );
    q.capture_audio.skip_consumer(step.skip_frames);
    if step.take_frames < frames {
        q.stats.capture_rebuffers.fetch_add(1, Ordering::Relaxed);
    }
    q.stats
        .capture_ppm
        .store(((step.speed - 1.0) * 1e6) as i64 as u64, Ordering::Relaxed);

    pop_interleaved(&q.capture_audio, &mut out[..step.take_frames * ch], ch);
    out[step.take_frames * ch..].fill(0);
    step.speed
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_playback(
    userdata: *mut std::ffi::c_void,
    src: *const i32,
    frames: usize,
    channels: u32,
    clock: std::ffi::c_int,
) -> f64 {
    if userdata.is_null() || src.is_null() || frames == 0 {
        return 1.0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    let ch = channels as usize;
    let inp = unsafe { std::slice::from_raw_parts(src, frames * ch) };
    let urb_frames = q.urb_frames.load(Ordering::Acquire);
    let running = q.playback_running.load(Ordering::Acquire);
    let level = q.playback_audio.available_read();
    let step = if clock != ffi::FOLLOW {
        let realtime = q.realtime.load(Ordering::Relaxed) != 0;
        let cushion =
            console_cushion_frames(state.sample_rate, urb_frames, state.margin_ms, realtime);
        // Blocks that are already waiting at the input will follow at once, so they count as well.
        // Otherwise every interruption would leave a longer delay behind.
        let waiting = q.capture_audio.available_read();
        q.playback_prefill.store(
            cushion.saturating_sub(waiting).max(urb_frames),
            Ordering::Release,
        );
        let pad_frames = if running {
            // Input and output positions differ by a constant. Two equal results in a row were not
            // disturbed by the USB thread counting at the same time.
            let plays_at = q.stats.playback_frames.load(Ordering::Relaxed) + level as u64;
            let round_trip =
                plays_at.saturating_sub(state.block_start.load(Ordering::Relaxed)) as usize;
            if state.last_round_trip.swap(round_trip, Ordering::Relaxed) == round_trip {
                q.round_trip.store(round_trip, Ordering::Relaxed);
            }
            0
        } else {
            let pad = cushion.saturating_sub(level + waiting);
            let start = &q.playback_start;
            start.margin.store(cushion - urb_frames, Ordering::Relaxed);
            start.pushed_ns.store(q.now_ns(), Ordering::Relaxed);
            // Padding in front of older blocks cannot be told apart from them any more.
            start
                .pad
                .store(if level == 0 { pad } else { 0 }, Ordering::Release);
            pad
        };
        PlaybackStep {
            pad_frames,
            drop_block: false,
            speed: 1.0,
        }
    } else {
        q.playback_prefill.store(
            cushion_frames(state.sample_rate, urb_frames),
            Ordering::Release,
        );
        // Safety: only this callback accesses `playback`.
        unsafe { &mut *state.playback.get() }.step(
            running,
            level,
            frames,
            state.sample_rate,
            urb_frames,
            q.now_ns()
                .saturating_sub(q.playback_pop_ns.load(Ordering::Acquire)),
        )
    };

    if step.drop_block {
        return step.speed;
    }
    if step.pad_frames > 0 {
        q.stats.playback_rebuffers.fetch_add(1, Ordering::Relaxed);
    }

    let mut chunk = [[0i32; 4]; 64];
    let mut pad = step.pad_frames;
    while pad > 0 {
        let n = pad.min(chunk.len());
        q.playback_audio.push_slice(&chunk[..n]);
        pad -= n;
    }
    for block in inp.chunks(chunk.len() * ch) {
        let n = block.len() / ch;
        for (f, s) in chunk.iter_mut().zip(block.chunks_exact(ch)) {
            f[..ch].copy_from_slice(s);
        }
        q.playback_audio.push_slice(&chunk[..n]);
    }
    step.speed
}

/// Lets the USB thread start graph cycles.
#[cfg(feature = "pipewire")]
struct ReadyHandle(*mut ffi::DynacordPwCtx);

// Safety: `dynacord_pw_capture_ready` only signals an event and may be called from any thread. The
// bridge removes the handle from the queues before it frees the context.
#[cfg(feature = "pipewire")]
unsafe impl Send for ReadyHandle {}

#[cfg(feature = "pipewire")]
impl ReadyHandle {
    fn signal(&self) {
        unsafe { ffi::dynacord_pw_capture_ready(self.0) }
    }
}

// Safety: the shim's functions may be called from any thread, one at a time.
#[cfg(feature = "pipewire")]
unsafe impl Send for PipeWireBridge {}

/// Active PipeWire audio bridge. Stops cleanly on `Drop`.
pub struct PipeWireBridge {
    #[cfg(feature = "pipewire")]
    ctx: *mut ffi::DynacordPwCtx,
    #[cfg(feature = "pipewire")]
    state: Box<CallbackState>,
}

impl PipeWireBridge {
    /// `console_margin_ms`: let the console clock the audio graph, with this safety margin at the
    /// output.
    #[cfg(feature = "pipewire")]
    pub fn start(
        speed: BusSpeed,
        sample_rate: SampleRate,
        quantum_frames: u32,
        split_devices: bool,
        console_margin_ms: Option<u32>,
        queues: Arc<StreamQueues>,
    ) -> io::Result<Self> {
        let channels = speed.channels() as u32;
        let mut state = Box::new(CallbackState {
            queues,
            sample_rate: sample_rate.as_u32(),
            margin_ms: console_margin_ms.unwrap_or(0),
            block_start: AtomicU64::new(0),
            last_round_trip: AtomicUsize::new(0),
            capture: Default::default(),
            playback: Default::default(),
        });
        let state_ptr = (&mut *state as *mut CallbackState) as *mut std::ffi::c_void;

        let mut err_buf = [0 as std::ffi::c_char; 256];
        let ctx = unsafe {
            ffi::dynacord_pw_start(
                sample_rate.as_u32(),
                channels,
                quantum_frames,
                split_devices.into(),
                console_margin_ms.is_some().into(),
                on_pw_capture,
                on_pw_playback,
                on_pw_available,
                on_pw_latency,
                on_pw_lost,
                state_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if ctx.is_null() {
            let msg = unsafe { std::ffi::CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(io::Error::other(msg));
        }

        if console_margin_ms.is_some() {
            let handle = ReadyHandle(ctx);
            *state.queues.on_capture.lock().unwrap() = Some(Box::new(move || handle.signal()));
        }
        Ok(Self { ctx, state })
    }

    #[cfg(not(feature = "pipewire"))]
    pub fn start(
        _speed: BusSpeed,
        _sample_rate: SampleRate,
        _quantum_frames: u32,
        _split_devices: bool,
        _console_margin_ms: Option<u32>,
        _queues: Arc<StreamQueues>,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Binary compiled without the 'pipewire' feature",
        ))
    }
}

impl Drop for PipeWireBridge {
    fn drop(&mut self) {
        #[cfg(feature = "pipewire")]
        {
            *self.state.queues.on_capture.lock().unwrap() = None;
            if !self.ctx.is_null() {
                unsafe { ffi::dynacord_pw_stop(self.ctx) };
                self.ctx = std::ptr::null_mut();
            }
        }
    }
}

/// Runs the bridge against a live PipeWire with a simulated console, so it needs a session with
/// PipeWire, a session manager and `pw-cat`:
/// `cargo test -p dynacord-usb -- --ignored --nocapture`
#[cfg(all(test, feature = "pipewire"))]
mod live_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    const RATE: usize = 48_000;
    /// Test tone of each console channel.
    const FREQS: [f64; 4] = [500.0, 1100.0, 1700.0, 2300.0];

    /// Amplitude of `freq` in `x`, averaged over 50 ms blocks so that a phase jump does not hide it.
    fn tone(x: &[f64], freq: f64) -> f64 {
        const BLOCK: usize = RATE / 20;
        let blocks = x.chunks_exact(BLOCK);
        let n = blocks.len().max(1) as f64;
        let sum: f64 = blocks
            .map(|block| {
                let (mut re, mut im) = (0.0, 0.0);
                for (i, v) in block.iter().enumerate() {
                    let p = std::f64::consts::TAU * freq * i as f64 / RATE as f64;
                    re += v * p.cos();
                    im += v * p.sin();
                }
                2.0 * (re * re + im * im).sqrt() / BLOCK as f64
            })
            .sum();
        sum / n
    }

    /// Which console tones are present in `x`.
    fn tones(x: &[f64]) -> Vec<usize> {
        (0..4).filter(|&c| tone(x, FREQS[c]) > 0.02).collect()
    }

    /// Plays the console: feeds one tone per channel and keeps the last second of playback.
    fn console(q: &StreamQueues, stop: &AtomicBool, played: &Mutex<Vec<[i32; 4]>>) {
        const STEP: usize = 144;
        let start = Instant::now();
        let mut n = 0usize;
        let mut buf = [[0i32; 4]; STEP];
        while !stop.load(Ordering::Relaxed) {
            for (i, f) in buf.iter_mut().enumerate() {
                for (s, freq) in f.iter_mut().zip(FREQS) {
                    let p = std::f64::consts::TAU * freq * (n + i) as f64 / RATE as f64;
                    *s = (p.sin() * 0.25 * i32::MAX as f64) as i32;
                }
            }
            q.capture_audio.push_slice(&buf);
            q.capture_push_ns.store(q.now_ns(), Ordering::Release);

            if q.playback_audio.available_read()
                >= q.playback_prefill.load(Ordering::Acquire).max(STEP)
            {
                q.playback_running.store(true, Ordering::Release);
            }
            let mut out = [[0i32; 4]; STEP];
            if q.playback_running.load(Ordering::Relaxed)
                && q.playback_audio.pop_slice(&mut out) < STEP
            {
                q.playback_running.store(false, Ordering::Release);
            }
            q.playback_pop_ns.store(q.now_ns(), Ordering::Release);
            let mut p = played.lock().unwrap();
            p.extend_from_slice(&out);
            let excess = p.len().saturating_sub(RATE);
            p.drain(..excess);
            drop(p);

            n += STEP;
            let due = start + Duration::from_secs_f64(n as f64 / RATE as f64);
            sleep(due.saturating_duration_since(Instant::now()));
        }
    }

    fn pw_cat(mode: &str, target: &str, channels: usize, file: &std::path::Path) {
        let mut child = Command::new("pw-cat")
            .args([mode, "--target", target, "--format", "s16"])
            .args(["--rate", "48000", "--channels", &channels.to_string()])
            .arg(file)
            .stdout(Stdio::null())
            .spawn()
            .expect("pw-cat");
        sleep(Duration::from_millis(1500));
        unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
        child.wait().unwrap();
    }

    /// PipeWire tells the driver how many frames it wants, and that differs from the driver's own
    /// block size as soon as an application asks for longer blocks.
    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn long_blocks_have_no_holes() {
        let queues = StreamQueues::new();
        queues.urb_frames.store(144, Ordering::Release);
        let stop = Arc::new(AtomicBool::new(false));
        let bridge = PipeWireBridge::start(
            BusSpeed::HighSpeed,
            SampleRate::Hz48000,
            256,
            false,
            None,
            Arc::clone(&queues),
        )
        .unwrap();
        let sim = {
            let (q, s) = (Arc::clone(&queues), Arc::clone(&stop));
            std::thread::spawn(move || console(&q, &s, &Mutex::new(Vec::new())))
        };
        sleep(Duration::from_secs(1));
        let raw = std::env::temp_dir().join(format!("dynacord_holes_{}.raw", std::process::id()));
        let mut failures = Vec::new();
        let force = |block: usize| {
            let status = Command::new("pw-metadata")
                .args(["-n", "settings", "0", "clock.force-quantum"])
                .arg(block.to_string())
                .stdout(Stdio::null())
                .status()
                .expect("pw-metadata");
            assert!(status.success());
        };
        for block in [256, 1024, 2048] {
            force(block);
            let mut child = Command::new("pw-cat")
                .args(["--record", "--target", "dynacord_usb_capture_4ch"])
                .args(["--format", "s16", "--rate", "48000", "--channels", "4"])
                .arg(&raw)
                .stdout(Stdio::null())
                .spawn()
                .expect("pw-cat");
            sleep(Duration::from_secs(3));
            let used = queues.backend_block.load(Ordering::Relaxed);
            unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
            child.wait().unwrap();
            // Four tones are never all zero for long.
            let bytes = std::fs::read(&raw).unwrap();
            let x = &bytes[(bytes.len() / 2) & !7..];
            let silent = x.chunks_exact(8).filter(|f| **f == [0; 8]).count();
            let percent = silent as f64 * 800.0 / x.len() as f64;
            println!("block {block}: driver delivers {used}, {percent:.1} % silent");
            if percent > 0.1 || used < block {
                failures.push(block);
            }
        }
        force(0);
        let _ = std::fs::remove_file(&raw);
        stop.store(true, Ordering::Relaxed);
        sim.join().unwrap();
        drop(bridge);
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn every_device_carries_exactly_its_own_channels() {
        let queues = StreamQueues::new();
        queues.urb_frames.store(144, Ordering::Release);
        let stop = Arc::new(AtomicBool::new(false));
        let played = Arc::new(Mutex::new(Vec::new()));
        let bridge = PipeWireBridge::start(
            BusSpeed::HighSpeed,
            SampleRate::Hz48000,
            256,
            true,
            None,
            Arc::clone(&queues),
        )
        .unwrap();
        let sim = {
            let (q, s, p) = (Arc::clone(&queues), Arc::clone(&stop), Arc::clone(&played));
            std::thread::spawn(move || console(&q, &s, &p))
        };
        sleep(Duration::from_secs(2));

        // Lets someone look around with other tools while the simulated console runs.
        if let Some(s) = std::env::var("DYNACORD_TEST_HOLD_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            sleep(Duration::from_secs(s));
        }

        let wav = std::env::temp_dir().join(format!("dynacord_live_{}.wav", std::process::id()));
        let mut failures = Vec::new();
        for (node, chans) in [
            ("dynacord_usb_capture_4ch", &[0, 1, 2, 3][..]),
            ("dynacord_usb_capture", &[0, 1]),
            ("dynacord_in_l", &[0]),
            ("dynacord_in_r", &[1]),
            ("dynacord_in_aux", &[2, 3]),
            ("dynacord_in_aux1", &[2]),
            ("dynacord_in_aux2", &[3]),
        ] {
            pw_cat("--record", node, chans.len(), &wav);
            let bytes = std::fs::read(&wav).unwrap();
            let pcm: Vec<f64> = bytes[(bytes.len() / 2) & !1..]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f64 / 32768.0)
                .collect();
            // Skip to a whole frame, counted from the end of the file.
            let pcm = &pcm[pcm.len() % chans.len()..];
            let got: Vec<Vec<usize>> = (0..chans.len())
                .map(|c| {
                    tones(
                        &pcm.iter()
                            .skip(c)
                            .step_by(chans.len())
                            .copied()
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            let want: Vec<Vec<usize>> = chans.iter().map(|&c| vec![c]).collect();
            println!("{node}: {got:?}");
            if got != want {
                failures.push(format!("{node}: recorded {got:?}, wanted {want:?}"));
            }
        }

        for (node, chans) in [
            ("dynacord_usb_playback_4ch", &[0, 1, 2, 3][..]),
            ("dynacord_usb_playback", &[0, 1]),
            ("dynacord_out_1", &[0]),
            ("dynacord_out_2", &[1]),
            ("dynacord_out_34", &[2, 3]),
            ("dynacord_out_3", &[2]),
            ("dynacord_out_4", &[3]),
        ] {
            // The file carries on each of its channels the tone of the console channel it must reach.
            let frames: Vec<[i32; 4]> = (0..RATE * 4)
                .map(|i| {
                    let mut f = [0i32; 4];
                    for (s, &c) in f.iter_mut().zip(chans) {
                        let p = std::f64::consts::TAU * FREQS[c] * i as f64 / RATE as f64;
                        *s = (p.sin() * 0.25 * i32::MAX as f64) as i32;
                    }
                    f
                })
                .collect();
            crate::diag::write_wav_24bit(&wav, RATE as u32, chans.len() as u16, &frames).unwrap();
            pw_cat("--playback", node, chans.len(), &wav);
            let p = played.lock().unwrap().clone();
            // Leave out the end, which may already hold silence.
            let p = &p[..p.len() * 3 / 4];
            let got: Vec<Vec<usize>> = (0..4)
                .map(|c| {
                    let x: Vec<f64> = p.iter().map(|f| f[c] as f64 / i32::MAX as f64).collect();
                    tones(&x)
                })
                .collect();
            let want: Vec<Vec<usize>> = (0..4)
                .map(|c| if chans.contains(&c) { vec![c] } else { vec![] })
                .collect();
            println!("{node}: {got:?}");
            if got != want {
                failures.push(format!("{node}: played {got:?}, wanted {want:?}"));
            }
            sleep(Duration::from_millis(1000));
        }

        let _ = std::fs::remove_file(&wav);
        stop.store(true, Ordering::Relaxed);
        sim.join().unwrap();
        drop(bridge);
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
