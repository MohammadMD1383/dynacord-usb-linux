//! `dynacord-usb`: Distro-agnostic Linux userspace USB Audio & dual-port MIDI driver
//! for Dynacord PowerMate 3 / CMS 3 (`VID 0x0562`, `PID 0x03EB`).

mod alsa_loop;
#[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
mod clockmatch;
mod capture;
mod diag;
mod engine;
mod midi_alsa;
mod pipewire;
mod priority;
mod ringbuf;
mod settings;
#[cfg(test)]
mod sim_tests;
mod usbdevfs;
mod virtual_usb;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use dynacord_proto::SampleRate;

use crate::alsa_loop::AlsaLoopbackBridge;
use crate::engine::{run_usb_streaming_session, EngineConfig, StreamQueues};
use crate::midi_alsa::AlsaMidiBridge;
use crate::pipewire::PipeWireBridge;
use crate::settings::Settings;
use crate::usbdevfs::{find_dynacord_devices, UsbDevice};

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

RUN OPTIONS:
  --backend <KIND>      auto (default), pipewire, alsa, none
  --alsa-capture <DEV>  ALSA loopback capture target (default: hw:Loopback,1,0)
  --alsa-playback <DEV> ALSA loopback playback source (default: hw:Loopback,1,1)
  --no-midi             Disable ALSA Sequencer MIDI ports
  --once                Exit instead of waiting for hotplug reconnect

DOCTOR OPTIONS:
  --save <FILE>         Save full diagnostic report to FILE

TEST-TONE OPTIONS:
  --seconds <N>         Duration in seconds (default: 5)
  --freq <HZ>           Base sine frequency for Ch 0 (default: 440)
  --gain <DB>           Sine amplitude in dBFS (default: -12)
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

#[allow(clippy::too_many_arguments)]
fn run_daemon(
    settings: Settings,
    backend: AudioBackendKind,
    alsa_cap_dev: &str,
    alsa_pb_dev: &str,
    enable_midi: bool,
    once: bool,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<()> {
    let Settings {
        rate,
        preset,
        quantum,
        split_devices,
        ..
    } = settings;
    let mut waited_msg_printed = false;

    while !stop_flag.load(Ordering::Relaxed) {
        let devices = find_dynacord_devices()?;
        let Some(info) = devices.into_iter().next() else {
            if once {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No Dynacord USB device (0562:03eb) found",
                ));
            }
            if !waited_msg_printed {
                eprintln!("[dynacord-usb] Waiting for Dynacord PowerMate 3 / CMS 3 (0562:03eb)...");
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

        let mut dev = match UsbDevice::open(info) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[dynacord-usb] Open failed: {e}");
                if once {
                    return Err(e);
                }
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        let speed = dev.endpoints.speed;
        let effective_rate = if rate.is_supported(speed) {
            rate
        } else {
            eprintln!(
                "[dynacord-usb] {} Hz unsupported in USB 1.1 Full-Speed mode; falling back to 48000 Hz",
                rate.as_u32()
            );
            SampleRate::Hz48000
        };

        let queues = StreamQueues::new();

        // Start audio backend
        let mut _pw_bridge: Option<PipeWireBridge> = None;
        let mut _alsa_bridge: Option<AlsaLoopbackBridge> = None;

        match backend {
            AudioBackendKind::Auto => {
                match PipeWireBridge::start(
                    speed,
                    effective_rate,
                    quantum,
                    split_devices,
                    Arc::clone(&queues),
                ) {
                    Ok(pw) => {
                        eprintln!(
                            "[dynacord-usb] PipeWire Audio active: {}ch @ {} Hz (quantum={} fr)",
                            speed.channels(),
                            effective_rate.as_u32(),
                            quantum
                        );
                        _pw_bridge = Some(pw);
                    }
                    Err(e) => {
                        eprintln!("[dynacord-usb] PipeWire unavailable ({e}).");
                        eprintln!(
                            "[dynacord-usb] Tip: If running on a non-PipeWire system, load `sudo modprobe snd-aloop` and pass `--backend alsa`."
                        );
                        if once {
                            return Err(e);
                        }
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                }
            }
            AudioBackendKind::PipeWire => {
                let pw = PipeWireBridge::start(
                    speed,
                    effective_rate,
                    quantum,
                    split_devices,
                    Arc::clone(&queues),
                )?;
                eprintln!(
                    "[dynacord-usb] PipeWire Audio active: {}ch @ {} Hz (quantum={} fr)",
                    speed.channels(),
                    effective_rate.as_u32(),
                    quantum
                );
                _pw_bridge = Some(pw);
            }
            AudioBackendKind::AlsaLoopback => {
                let ab = AlsaLoopbackBridge::start(
                    alsa_cap_dev,
                    alsa_pb_dev,
                    speed,
                    effective_rate,
                    quantum,
                    Arc::clone(&queues),
                    Arc::clone(&stop_flag),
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
        let mut _midi_bridge: Option<AlsaMidiBridge> = None;
        if enable_midi && (dev.endpoints.midi_in.is_some() || dev.endpoints.midi_out.is_some()) {
            match AlsaMidiBridge::start(Arc::clone(&queues), Arc::clone(&stop_flag)) {
                Ok(m) => {
                    eprintln!(
                        "[dynacord-usb] ALSA Sequencer MIDI active (client {}): port {} 'DYNACORD USB-MIDI', port {} 'DYNACORD SystemCtrl'",
                        m.client_id, m.port_ids[0], m.port_ids[1]
                    );
                    _midi_bridge = Some(m);
                }
                Err(e) => {
                    eprintln!("[dynacord-usb] Warning: ALSA Sequencer MIDI unavailable ({e}); continuing with audio only.");
                }
            }
        }

        let cfg = EngineConfig {
            sample_rate: effective_rate,
            preset,
            enable_midi: _midi_bridge.is_some(),
            realtime_priority: Some(70),
            priority_mode: settings.priority,
            buffer_ms: settings.buffer_ms,
            ..EngineConfig::default()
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

        let res =
            run_usb_streaming_session(&mut dev, cfg, Arc::clone(&queues), Arc::clone(&stop_flag));

        // Drop PipeWire / ALSA / MIDI bridges cleanly before waiting for replug
        drop(_midi_bridge);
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
        thread::sleep(Duration::from_secs(1));
    }

    Ok(())
}

fn run_config(settings: Settings, changed: bool) -> io::Result<()> {
    if changed {
        println!("Saved to {}", settings.save()?.display());
    }
    print!("{}", settings.to_text());
    if changed {
        println!("\nRestart the driver to apply: systemctl --user restart dynacord-usb.service");
    }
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
    let saved = settings;
    let mut backend = AudioBackendKind::Auto;
    let mut alsa_cap = "hw:Loopback,1,0".to_string();
    let mut alsa_pb = "hw:Loopback,1,1".to_string();
    let mut enable_midi = true;
    let mut once = false;
    let mut save_path: Option<PathBuf> = None;
    let mut wav_path: Option<PathBuf> = None;
    let mut seconds: Option<u64> = None;
    let mut freq: f32 = 440.0;
    let mut gain_db: f32 = -12.0;
    let mut send_test_note = false;
    let mut soft_reset = false;

    let mut i = 2usize;
    while i < args.len() {
        let a = args[i].as_str();
        let parsed: Result<(), String> = match a {
            "--rate" | "--preset" | "--quantum" | "--buffer" | "--priority" | "--devices" => {
                next_arg(&args, &mut i, a).and_then(|v| settings.set(&a[2..], &v))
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
        "config" => run_config(settings, settings != saved),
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
