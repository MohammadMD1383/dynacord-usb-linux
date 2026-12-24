//! The complete USB engine against the virtual console.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{sleep, spawn, JoinHandle};
use std::time::Duration;

use dynacord_proto::{LatencyPreset, SampleRate};

use crate::engine::{run_usb_streaming_session, EngineConfig, SessionSummary, StreamQueues};
use crate::ringbuf::AudioRing;
use crate::usbdevfs::UsbDevice;
use crate::virtual_usb::{counter_sample, Source, VirtualConsole, LOOPBACK_DELAY_FRAMES};

struct Session {
    console: Arc<VirtualConsole>,
    queues: Arc<StreamQueues>,
    tap: Arc<AudioRing>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<std::io::Result<SessionSummary>>,
}

impl Session {
    fn start(source: Source, ppm: f64, cfg: EngineConfig) -> Self {
        let console = VirtualConsole::new(source, ppm);
        let tap = Arc::new(AudioRing::with_capacity(1 << 20));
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

    /// Stops and returns the summary and everything that was captured.
    fn finish(self) -> (SessionSummary, Vec<[i32; 4]>) {
        self.stop.store(true, Ordering::Relaxed);
        let summary = self.thread.join().unwrap().unwrap();
        let mut x = vec![[0; 4]; self.tap.available_read()];
        self.tap.pop_slice(&mut x);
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
        for (i, f) in x.iter().enumerate() {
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
    let jump = x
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
    s.console
        .faults
        .halt_on_underrun
        .store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1000));
    let underrun = s.console.observed.underrun_ticks.load(Ordering::Relaxed);
    let (summary, _) = s.finish();
    assert_eq!(underrun, 0);
    assert!(summary.playback_frames > 40_000);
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
