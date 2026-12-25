//! The complete USB engine against the virtual console.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{sleep, spawn, JoinHandle};
use std::time::{Duration, Instant};

use dynacord_proto::{LatencyPreset, SampleRate};

use crate::capture::FadeIn;
use crate::engine::{run_usb_streaming_session, EngineConfig, SessionSummary, StreamQueues};
use crate::tap::{Event, Tap};
use crate::usbdevfs::UsbDevice;
use crate::virtual_usb::{counter_sample, Source, VirtualConsole, LOOPBACK_DELAY_FRAMES};

struct Session {
    console: Arc<VirtualConsole>,
    queues: Arc<StreamQueues>,
    tap: Arc<Tap>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<std::io::Result<SessionSummary>>,
}

impl Session {
    fn start(source: Source, ppm: f64, cfg: EngineConfig) -> Self {
        let console = VirtualConsole::new(source, ppm);
        let tap = Arc::new(Tap::with_capacity(1 << 20));
        let queues = StreamQueues::with_tap(Some(Arc::clone(&tap)));
        let stop = Arc::new(AtomicBool::new(false));
        let mut dev = UsbDevice::open(console.discovered()).unwrap();
        let thread = {
            let (q, s) = (Arc::clone(&queues), Arc::clone(&stop));
            spawn(move || run_usb_streaming_session(&mut dev, cfg, q, s))
        };
        Self {
            console,
            queues,
            tap,
            stop,
            thread,
        }
    }

    /// Stops and returns the summary and everything that was captured, as the recorder gets it.
    fn finish(self) -> (SessionSummary, Vec<[i32; 4]>) {
        self.stop.store(true, Ordering::Relaxed);
        let summary = self.thread.join().unwrap().unwrap();
        let mut x = vec![[0; 4]; self.tap.audio.available_read()];
        self.tap.audio.pop_slice(&mut x);
        let notes: Vec<_> = std::iter::from_fn(|| self.tap.notes.pop_one()).collect();
        for n in notes.iter().rev() {
            if let Event::Lost(frames) = n.event {
                x.splice(n.at..n.at, vec![[0; 4]; frames as usize]);
            }
        }
        assert_eq!(
            self.console
                .observed
                .ep0_while_streaming
                .load(Ordering::Relaxed),
            0,
            "no control request may be sent while streaming"
        );
        (summary, x)
    }
}

fn config(rate: SampleRate, preset: LatencyPreset) -> EngineConfig {
    EngineConfig {
        sample_rate: rate,
        preset,
        realtime_priority: None,
        ..Default::default()
    }
}

/// Position in the counter pattern, if `f` belongs to it.
fn counter_frame(f: &[i32; 4]) -> Option<u64> {
    let n = ((f[0] as u32) >> 8) as u64 / 4;
    (0..4).all(|c| f[c] == counter_sample(n, c)).then_some(n)
}

#[test]
fn capture_is_bit_exact_and_complete_at_every_rate() {
    let sessions: Vec<_> = SampleRate::ALL
        .into_iter()
        .map(|rate| {
            let s = Session::start(Source::Counter, 90.0, config(rate, LatencyPreset::Normal));
            (rate, s)
        })
        .collect();
    sleep(Duration::from_millis(1500));
    for (rate, s) in sessions {
        let (_, x) = s.finish();
        assert!(x.len() > rate.as_u32() as usize, "{rate:?}: {}", x.len());
        assert_eq!(x[0], [0; 4], "the first moment is silent");
        for (i, f) in x.iter().enumerate().skip(FadeIn::frames(rate.as_u32())) {
            assert_eq!(counter_frame(f), Some(i as u64), "{rate:?} frame {i}");
        }
    }
}

#[test]
fn loopback_returns_every_bit_and_playback_follows_the_console_clock() {
    let s = Session::start(
        Source::Loopback,
        -150.0,
        config(SampleRate::Hz96000, LatencyPreset::Fast),
    );
    sleep(Duration::from_millis(100)); // the start is silent
    let mut sent = 0u64;
    for _ in 0..400 {
        while s.queues.playback_audio.available_write() > 1024 && sent < 96_000 * 3 {
            let n = sent + 1;
            let f = std::array::from_fn(|c| counter_sample(n, c));
            s.queues.playback_audio.push_one(f);
            sent += 1;
        }
        sleep(Duration::from_millis(5));
    }
    let played = s.console.observed.out_frames.load(Ordering::Relaxed);
    let lost = s.queues.stats.capture_lost.load(Ordering::Relaxed);
    assert_eq!(lost, 0);
    let (summary, x) = s.finish();
    let first = x.iter().position(|f| counter_frame(f) == Some(1)).unwrap();
    assert!(first >= LOOPBACK_DELAY_FRAMES);
    let ok = x[first..]
        .iter()
        .zip(1u64..)
        .take_while(|(f, n)| counter_frame(f) == Some(*n))
        .count();
    assert!(ok > 96_000, "only {ok} exact frames");
    // What was sent matches what the console's clock consumed.
    let drift = played as i64 - summary.capture_frames as i64;
    assert!(drift.abs() < 96 * 30, "drift {drift}");
}

#[test]
fn lost_feedback_is_repaired_and_does_not_look_like_lost_audio() {
    let s = Session::start(
        Source::Counter,
        0.0,
        config(SampleRate::Hz44100, LatencyPreset::Normal),
    );
    s.console
        .faults
        .lose_feedback_every
        .store(7, Ordering::Relaxed);
    sleep(Duration::from_millis(1500));
    assert_eq!(s.queues.stats.capture_lost.load(Ordering::Relaxed), 0);
    let (summary, x) = s.finish();
    assert!(summary.feedback.repaired_packets > 100);
    assert!(x
        .iter()
        .enumerate()
        .skip(FadeIn::frames(44_100))
        .all(|(i, f)| counter_frame(f) == Some(i as u64)));
}

#[test]
fn lost_input_is_counted_and_the_recording_keeps_its_length() {
    let s = Session::start(
        Source::Counter,
        50.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    sleep(Duration::from_millis(1100));
    s.console
        .faults
        .lose_capture_blocks
        .store(60, Ordering::Relaxed);
    sleep(Duration::from_millis(1500));
    let lost = s.queues.stats.capture_lost.load(Ordering::Relaxed);
    assert!((472..=488).contains(&lost), "{lost} of 480 frames");
    let (_, x) = s.finish();
    let end = counter_frame(x.last().unwrap()).unwrap() as i64 + 1;
    assert!((x.len() as i64 - end).abs() <= 16, "{} / {end}", x.len());
}

#[test]
fn silence_is_inserted_exactly_where_the_audio_is_missing() {
    let s = Session::start(
        Source::Counter,
        50.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    sleep(Duration::from_millis(1100));
    // 3 transfers of 3 ms.
    s.console
        .faults
        .fail_capture_urbs
        .store(3, Ordering::Relaxed);
    sleep(Duration::from_millis(1500));
    let (_, x) = s.finish();
    let start = FadeIn::frames(48_000);
    let lost = x[start..].iter().filter(|f| **f == [0; 4]).count();
    assert!((424..=440).contains(&lost), "{lost} of 432 frames");
    // Every other frame is where it belongs, up to the accuracy of the count.
    let all = x.iter().enumerate().skip(start);
    for (i, f) in all.filter(|(_, f)| **f != [0; 4]) {
        let n = counter_frame(f).unwrap() as i64;
        assert!((n - i as i64).abs() <= 8, "frame {n} is at {i}");
    }
}

#[test]
fn transfer_errors_do_not_stop_the_stream() {
    let s = Session::start(
        Source::Counter,
        0.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    sleep(Duration::from_millis(300));
    s.console
        .faults
        .fail_capture_urbs
        .store(3, Ordering::Relaxed);
    s.console
        .faults
        .short_capture_urbs
        .store(2, Ordering::Relaxed);
    sleep(Duration::from_millis(700));
    let (summary, x) = s.finish();
    assert_eq!(summary.capture_urb_errors, 3);
    let last = counter_frame(x.last().unwrap()).unwrap();
    assert!(last > 40_000, "stream went on to frame {last}");
}

#[test]
fn stale_sign_bits_are_repaired_in_the_stream() {
    let s = Session::start(
        Source::Tones,
        0.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    s.console
        .faults
        .stale_byte_every
        .store(3, Ordering::Relaxed);
    sleep(Duration::from_millis(1000));
    assert!(s.queues.stats.clicks.load(Ordering::Relaxed) > 100);
    let (_, x) = s.finish();
    // The first ones are needed to recognize the fault.
    let jump = x[12_000..]
        .windows(2)
        .map(|w| (w[1][0] as i64 - w[0][0] as i64).abs())
        .max();
    assert!(jump.unwrap() < 1 << 28, "no clicks left: {jump:?}");
}

#[test]
fn unplugging_ends_the_session_cleanly() {
    let s = Session::start(
        Source::Tones,
        0.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    sleep(Duration::from_millis(300));
    s.console.faults.unplug_ms.store(400, Ordering::Relaxed);
    let summary = s.thread.join().unwrap().unwrap();
    assert!(summary.disconnected);
    assert!(!s.console.is_plugged());
    sleep(Duration::from_millis(450));
    assert!(UsbDevice::open(s.console.discovered()).is_ok());
}

#[test]
fn silent_apps_never_let_the_console_run_dry() {
    let s = Session::start(
        Source::Tones,
        0.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    sleep(Duration::from_millis(1000));
    let underrun = s.console.observed.underrun_ticks.load(Ordering::Relaxed);
    let (summary, _) = s.finish();
    assert_eq!(underrun, 0);
    assert!(summary.playback_frames > 40_000);
}

/// The console halts in the middle of a performance and is started again on the same queues.
#[test]
fn a_halted_console_starts_again_without_losing_the_backend() {
    let cfg = config(SampleRate::Hz96000, LatencyPreset::Normal);
    let console = VirtualConsole::new(Source::Tones, 0.0);
    let queues = StreamQueues::new();
    let mut dev = UsbDevice::open(console.discovered()).unwrap();
    for halt in [&console.faults.halt, &console.faults.stop_input] {
        let before = queues.stats.capture_frames.load(Ordering::Relaxed);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sleep(Duration::from_millis(700));
                halt.store(true, Ordering::Relaxed);
            });
            let stop = Arc::new(AtomicBool::new(false));
            let err = run_usb_streaming_session(&mut dev, cfg, Arc::clone(&queues), stop);
            assert_eq!(err.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        });
        let after = queues.stats.capture_frames.load(Ordering::Relaxed);
        assert!(after - before > 40_000, "{before} to {after}");
        assert!(!queues.playback_running.load(Ordering::Relaxed));
        // An application goes on playing meanwhile.
        queues.playback_audio.push_slice(&[[1 << 20; 4]; 1000]);
    }
    assert_eq!(queues.stats.halts.load(Ordering::Relaxed), 2);
}

/// The way a real console halts: the computer is busy, so its output runs dry.
#[test]
fn the_time_in_which_the_computer_was_blocked_stays_in_the_recording() {
    let cfg = config(SampleRate::Hz48000, LatencyPreset::Normal);
    let console = VirtualConsole::new(Source::Tones, 0.0);
    let tap = Arc::new(Tap::with_capacity(1 << 20));
    let queues = StreamQueues::with_tap(Some(Arc::clone(&tap)));
    let mut dev = UsbDevice::open(console.discovered()).unwrap();
    let begin = Instant::now();
    // Runs on the USB thread.
    let blocked = AtomicBool::new(false);
    *queues.on_capture.lock().unwrap() = Some(Box::new(move || {
        if begin.elapsed() > Duration::from_millis(1200) && !blocked.swap(true, Ordering::Relaxed) {
            sleep(Duration::from_millis(400));
        }
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let err = run_usb_streaming_session(&mut dev, cfg, Arc::clone(&queues), Arc::clone(&stop));
    assert_eq!(err.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            sleep(Duration::from_millis(500));
            stop.store(true, Ordering::Relaxed);
        });
        run_usb_streaming_session(&mut dev, cfg, Arc::clone(&queues), Arc::clone(&stop)).unwrap();
    });
    let real = begin.elapsed().as_secs_f64();
    let mut frames = tap.audio.available_read() as u64;
    while let Some(n) = tap.notes.pop_one() {
        if let Event::Gap(n) | Event::Lost(n) = n.event {
            frames += n;
        }
    }
    // The start of the first session takes about 0.1 s.
    let recorded = frames as f64 / 48_000.0;
    assert!(
        (0.05..0.25).contains(&(real - recorded)),
        "{recorded} of {real} s"
    );
}

#[test]
fn a_console_that_never_sends_is_given_up_only_on_request() {
    let console = VirtualConsole::new(Source::Tones, 0.0);
    let queues = StreamQueues::new();
    let mut dev = UsbDevice::open(console.discovered()).unwrap();
    console.faults.stop_input.store(true, Ordering::Relaxed);
    let cfg = EngineConfig {
        silent_after: Some(Duration::from_millis(300)),
        ..config(SampleRate::Hz48000, LatencyPreset::Normal)
    };
    let stop = Arc::new(AtomicBool::new(false));
    let err = run_usb_streaming_session(&mut dev, cfg, Arc::clone(&queues), stop).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(queues.stats.halts.load(Ordering::Relaxed), 0);
}

#[test]
fn a_refused_sample_rate_is_reported_as_such() {
    let console = VirtualConsole::new(Source::Tones, 0.0);
    console.faults.only_48k.store(true, Ordering::Relaxed);
    let mut dev = UsbDevice::open(console.discovered()).unwrap();
    let cfg = config(SampleRate::Hz96000, LatencyPreset::Normal);
    let stop = Arc::new(AtomicBool::new(false));
    let err = run_usb_streaming_session(&mut dev, cfg, StreamQueues::new(), stop).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn midi_travels_through_both_ports() {
    let s = Session::start(
        Source::Tones,
        0.0,
        config(SampleRate::Hz48000, LatencyPreset::Normal),
    );
    let sent: Vec<u8> = (0..200u8).filter(|b| *b != 0xFD).collect();
    s.queues.midi_out[0].push_slice(&sent);
    s.queues.midi_out[1].push_slice(&sent[..50]);
    sleep(Duration::from_millis(600));
    for (port, want) in [(0, &sent[..]), (1, &sent[..50])] {
        let mut got = vec![0; s.queues.midi_in[port].available_read()];
        s.queues.midi_in[port].pop_slice(&mut got);
        assert_eq!(got, want, "port {port}");
    }
    s.finish();
}

/// The whole way: application, PipeWire, driver, console and back. Needs a session with PipeWire 1.0
/// or later, a session manager and `pw-cat`:
/// `cargo test -p dynacord-usb console_clock -- --ignored --nocapture`
///
/// `DYNACORD_TEST_QUANTUM`, `DYNACORD_TEST_SECS` and `DYNACORD_TEST_RATE` change the defaults.
#[cfg(feature = "pipewire")]
#[test]
#[ignore = "needs a running PipeWire session"]
fn console_clock_passes_every_bit_through_pipewire() {
    use crate::pipewire::PipeWireBridge;
    use dynacord_proto::BusSpeed;
    use std::process::{Child, Command};

    let env = |name: &str, default: u32| {
        std::env::var(name).map_or(default, |v| v.parse().expect("a number"))
    };
    let quantum = env("DYNACORD_TEST_QUANTUM", 128);
    let secs = env("DYNACORD_TEST_SECS", 6);
    let hz = env("DYNACORD_TEST_RATE", 48_000);
    let rate = SampleRate::ALL
        .into_iter()
        .find(|r| r.as_u32() == hz)
        .unwrap();
    // The pattern repeats after 2^22 frames, which is far enough apart to be told apart here.
    let dir = std::env::temp_dir().join(format!("dynacord_exact_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (sent, received) = (dir.join("sent.wav"), dir.join("received.raw"));
    let frames: Vec<_> = (1..=(secs * hz) as u64)
        .map(|n| std::array::from_fn(|c| counter_sample(n, c)))
        .collect();
    crate::diag::write_wav_24bit(&sent, hz, 4, &frames).unwrap();

    let s = Session::start(
        Source::Loopback,
        120.0,
        EngineConfig {
            heartbeat_ms: Some((quantum * 1000 / hz).clamp(1, 3)),
            ..config(rate, LatencyPreset::Normal)
        },
    );
    let bridge = PipeWireBridge::start(
        BusSpeed::HighSpeed,
        rate,
        quantum,
        true,
        Some(3),
        Arc::clone(&s.queues),
    )
    .unwrap();
    sleep(Duration::from_secs(2));
    let pw_cat = |mode: &str, node: &str, file: &std::path::Path| -> Child {
        Command::new("pw-cat")
            .args([mode, "--target", node, "--format", "s32", "--channels", "4"])
            .args(["--channel-map", "FL,FR,RL,RR"])
            .args(["--rate", &hz.to_string()])
            .arg(file)
            .spawn()
            .expect("pw-cat")
    };
    let mut rec = pw_cat("--record", "dynacord_usb_capture_4ch", &received);
    sleep(Duration::from_secs(1));
    let mut play = pw_cat("--playback", "dynacord_usb_playback_4ch", &sent);
    play.wait().unwrap();
    sleep(Duration::from_millis(500));
    unsafe { libc::kill(rec.id() as i32, libc::SIGINT) };
    rec.wait().unwrap();

    let leading = s.queues.console_driving.load(Ordering::Relaxed);
    let latency = s.queues.latency();
    let dropouts = s.queues.stats.dropouts.load(Ordering::Relaxed);
    let missed = s.queues.stats.capture_rebuffers.load(Ordering::Relaxed);
    let played = s.console.take_played();
    drop(bridge);
    s.finish();
    let raw = std::fs::read(&received).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    /// Longest run of consecutive counter frames.
    fn exact(x: &[[i32; 4]]) -> usize {
        let (mut best, mut run, mut next) = (0, 0, 0);
        for f in x {
            let n = counter_frame(f).filter(|n| *n > 0);
            run = match n {
                Some(n) if n == next => run + 1,
                Some(_) => 1,
                None => 0,
            };
            next = n.map_or(0, |n| n + 1);
            best = best.max(run);
        }
        best
    }
    // pw-cat writes an "AU" header of 24 bytes or a plain file, depending on its version, so find
    // the first frame of the pattern instead of assuming a header length.
    let received = (0..16)
        .map(|skip| {
            raw[skip..]
                .chunks_exact(16)
                .map(|b| {
                    std::array::from_fn(|c| i32::from_le_bytes(b[c * 4..][..4].try_into().unwrap()))
                })
                .collect::<Vec<[i32; 4]>>()
        })
        .max_by_key(|x| exact(x))
        .unwrap();
    println!(
        "{hz} Hz, block {quantum}: console got {} and app got {} of {} frames in one exact run; {latency:?}, {dropouts} dropouts, {missed} missed cycles",
        exact(&played),
        exact(&received),
        frames.len()
    );
    assert!(leading, "another device clocks the graph");
    // pw-cat itself may lose its first blocks while its stream starts.
    assert!(exact(&received) >= frames.len() - 4 * quantum as usize);
}
