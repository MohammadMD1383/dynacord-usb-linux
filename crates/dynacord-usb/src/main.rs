//! `dynacord-usb`: Distro-agnostic Linux userspace USB Audio & dual-port MIDI driver
//! for Dynacord PowerMate 3 / CMS 3 (`VID 0x0562`, `PID 0x03EB`).

mod alsa_loop;
mod capture;
mod client;
#[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
mod clockmatch;
mod diag;
mod engine;
mod health;
mod midi_alsa;
mod pipewire;
mod priority;
mod recorder;
mod ringbuf;
mod service;
mod settings;
#[cfg(test)]
mod sim_tests;
mod tap;
mod usbdevfs;
mod virtual_usb;
mod wav;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use dynacord_proto::SampleRate;

use crate::alsa_loop::AlsaLoopbackBridge;
use crate::engine::{run_usb_streaming_session, EngineConfig, SessionSummary, StreamQueues};
use crate::health::EventLog;
use crate::midi_alsa::AlsaMidiBridge;
use crate::pipewire::PipeWireBridge;
use crate::service::Service;
use crate::settings::{Clock, Settings};
use crate::usbdevfs::{find_dynacord_devices, UsbDevice};
use crate::virtual_usb::{Source, VirtualConsole};

static GLOBAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    GLOBAL_STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioBackendKind {
    Auto,
    PipeWire,
    AlsaLoopback,
    None,
}

fn print_usage() {
    eprintln!(
        "dynacord-usb v{} — Linux driver for Dynacord PowerMate 3 / CMS 3 (0562:03eb)

USAGE:
  dynacord-usb <COMMAND> [OPTIONS]

COMMANDS:
  run           Start the full-duplex USB Audio + dual-port MIDI driver daemon
  config        Show the saved settings; with options, change and save them
  status        Show levels, dropouts, delay and the last events of the running driver
  record        `record start` / `record stop`: record all inputs to a WAV file
  mark          `mark [NAME]`: set a marker in the running recording
  report        Status, settings and events as text for a problem report (--save FILE)
  doctor        Dump USB descriptors, verify endpoints, and run EP0 protocol probes
  test-tone     Standalone 4-ch sine playback (USB 1-4) + capture WAV/dBFS verifier
  midi-monitor  Monitor dual-port M4_M4_C1 MIDI IN and optionally send a test note
  reset         Perform a USB port reset (or --soft vendor 'r' reset)

COMMON OPTIONS (defaults come from the saved settings, see `config`):
  --rate <HZ>           Sample rate: 44100, 48000 (default), 88200, 96000
  --preset <NAME>       Latency preset: highspeed (1ms), rapid (2ms), fast (2ms),
                        normal (3ms, default), relaxed-normal (4ms), relaxed (5ms)
  --quantum <FRAMES>    PipeWire/ALSA period frames (default: 256)
  --buffer <MS|auto>    USB queue length. More = safer, less = lower delay (default: auto)
  --priority <MODE>     If the PC is too busy for clean audio: ask (default) = ask for the
                        password once after dropouts, always = ask at start, never
  --devices <all|main>  all (default) = also show each channel and pair as its own device,
                        main = only the two four-channel devices
  --clock <MODE>        follow (default) = resample to follow the computer's audio clock,
                        console = EXPERIMENTAL: the console is the clock, no resampling
  --margin <MS>         Output safety margin with `--clock console` (default: 3)
  --repair <on|off>     Repair clicks that some consoles send on inputs 1 and 3 (default: on)
  --record <MODE>       manual (default), auto = always record while the console is connected
  --record-dir <DIR>    Folder for recordings (default: Dynacord in your music folder)
  --record-preroll <S>  Seconds before `record start` that are kept too (default: 30)
  --record-split <MIN>  Begin a new file after this time (default: 0 = never)

RUN OPTIONS:
  --backend <KIND>      auto (default), pipewire, alsa, none
  --alsa-capture <DEV>  ALSA loopback capture target (default: hw:Loopback,1,0)
  --alsa-playback <DEV> ALSA loopback playback source (default: hw:Loopback,1,1)
  --no-midi             Disable ALSA Sequencer MIDI ports
  --once                Exit instead of waiting for hotplug reconnect
  --virtual[=KIND]      Try the driver without a console: tones (default), loopback

STATUS OPTIONS:
  --json                One line of JSON for scripts
  --watch               Refresh until Ctrl+C

DOCTOR OPTIONS:
  --save <FILE>         Save full diagnostic report to FILE

TEST-TONE OPTIONS:
  --seconds <N>         Duration in seconds (default: 5)
  --freq <HZ>           Base sine frequency for Ch 0 (default: 440)
  --gain <DB>           Sine amplitude in dBFS (default: -30, fades in)
  --wav <FILE>          Save captured audio to a 24-bit multi-channel WAV file

MIDI-MONITOR OPTIONS:
  --seconds <N>         Duration in seconds (default: 30)
  --send-test-note      Send a C4 Note On / Note Off test message on Port 1

RESET OPTIONS:
  --soft                Send vendor EP0 software reset (bRequest = 0x72 'r')
",
        env!("CARGO_PKG_VERSION")
    );
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("Missing value for {flag}"))
}

fn make_stop_watcher() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&flag);
    thread::spawn(move || {
        while !GLOBAL_STOP.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(25));
        }
        f2.store(true, Ordering::SeqCst);
    });
    flag
}

fn run_daemon(
    settings: Settings,
    backend: AudioBackendKind,
    alsa_cap_dev: &str,
    alsa_pb_dev: &str,
    enable_midi: bool,
    once: bool,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<()> {
    let service = Service::start(
        settings,
        EventLog::new(health::default_log_path()),
        Arc::clone(&stop_flag),
    )?;
    for text in diag::old_copies() {
        eprintln!("[dynacord-usb] Warning: {text}");
        service.log.add(health::Kind::Problem, text);
    }
    let _socket = match service.listen() {
        Ok(s) => Some(s),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Err(e),
        Err(e) => {
            eprintln!("[dynacord-usb] Warning: `status` and the control center will not work: {e}");
            None
        }
    };
    service.resume_recording();
    let res = run_sessions(
        &service,
        backend,
        alsa_cap_dev,
        alsa_pb_dev,
        enable_midi,
        once,
        &stop_flag,
    );
    service.shut_down();
    res
}

/// The sound devices in PipeWire. They come back by themselves when PipeWire does, while the USB
/// stream and the recorder go on.
struct PipeWireKeeper {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PipeWireKeeper {
    fn start(
        service: &Arc<Service>,
        queues: &Arc<StreamQueues>,
        connect: impl Fn() -> io::Result<PipeWireBridge> + Send + 'static,
    ) -> (Self, io::Result<()>) {
        let first = connect();
        let result = match &first {
            Ok(_) => Ok(()),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        };
        service.set_audio_server(result.as_ref().err().map(|e| e.to_string()));
        let mut bridge = first.ok();
        let stop = Arc::new(AtomicBool::new(false));
        let (service, queues, stopped) =
            (Arc::clone(service), Arc::clone(queues), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            let (mut ticks, mut failed) = (0u32, 0u32);
            while !stopped.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                if queues.backend_failed.swap(false, Ordering::AcqRel) {
                    bridge = None;
                    queues.console_driving.store(false, Ordering::Relaxed);
                    service.set_audio_server(Some("it has stopped".into()));
                    ticks = 0;
                }
                ticks += 1;
                // Each attempt asks RTKit for priority, and it refuses a user who asks too often. That
                // would leave PipeWire itself without priority when it comes back.
                let pause = if failed < 3 { 20 } else { 100 };
                if bridge.is_none() && ticks >= pause {
                    ticks = 0;
                    bridge = connect().ok();
                    failed = if bridge.is_some() { 0 } else { failed + 1 };
                    if bridge.is_some() {
                        service.set_audio_server(None);
                    }
                }
            }
        });
        let thread = Some(thread);
        (Self { stop, thread }, result)
    }
}

impl Drop for PipeWireKeeper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What an error of the USB connection means, and what to do about it.
fn explain(e: &io::Error) -> String {
    let text = match e.raw_os_error() {
        Some(libc::ENOSPC) => {
            "This USB connection has no room for the console's sound. Unplug other USB sound and \
             video devices, or use another USB port"
        }
        Some(libc::EBUSY) => {
            "Another program is using the console, for example a test that still runs, or a virtual \
             machine. Close it"
        }
        Some(libc::ETIMEDOUT | libc::EPIPE | libc::EPROTO | libc::EILSEQ | libc::EIO) => {
            "The console does not answer. If this goes on, switch it off and on, and try another \
             cable and USB port"
        }
        _ => return format!("Error: {e}"),
    };
    format!("{text} ({e})")
}

/// Streams whenever a console is connected, until `stop_flag`.
fn run_sessions(
    service: &Arc<Service>,
    backend: AudioBackendKind,
    alsa_cap_dev: &str,
    alsa_pb_dev: &str,
    enable_midi: bool,
    once: bool,
    stop_flag: &Arc<AtomicBool>,
) -> io::Result<()> {
    let mut waited_msg_printed = false;
    // Kept across sessions: applications stay connected to the MIDI ports.
    let midi_queues = StreamQueues::new();
    let mut midi_bridge: Option<AlsaMidiBridge> = None;
    // Sessions in a row in which the console never sent audio.
    let mut silent_sessions = 0u32;
    // A sample rate that this console refused.
    let mut refused_rate: Option<SampleRate> = None;
    let mut last_open_error = String::new();
    // Failed starts in a row.
    let mut failed_starts = 0u64;

    while !stop_flag.load(Ordering::Relaxed) {
        // Before reading the settings, so that a change made from here on restarts the session.
        service.interrupt.store(false, Ordering::SeqCst);
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }
        let settings = service.settings();
        let Settings {
            rate,
            preset,
            quantum,
            split_devices,
            ..
        } = settings;
        let console_margin_ms = (settings.clock == Clock::Console).then_some(settings.margin_ms);
        let devices = find_dynacord_devices()?;
        let Some(info) = devices.into_iter().next() else {
            if once {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No Dynacord USB device (0562:03eb) found",
                ));
            }
            refused_rate = None;
            failed_starts = 0;
            if !waited_msg_printed {
                eprintln!("[dynacord-usb] Waiting for Dynacord PowerMate 3 / CMS 3 (0562:03eb). Not found? Switch the mixer off, connect USB, switch it on.");
                service.set_message("Waiting for the console");
                waited_msg_printed = true;
            }
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        waited_msg_printed = false;

        eprintln!(
            "[dynacord-usb] Found {} ({}) at {} ({} Mbps / {:?})",
            if info.product.is_empty() {
                "Dynacord USB Audio"
            } else {
                &info.product
            },
            info.bcd_device,
            info.dev_node.display(),
            info.speed_mbps,
            info.speed
        );

        let name = if info.product.is_empty() {
            "Dynacord console".to_string()
        } else {
            info.product.clone()
        };
        let mut dev = match UsbDevice::open(info) {
            Ok(d) => d,
            Err(e) => {
                let text = format!("The console cannot be used: {e}");
                if text != last_open_error {
                    eprintln!("[dynacord-usb] {text}");
                }
                service.set_message(&text);
                last_open_error = text;
                if once {
                    return Err(e);
                }
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        let speed = dev.endpoints.speed;
        let effective_rate = if refused_rate == Some(rate) {
            SampleRate::Hz48000
        } else if rate.is_supported(speed) {
            rate
        } else {
            eprintln!(
                "[dynacord-usb] {} Hz unsupported in USB 1.1 Full-Speed mode; falling back to 48000 Hz",
                rate.as_u32()
            );
            SampleRate::Hz48000
        };

        // When the console leads, each USB transfer may start a block, so none may be longer than one.
        let hz = effective_rate.as_u32();
        let (quantum, heartbeat_ms) = match console_margin_ms {
            Some(_) => {
                let quantum = quantum.max(hz / 750);
                let block_ms = (quantum * 1000 / hz).max(1);
                (quantum, Some(preset.heartbeat_ms().min(block_ms)))
            }
            None => (quantum, None),
        };
        let queues = midi_queues.next_session(Some(Arc::clone(&service.recorder.tap)));

        // Take the console first: if another program has it, no devices must appear.
        if let Err(e) = dev.claim_all() {
            let text = format!("The console cannot be used: {e}");
            if text != last_open_error {
                eprintln!("[dynacord-usb] {text}");
            }
            service.set_message(&text);
            last_open_error = text;
            if once {
                return Err(e);
            }
            thread::sleep(Duration::from_secs(2));
            continue;
        }
        last_open_error.clear();

        // Start audio backend
        let mut _pw_bridge: Option<PipeWireKeeper> = None;
        let mut _alsa_bridge: Option<AlsaLoopbackBridge> = None;

        match backend {
            AudioBackendKind::Auto | AudioBackendKind::PipeWire => {
                let q = Arc::clone(&queues);
                let connect = move || {
                    PipeWireBridge::start(
                        speed,
                        effective_rate,
                        quantum,
                        split_devices,
                        console_margin_ms,
                        Arc::clone(&q),
                    )
                };
                let (keeper, result) = PipeWireKeeper::start(service, &queues, connect);
                match result {
                    Ok(()) => eprintln!(
                        "[dynacord-usb] PipeWire Audio active: {}ch @ {} Hz (quantum={} fr)",
                        speed.channels(),
                        effective_rate.as_u32(),
                        quantum
                    ),
                    Err(e) if once || backend == AudioBackendKind::PipeWire => return Err(e),
                    Err(_) => eprintln!(
                        "[dynacord-usb] Tip: If running on a non-PipeWire system, load `sudo modprobe snd-aloop` and pass `--backend alsa`."
                    ),
                }
                _pw_bridge = Some(keeper);
            }
            AudioBackendKind::AlsaLoopback => {
                let ab = AlsaLoopbackBridge::start(
                    alsa_cap_dev,
                    alsa_pb_dev,
                    speed,
                    effective_rate,
                    quantum,
                    Arc::clone(&queues),
                    Arc::clone(&service.interrupt),
                )?;
                eprintln!(
                    "[dynacord-usb] ALSA Loopback active: cap={} pb={} ({}ch @ {} Hz)",
                    alsa_cap_dev,
                    alsa_pb_dev,
                    speed.channels(),
                    effective_rate.as_u32()
                );
                _alsa_bridge = Some(ab);
            }
            AudioBackendKind::None => {
                eprintln!("[dynacord-usb] Audio backend disabled (--backend none)");
            }
        }

        // Start ALSA Sequencer dual-port MIDI bridge (best-effort if /dev/snd/seq is missing)
        if midi_bridge.is_none()
            && enable_midi
            && (dev.endpoints.midi_in.is_some() || dev.endpoints.midi_out.is_some())
        {
            match AlsaMidiBridge::start(Arc::clone(&midi_queues), Arc::clone(stop_flag)) {
                Ok(m) => {
                    eprintln!(
                        "[dynacord-usb] ALSA Sequencer MIDI active (client {}): port {} 'DYNACORD USB-MIDI', port {} 'DYNACORD SystemCtrl'",
                        m.client_id, m.port_ids[0], m.port_ids[1]
                    );
                    midi_bridge = Some(m);
                }
                Err(e) => {
                    eprintln!("[dynacord-usb] Warning: ALSA Sequencer MIDI unavailable ({e}); continuing with audio only.");
                }
            }
        }

        let cfg = EngineConfig {
            sample_rate: effective_rate,
            preset,
            enable_midi: midi_bridge.is_some(),
            realtime_priority: Some(70),
            priority_mode: settings.priority,
            buffer_ms: settings.buffer_ms,
            repair_clicks: settings.repair,
            heartbeat_ms,
            // Leave a console alone whose input stays dead: its outputs may still work.
            silent_after: (silent_sessions < 3).then_some(Duration::from_secs(2)),
        };

        eprintln!(
            "[dynacord-usb] Streaming started: {:?} {}ch @ {} Hz, preset={} ({}ms / {} OUT URBs)",
            speed,
            speed.channels(),
            effective_rate.as_u32(),
            preset.label(),
            preset.heartbeat_ms(),
            preset.out_urb_count()
        );

        let channels = speed.channels();
        service.session_started(&queues, &name, hz, channels);
        if settings.record_auto && !service.recorder.is_recording() {
            // A failure is in the event log.
            let _ = service.recorder.set_recording(true);
        }

        let res =
            stream_until_stopped(service, &mut dev, cfg, &queues, console_margin_ms.is_some());
        let received = queues.stats.capture_frames.load(Ordering::Relaxed) > 0;
        failed_starts = if res.is_err() && !received {
            failed_starts + 1
        } else {
            0
        };
        match &res {
            Err(e) if is_silence(e) && !received => silent_sessions += 1,
            Err(e) if e.kind() == io::ErrorKind::Unsupported && effective_rate == rate => {
                let text = format!("{e}; using 48000 Hz");
                eprintln!("[dynacord-usb] {text}");
                service.log.add(health::Kind::Problem, text);
                refused_rate = Some(rate);
            }
            _ => silent_sessions = 0,
        }
        service.session_ended(match &res {
            Ok(summary) => Ok(summary.disconnected),
            Err(e) => Err(explain(e)),
        });

        // Drop the PipeWire / ALSA bridges cleanly before waiting for replug
        drop(_pw_bridge);
        drop(_alsa_bridge);
        if backend != AudioBackendKind::None {
            let st = &queues.stats;
            eprintln!(
                "[dynacord-usb] Backend: playback rebuffers={} overruns={}, capture rebuffers={}, USB dropouts={}, console clock {:+} ppm",
                st.playback_rebuffers.load(Ordering::Relaxed),
                queues.playback_audio.overruns.load(Ordering::Relaxed),
                st.capture_rebuffers.load(Ordering::Relaxed),
                st.dropouts.load(Ordering::Relaxed),
                st.capture_ppm.load(Ordering::Relaxed) as i64,
            );
        }

        match res {
            Ok(summary) => {
                eprintln!(
                    "[dynacord-usb] Session stopped (disconnected={}): IN={} fr, OUT={} fr, FB valid={} repaired={} invalid={}",
                    summary.disconnected,
                    summary.capture_frames,
                    summary.playback_frames,
                    summary.feedback.valid_packets,
                    summary.feedback.repaired_packets,
                    summary.feedback.invalid_packets
                );
            }
            Err(e) => {
                eprintln!("[dynacord-usb] Streaming error: {e}");
                if once {
                    return Err(e);
                }
            }
        }

        if once || stop_flag.load(Ordering::Relaxed) {
            break;
        }
        // Slower after several failures: each start asks RTKit for priority, and it refuses a user
        // who asks more than 25 times in 20 s.
        let until = Instant::now() + Duration::from_secs(failed_starts.clamp(3, 7) - 2);
        while Instant::now() < until && !service.interrupt.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
        }
    }

    Ok(())
}

/// Whether the engine saw the console stop. A console that is still starting reports the system's own
/// "timed out", which is something else.
fn is_silence(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::TimedOut && e.raw_os_error().is_none()
}

/// One connection to the console. A console that halts is started again at once, while the audio and
/// MIDI devices stay, so that a recording application keeps its connections.
fn stream_until_stopped(
    service: &Service,
    dev: &mut UsbDevice,
    mut cfg: EngineConfig,
    queues: &Arc<StreamQueues>,
    console_clock: bool,
) -> io::Result<SessionSummary> {
    /// Pauses in ms after halts in quick succession. The sound is off meanwhile, so they are short.
    const PAUSE_MS: [u64; 4] = [120, 500, 1000, 2000];
    let mut halts = 0usize;
    loop {
        let started = Instant::now();
        let interrupt = Arc::clone(&service.interrupt);
        let res = run_usb_streaming_session(dev, cfg, Arc::clone(queues), interrupt);
        let received = queues.stats.capture_frames.load(Ordering::Relaxed) > 0;
        match &res {
            Err(e) if is_silence(e) && received => {
                if started.elapsed() > Duration::from_secs(5) {
                    halts = 0;
                }
                let mut pause = PAUSE_MS[halts.min(PAUSE_MS.len() - 1)];
                if console_clock {
                    // Everything that plays through the console's clock stands still meanwhile.
                    pause = pause.min(1000);
                }
                halts += 1;
                eprintln!("[dynacord-usb] {e}; starting it again");
                let until = Instant::now() + Duration::from_millis(pause);
                while Instant::now() < until {
                    if service.interrupt.load(Ordering::Relaxed) {
                        return res;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                // The console worked before, so it must come back. Nobody has measured how long that
                // can take, so wait longer each time.
                cfg.silent_after = Some(Duration::from_secs(halts.min(4) as u64));
            }
            _ => return res,
        }
    }
}

fn run_config(settings: Settings, changes: &[(String, String)]) -> io::Result<()> {
    if !changes.is_empty() {
        let mut running = false;
        for (key, value) in changes {
            let request = serde_json::json!({ "cmd": "set", "key": key, "value": value });
            running = client::ask(&request).map_err(io::Error::other)?.is_some();
        }
        if running {
            println!("Saved and applied to the running driver\n");
        } else {
            println!("Saved to {}\n", settings.save()?.display());
        }
    }
    print!("{}", settings.to_text());
    Ok(())
}

fn run_reset(soft: bool) -> io::Result<()> {
    let devices = find_dynacord_devices()?;
    let info = devices.into_iter().next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "No Dynacord USB device (0562:03eb) found",
        )
    })?;
    let dev = UsbDevice::open(info)?;
    if soft {
        println!("Sending Ploytec vendor soft reset (0x40, bRequest=0x72 'r')...");
        dev.soft_reset()?;
        println!("Soft reset sent. The device may re-enumerate on the USB bus.");
    } else {
        println!("Issuing Linux USBDEVFS_RESET port reset...");
        dev.reset_device()?;
        println!("USB port reset complete.");
    }
    Ok(())
}

fn main() -> ExitCode {
    install_signal_handlers();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || matches!(args[1].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let cmd = args[1].as_str();
    let mut settings = Settings::load();
    let mut changes: Vec<(String, String)> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let (mut as_json, mut watch) = (false, false);
    let mut backend = AudioBackendKind::Auto;
    let mut alsa_cap = "hw:Loopback,1,0".to_string();
    let mut alsa_pb = "hw:Loopback,1,1".to_string();
    let mut enable_midi = true;
    let mut once = false;
    let mut save_path: Option<PathBuf> = None;
    let mut wav_path: Option<PathBuf> = None;
    let mut seconds: Option<u64> = None;
    let mut freq: f32 = 440.0;
    let mut gain_db: f32 = -30.0;
    let mut send_test_note = false;
    let mut soft_reset = false;

    let mut i = 2usize;
    while i < args.len() {
        let a = args[i].as_str();
        let parsed: Result<(), String> = match a {
            _ if a
                .strip_prefix("--")
                .is_some_and(|k| settings::KEYS.contains(&k)) =>
            {
                next_arg(&args, &mut i, a).and_then(|v| {
                    settings.set(&a[2..], &v)?;
                    changes.push((a[2..].to_string(), v));
                    Ok(())
                })
            }
            "--virtual" | "--virtual=tones" | "--virtual=loopback" => {
                let source = a.split_once('=').and_then(|(_, k)| Source::from_name(k));
                // A crystal is never exactly right.
                virtual_usb::install(&VirtualConsole::new(source.unwrap_or(Source::Tones), 40.0));
                Ok(())
            }
            "--json" => {
                as_json = true;
                Ok(())
            }
            "--watch" => {
                watch = true;
                Ok(())
            }
            "--backend" => next_arg(&args, &mut i, a).and_then(|v| {
                backend = match v.to_ascii_lowercase().as_str() {
                    "auto" => AudioBackendKind::Auto,
                    "pipewire" | "pw" => AudioBackendKind::PipeWire,
                    "alsa" | "loopback" => AudioBackendKind::AlsaLoopback,
                    "none" => AudioBackendKind::None,
                    _ => return Err(format!("Unknown backend '{v}'")),
                };
                Ok(())
            }),
            "--alsa-capture" => next_arg(&args, &mut i, a).map(|v| alsa_cap = v),
            "--alsa-playback" => next_arg(&args, &mut i, a).map(|v| alsa_pb = v),
            "--no-midi" => {
                enable_midi = false;
                Ok(())
            }
            "--once" => {
                once = true;
                Ok(())
            }
            "--save" => next_arg(&args, &mut i, a).map(|v| save_path = Some(PathBuf::from(v))),
            "--wav" => next_arg(&args, &mut i, a).map(|v| wav_path = Some(PathBuf::from(v))),
            "--seconds" => next_arg(&args, &mut i, a).and_then(|v| {
                seconds = Some(
                    v.parse()
                        .map_err(|_| format!("Invalid --seconds value '{v}'"))?,
                );
                Ok(())
            }),
            "--freq" => next_arg(&args, &mut i, a).and_then(|v| {
                freq = v
                    .parse()
                    .map_err(|_| format!("Invalid --freq value '{v}'"))?;
                Ok(())
            }),
            "--gain" => next_arg(&args, &mut i, a).and_then(|v| {
                gain_db = v
                    .parse()
                    .map_err(|_| format!("Invalid --gain value '{v}'"))?;
                Ok(())
            }),
            "--send-test-note" => {
                send_test_note = true;
                Ok(())
            }
            "--soft" => {
                soft_reset = true;
                Ok(())
            }
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            word if !word.starts_with('-') && matches!(cmd, "record" | "mark" | "fault") => {
                words.push(word.to_string());
                Ok(())
            }
            other => Err(format!("Unknown argument '{other}'")),
        };

        if let Err(msg) = parsed {
            eprintln!("Error: {msg}");
            return ExitCode::from(2);
        }
        i += 1;
    }

    let stop_flag = make_stop_watcher();
    let res = match cmd {
        "config" => run_config(settings, &changes),
        "status" => client::run_status(as_json, watch, &stop_flag),
        "record" => match words.first().map(String::as_str) {
            Some("start") => client::run_record(true),
            Some("stop") => client::run_record(false),
            _ => {
                eprintln!("Use `dynacord-usb record start` or `dynacord-usb record stop`");
                return ExitCode::from(2);
            }
        },
        "mark" => client::run_mark(&words.join(" ")),
        "report" => client::run_report(save_path.as_deref()),
        // Only for the virtual console, see docs/control_socket.md.
        "fault" => client::run_fault(
            words.first().map_or("", String::as_str),
            words.get(1).and_then(|n| n.parse().ok()).unwrap_or(1),
        ),
        "doctor" => diag::run_doctor(save_path.as_deref()),
        "test-tone" => diag::run_test_tone(
            settings.rate,
            settings.preset,
            settings.buffer_ms,
            seconds.unwrap_or(5),
            freq,
            gain_db,
            wav_path.as_deref(),
            stop_flag,
        ),
        "midi-monitor" => diag::run_midi_monitor(seconds.unwrap_or(30), send_test_note, stop_flag),
        "run" => run_daemon(
            settings,
            backend,
            &alsa_cap,
            &alsa_pb,
            enable_midi,
            once,
            stop_flag,
        ),
        "reset" => run_reset(soft_reset),
        other => {
            eprintln!("Unknown command '{other}'. Run `dynacord-usb --help` for usage.");
            return ExitCode::from(2);
        }
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
