//! Safe Rust wrapper over `pipewire_shim.c` exposing the Dynacord interface as native
//! PipeWire `Audio/Source` (Capture) and `Audio/Sink` (Playback) nodes.

use std::io;
#[cfg(feature = "pipewire")]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dynacord_proto::{BusSpeed, SampleRate};

#[cfg(feature = "pipewire")]
use crate::clockmatch::{cushion_frames, Capture, Playback};
use crate::engine::StreamQueues;

#[cfg(feature = "pipewire")]
mod ffi {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    pub struct DynacordPwCtx {
        _private: [u8; 0],
    }

    pub type CaptureCb =
        extern "C" fn(userdata: *mut c_void, dst: *mut i32, frames: usize, channels: u32) -> f64;
    pub type PlaybackCb =
        extern "C" fn(userdata: *mut c_void, src: *const i32, frames: usize, channels: u32) -> f64;
    pub type LostCb = extern "C" fn(userdata: *mut c_void);

    extern "C" {
        pub fn dynacord_pw_start(
            sample_rate: u32,
            channels: u32,
            quantum_frames: u32,
            split_devices: std::ffi::c_int,
            capture_cb: CaptureCb,
            playback_cb: PlaybackCb,
            lost_cb: LostCb,
            userdata: *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> *mut DynacordPwCtx;

        pub fn dynacord_pw_stop(ctx: *mut DynacordPwCtx);
    }
}

/// Shared with the two process callbacks. PipeWire may run them on different data threads, so each
/// direction's controller is only ever touched by its own callback.
#[cfg(feature = "pipewire")]
struct CallbackState {
    queues: Arc<StreamQueues>,
    sample_rate: u32,
    capture: std::cell::UnsafeCell<Capture>,
    playback: std::cell::UnsafeCell<Playback>,
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_lost(userdata: *mut std::ffi::c_void) {
    if let Some(state) = unsafe { (userdata as *const CallbackState).as_ref() } {
        state.queues.backend_failed.store(true, Ordering::Release);
    }
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_capture(
    userdata: *mut std::ffi::c_void,
    dst: *mut i32,
    frames: usize,
    channels: u32,
) -> f64 {
    if userdata.is_null() || dst.is_null() || frames == 0 {
        return 1.0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    q.backend_block.store(frames, Ordering::Relaxed);
    let ch = channels as usize;
    let out = unsafe { std::slice::from_raw_parts_mut(dst, frames * ch) };

    // Safety: only this callback accesses `capture`.
    let step = unsafe { &mut *state.capture.get() }.step(
        q.capture_audio.available_read(),
        frames,
        state.sample_rate,
        q.urb_frames.load(Ordering::Acquire),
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

    let mut chunk = [[0i32; 4]; 64];
    let mut done = 0usize;
    while done < step.take_frames {
        let n = (step.take_frames - done).min(chunk.len());
        let got = q.capture_audio.pop_slice(&mut chunk[..n]);
        for (i, f) in chunk[..got].iter().enumerate() {
            out[(done + i) * ch..][..ch].copy_from_slice(&f[..ch]);
        }
        done += got;
        if got < n {
            break;
        }
    }
    out[done * ch..].fill(0);
    step.speed
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_playback(
    userdata: *mut std::ffi::c_void,
    src: *const i32,
    frames: usize,
    channels: u32,
) -> f64 {
    if userdata.is_null() || src.is_null() || frames == 0 {
        return 1.0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    let ch = channels as usize;
    let inp = unsafe { std::slice::from_raw_parts(src, frames * ch) };
    let urb_frames = q.urb_frames.load(Ordering::Acquire);
    q.playback_prefill.store(
        cushion_frames(state.sample_rate, urb_frames),
        Ordering::Release,
    );

    // Safety: only this callback accesses `playback`.
    let step = unsafe { &mut *state.playback.get() }.step(
        q.playback_running.load(Ordering::Acquire),
        q.playback_audio.available_read(),
        frames,
        state.sample_rate,
        urb_frames,
        q.now_ns()
            .saturating_sub(q.playback_pop_ns.load(Ordering::Acquire)),
    );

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

/// Active PipeWire audio bridge. Stops cleanly on `Drop`.
pub struct PipeWireBridge {
    #[cfg(feature = "pipewire")]
    ctx: *mut ffi::DynacordPwCtx,
    #[cfg(feature = "pipewire")]
    _state: Box<CallbackState>,
}

impl PipeWireBridge {
    #[cfg(feature = "pipewire")]
    pub fn start(
        speed: BusSpeed,
        sample_rate: SampleRate,
        quantum_frames: u32,
        split_devices: bool,
        queues: Arc<StreamQueues>,
    ) -> io::Result<Self> {
        let channels = speed.channels() as u32;
        let mut state = Box::new(CallbackState {
            queues,
            sample_rate: sample_rate.as_u32(),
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
                on_pw_capture,
                on_pw_playback,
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

        Ok(Self { ctx, _state: state })
    }

    #[cfg(not(feature = "pipewire"))]
    pub fn start(
        _speed: BusSpeed,
        _sample_rate: SampleRate,
        _quantum_frames: u32,
        _split_devices: bool,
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
