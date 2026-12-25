//! Built-in hardware bring-up and diagnostic tools designed for reliable first-plug verification:
//! - `doctor`: full descriptor hex dump, endpoint map, and EP0 probe (`0x56`, `0x49`, `SET_CUR`/`GET_CUR`)
//! - `test-tone`: standalone 4-channel sine generator (USB 1..4) + 4-channel WAV capture + live dBFS meters
//! - `midi-monitor`: live dual-port `M4_M4_C1` MIDI RX/TX inspector

use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use dynacord_proto::dma_i2s::calc_bulk_in_urb_size;
use dynacord_proto::pcm24::{f32_to_s32_24, s32_24_to_f32};
use dynacord_proto::{
    BusSpeed, LatencyPreset, SampleRate, CAPTURE_CHANNEL_NAMES, MIDI_PORT_NAMES,
    PLAYBACK_CHANNEL_NAMES,
};

use crate::engine::{run_usb_streaming_session, EngineConfig, StreamQueues};
use crate::usbdevfs::{find_dynacord_devices, list_vendor_devices, UsbDevice};

/// Format a hex dump of raw USB descriptors for diagnostic logging.
fn format_hex_dump(bytes: &[u8]) -> String {
    let mut s = String::new();
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let _ = write!(s, "  {:04x}: ", row * 16);
        for b in chunk {
            let _ = write!(s, "{:02x} ", b);
        }
        s.push('\n');
    }
    s
}

/// Files from `install.sh` that take precedence over an installed package, with the commands that
/// remove them.
pub fn old_copies() -> Vec<String> {
    if !Path::new("/usr/bin/dynacord-usb").exists() {
        return Vec::new();
    }
    let unit = std::env::var_os("HOME")
        .map(|h| Path::new(&h).join(".config/systemd/user/dynacord-usb.service"));
    let user_unit = unit
        .filter(|p| p.exists())
        .map(|p| (p.display().to_string(), "rm"));
    [
        "/usr/local/bin/dynacord-usb",
        "/etc/udev/rules.d/60-dynacord-usb.rules",
    ]
    .into_iter()
    .filter(|p| Path::new(p).exists())
    .map(|p| (p.to_string(), "sudo rm"))
    .chain(user_unit)
    .map(|(p, rm)| format!("An older copy hides the installed package: {p}. Remove it: {rm} '{p}'"))
    .collect()
}

/// Run `dynacord-usb doctor [--save <file>]`: comprehensive hardware & system health check.
pub fn run_doctor(save_path: Option<&Path>) -> io::Result<()> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== dynacord-usb doctor (v{}) ===",
        env!("CARGO_PKG_VERSION")
    );

    // Environment checks
    let seq_exists = Path::new("/dev/snd/seq").exists();
    let pw_runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(|d| Path::new(&d).join("pipewire-0").exists())
        .unwrap_or(false);
    let _ = writeln!(out, "System checks:");
    let _ = writeln!(
        out,
        "  PipeWire socket ($XDG_RUNTIME_DIR/pipewire-0): {}",
        if pw_runtime {
            "FOUND"
        } else {
            "not found (or running under sudo)"
        }
    );
    let _ = writeln!(
        out,
        "  ALSA Sequencer (/dev/snd/seq):                 {}",
        if seq_exists {
            "FOUND"
        } else {
            "NOT FOUND (load snd-seq)"
        }
    );
    #[cfg(feature = "pipewire")]
    let _ = writeln!(out, "  PipeWire backend compiled in:                  YES");
    #[cfg(not(feature = "pipewire"))]
    let _ = writeln!(out, "  PipeWire backend compiled in:                  NO");

    for text in old_copies() {
        let _ = writeln!(out, "  [WARN] {text}");
    }
    let _ = writeln!(out, "  USB devices from Dynacord:");
    let all = list_vendor_devices();
    for d in &all {
        let _ = writeln!(out, "    {d}");
    }
    if all.is_empty() {
        let _ = writeln!(out, "    none");
    }

    let devices = find_dynacord_devices()?;
    if devices.is_empty() {
        let _ = writeln!(
            out,
            "\nNo Dynacord USB device (VID 0x0562, PID 0x03EB) detected."
        );
        let _ = writeln!(out, "Checks:");
        let _ = writeln!(
            out,
            "  1. Switch the mixer off, connect the USB cable, switch the mixer on. Its USB part may not appear if the cable is connected later."
        );
        let _ = writeln!(
            out,
            "  2. Try another cable and another USB port, without a hub."
        );
        print!("{out}");
        if let Some(p) = save_path {
            std::fs::write(p, &out)?;
            println!("Saved report to {}", p.display());
        }
        return Ok(());
    }

    let _ = writeln!(out, "\nDetected {} Dynacord device(s):", devices.len());
    for (idx, info) in devices.into_iter().enumerate() {
        let _ = writeln!(out, "\n--- Device #{idx} ---");
        let _ = writeln!(out, "  sysfs path:    {}", info.sysfs_path.display());
        let _ = writeln!(out, "  device node:   {}", info.dev_node.display());
        let _ = writeln!(
            out,
            "  bus/dev:       {:03}/{:03}",
            info.bus_num, info.dev_num
        );
        let _ = writeln!(
            out,
            "  USB speed:     {} Mbps ({:?})",
            info.speed_mbps, info.speed
        );
        let _ = writeln!(out, "  manufacturer:  {:?}", info.manufacturer);
        let _ = writeln!(out, "  product:       {:?}", info.product);
        let _ = writeln!(out, "  serial:        {:?}", info.serial);
        let _ = writeln!(out, "  bcdDevice:     {}", info.bcd_device);
        let _ = writeln!(out, "  active config: {:?}", info.current_config);
        let _ = writeln!(
            out,
            "  raw descriptors ({} bytes):\n{}",
            info.raw_descriptors.len(),
            format_hex_dump(&info.raw_descriptors)
        );

        match UsbDevice::open(info) {
            Err(e) => {
                let _ = writeln!(out, "  [FAIL] The mixer cannot be opened: {e}");
            }
            Ok(mut dev) => {
                if let Some(dd) = dev.parsed.device {
                    let _ = writeln!(
                        out,
                        "  Device Descriptor: bcdUSB=0x{:04x} VID=0x{:04x} PID=0x{:04x} bcdDevice=0x{:04x} configs={}",
                        dd.bcd_usb, dd.id_vendor, dd.id_product, dd.bcd_device, dd.num_configurations
                    );
                }

                let _ = writeln!(
                    out,
                    "  All endpoints in Configuration {} ({} found):",
                    dev.parsed.configuration_value, dev.parsed.endpoint_count
                );
                for ep in dev.parsed.iter_endpoints() {
                    let _ = writeln!(
                        out,
                        "    IF {} Alt {} (class=0x{:02x}/0x{:02x}): EP 0x{:02x} {:?} {} maxPkt={} (raw=0x{:04x}) bInterval={}",
                        ep.interface_number,
                        ep.alt_setting,
                        ep.interface_class,
                        ep.interface_subclass,
                        ep.address,
                        ep.transfer_type(),
                        if ep.is_in() { "IN " } else { "OUT" },
                        ep.total_max_packet_bytes(),
                        ep.max_packet_size,
                        ep.interval
                    );
                }

                let eps = dev.endpoints;
                let _ = writeln!(out, "\n  Resolved Dynacord Endpoint Map ({:?}):", eps.speed);
                let _ = writeln!(
                    out,
                    "    Audio OUT:   IF {} Alt {} EP 0x{:02x} ({:?}, maxPkt={}, bInterval={})",
                    eps.out_interface,
                    eps.out_alt_setting,
                    eps.audio_out.address,
                    eps.audio_out.transfer_type(),
                    eps.audio_out.total_max_packet_bytes(),
                    eps.audio_out.interval
                );
                let _ = writeln!(
                    out,
                    "    Audio IN:    IF {} Alt {} EP 0x{:02x} ({:?}, maxPkt={}, bInterval={})",
                    eps.in_interface,
                    eps.in_alt_setting,
                    eps.audio_in.address,
                    eps.audio_in.transfer_type(),
                    eps.audio_in.total_max_packet_bytes(),
                    eps.audio_in.interval
                );
                if let Some(fb) = eps.feedback_in {
                    let _ = writeln!(
                        out,
                        "    Feedback IN: IF {} Alt {} EP 0x{:02x} ({:?}, maxPkt={}, bInterval={})",
                        fb.interface_number,
                        fb.alt_setting,
                        fb.address,
                        fb.transfer_type(),
                        fb.total_max_packet_bytes(),
                        fb.interval
                    );
                } else {
                    let _ = writeln!(out, "    Feedback IN: none (expected on USB 1.1)");
                }
                if let Some(m_out) = eps.midi_out {
                    let _ = writeln!(
                        out,
                        "    MIDI OUT:    IF {} Alt {} EP 0x{:02x} ({:?}, maxPkt={})",
                        m_out.interface_number,
                        m_out.alt_setting,
                        m_out.address,
                        m_out.transfer_type(),
                        m_out.total_max_packet_bytes()
                    );
                } else {
                    let _ = writeln!(out, "    MIDI OUT:    NOT FOUND");
                }
                if let Some(m_in) = eps.midi_in {
                    let _ = writeln!(
                        out,
                        "    MIDI IN:     IF {} Alt {} EP 0x{:02x} ({:?}, maxPkt={}, bInterval={})",
                        m_in.interface_number,
                        m_in.alt_setting,
                        m_in.address,
                        m_in.transfer_type(),
                        m_in.total_max_packet_bytes(),
                        m_in.interval
                    );
                } else {
                    let _ = writeln!(out, "    MIDI IN:     NOT FOUND");
                }

                if eps.speed == BusSpeed::HighSpeed {
                    let (blocks, bytes) = calc_bulk_in_urb_size(
                        SampleRate::Hz48000,
                        LatencyPreset::Normal.heartbeat_ms(),
                        eps.audio_in.max_packet_bytes(),
                    );
                    let _ = writeln!(
                        out,
                        "    Bulk IN URB (48kHz, Normal 3ms): {} blocks = {} bytes",
                        blocks, bytes
                    );
                }

                let _ = writeln!(out, "\n  EP0 Control Protocol Probes:");
                match dev.configure_and_claim_all() {
                    Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                        let _ = writeln!(
                            out,
                            "    [INFO] Not tested, because {e}\n           If audio works, everything is fine."
                        );
                    }
                    Err(e) => {
                        let _ = writeln!(out, "    [FAIL] configure_and_claim_all: {e}");
                    }
                    Ok(()) => {
                        let _ = writeln!(
                            out,
                            "    [OK]   Interfaces claimed & alt settings activated"
                        );

                        match dev.get_firmware_version() {
                            Ok((raw, Some(fw))) => {
                                let _ = writeln!(
                                    out,
                                    "    [OK]   GET 0x56 Firmware Version: {}.{}.{} (hw_rev=0x{:02x}, raw={:02x?})",
                                    fw.major, fw.minor, fw.patch, fw.hw_rev, raw
                                );
                            }
                            Ok((raw, None)) => {
                                let _ = writeln!(
                                    out,
                                    "    [WARN] GET 0x56 short response: {:02x?}",
                                    raw
                                );
                            }
                            Err(e) => {
                                let _ = writeln!(
                                    out,
                                    "    [WARN] GET 0x56 Firmware Version failed: {e}"
                                );
                            }
                        }

                        match dev.read_input_select() {
                            Ok(sel) => {
                                let _ = writeln!(
                                    out,
                                    "    [OK]   GET 0x49 Initial Input/DMA Selector: 0x{:02x} (IntClk={}, DmaEn={}, Slot16={})",
                                    sel,
                                    (sel & 0x02) != 0,
                                    (sel & 0x10) != 0,
                                    (sel & 0x20) != 0
                                );
                            }
                            Err(e) => {
                                let _ = writeln!(out, "    [FAIL] GET 0x49 failed: {e}");
                            }
                        }

                        match dev.init_internal_clock() {
                            Ok(sel) => {
                                let _ = writeln!(
                                    out,
                                    "    [OK]   SET 0x49 Internal Clock -> wrote 0x{:02x}",
                                    sel
                                );
                            }
                            Err(e) => {
                                let _ =
                                    writeln!(out, "    [FAIL] SET 0x49 Internal Clock failed: {e}");
                            }
                        }

                        match dev.set_sample_rate(SampleRate::Hz48000) {
                            Ok(()) => {
                                let _ = writeln!(
                                    out,
                                    "    [OK]   UAC1 SET_CUR 48000 Hz (IN & OUT endpoints)"
                                );
                                match dev.get_endpoint_sample_rate(eps.audio_out.address) {
                                    Ok(hz) => {
                                        let _ = writeln!(
                                            out,
                                            "    [OK]   UAC1 GET_CUR OUT readback: {} Hz",
                                            hz
                                        );
                                    }
                                    Err(e) => {
                                        let _ = writeln!(
                                            out,
                                            "    [INFO] UAC1 GET_CUR OUT unsupported/err: {e}"
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                let _ =
                                    writeln!(out, "    [FAIL] UAC1 SET_CUR 48000 Hz failed: {e}");
                            }
                        }

                        if eps.speed == BusSpeed::HighSpeed {
                            match dev.arm_dma_audio_in(4) {
                                Ok(sel) => {
                                    let _ = writeln!(
                                        out,
                                        "    [OK]   SET 0x49 Arm Bulk DMA IN -> wrote 0x{:02x}",
                                        sel
                                    );
                                }
                                Err(e) => {
                                    let _ = writeln!(
                                        out,
                                        "    [FAIL] SET 0x49 Arm Bulk DMA IN failed: {e}"
                                    );
                                }
                            }
                        }

                        dev.set_idle_alt_settings();
                        let _ = writeln!(
                            out,
                            "    [OK]   Returned interfaces cleanly to Alt Setting 0"
                        );
                    }
                }
            }
        }
    }

    print!("{out}");
    if let Some(p) = save_path {
        std::fs::write(p, &out)?;
        println!("\nSaved full diagnostic report to {}", p.display());
    }
    Ok(())
}

/// Standalone 4-channel sine playback (`USB 1..4`) + 4-channel capture (`MAS-L/R`, `AUX 1/2`)
/// verifier with live dBFS meters, feedback lock stats, and optional 4-channel WAV export.
#[allow(clippy::too_many_arguments)]
pub fn run_test_tone(
    sample_rate: SampleRate,
    preset: LatencyPreset,
    buffer_ms: Option<u32>,
    seconds: u64,
    base_freq_hz: f32,
    gain_db: f32,
    wav_path: Option<&Path>,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<()> {
    let devices = find_dynacord_devices()?;
    let info = devices.into_iter().next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "No Dynacord USB device (0562:03eb) found",
        )
    })?;
    let mut dev = UsbDevice::open(info)?;
    let speed = dev.endpoints.speed;
    let channels = speed.channels();

    println!(
        "Starting standalone test-tone: {:?} ({}ch), {} Hz, preset={} ({}ms / {} URBs), {}s",
        speed,
        channels,
        sample_rate.as_u32(),
        preset.label(),
        preset.heartbeat_ms(),
        preset.out_urb_count(),
        seconds
    );
    let freqs = [
        base_freq_hz,
        base_freq_hz * 1.25,
        base_freq_hz * 1.5,
        base_freq_hz * 2.0,
    ];
    for c in 0..channels {
        println!(
            "  OUT Ch {} ({}): {:.1} Hz sine @ {:.1} dBFS",
            c, PLAYBACK_CHANNEL_NAMES[c], freqs[c], gain_db
        );
    }
    println!("  Turn the faders and amplifiers down first. The tones fade in within a second.");
    for (c, name) in CAPTURE_CHANNEL_NAMES.iter().enumerate().take(channels) {
        println!("  IN  Ch {} ({}): metering & recording", c, name);
    }

    let amp = 10.0f32.powf(gain_db / 20.0).min(0.99);
    let queues = StreamQueues::new();
    let local_stop = Arc::new(AtomicBool::new(false));

    // Pre-fill ~20 ms of sine frames before starting USB streaming so startup has zero underruns
    let sr_f = sample_rate.as_u32() as f64;
    let mut phase = [0.0f64; 4];
    let mut fade = 0.0f32;
    let mut gen_frames = |count: usize, buf: &mut Vec<[i32; 4]>| {
        buf.clear();
        for _ in 0..count {
            fade = (fade + 1.0 / sr_f as f32).min(1.0);
            let mut f = [0i32; 4];
            for c in 0..4 {
                let s = (phase[c] * std::f64::consts::TAU).sin() as f32 * amp * fade;
                f[c] = f32_to_s32_24(s);
                phase[c] += (freqs[c] as f64) / sr_f;
                if phase[c] >= 1.0 {
                    phase[c] -= 1.0;
                }
            }
            buf.push(f);
        }
    };

    let mut tmp_gen = Vec::with_capacity(1024);
    gen_frames((sample_rate.as_u32() as usize) / 50, &mut tmp_gen);
    queues.playback_audio.push_slice(&tmp_gen);

    // Spawn USB engine thread
    let q_usb = Arc::clone(&queues);
    let stop_usb = Arc::clone(&local_stop);
    let cfg = EngineConfig {
        sample_rate,
        preset,
        enable_midi: false,
        realtime_priority: Some(70),
        buffer_ms,
        ..Default::default()
    };
    let usb_thread =
        thread::spawn(move || run_usb_streaming_session(&mut dev, cfg, q_usb, stop_usb));

    let mut recorded: Vec<[i32; 4]> = if wav_path.is_some() {
        Vec::with_capacity(sample_rate.as_u32() as usize * seconds as usize + 4096)
    } else {
        Vec::new()
    };

    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut next_report = start + Duration::from_secs(1);
    let mut peak = [0.0f32; 4];
    let mut cap_buf = vec![[0i32; 4]; 1024];

    while Instant::now() < end && !stop_flag.load(Ordering::Relaxed) && !usb_thread.is_finished() {
        // Keep playback ring topped up to ~25 ms
        let target_fill = (sample_rate.as_u32() as usize) / 40;
        let cur_fill = queues.playback_audio.available_read();
        if cur_fill < target_fill {
            let need = (target_fill - cur_fill).min(1024);
            gen_frames(need, &mut tmp_gen);
            queues.playback_audio.push_slice(&tmp_gen);
        }

        // Drain capture ring
        let avail = queues.capture_audio.available_read();
        if avail > 0 {
            let n = avail.min(cap_buf.len());
            let got = queues.capture_audio.pop_slice(&mut cap_buf[..n]);
            for f in &cap_buf[..got] {
                for c in 0..4 {
                    let v = s32_24_to_f32(f[c]).abs();
                    if v > peak[c] {
                        peak[c] = v;
                    }
                }
            }
            if wav_path.is_some() {
                recorded.extend_from_slice(&cap_buf[..got]);
            }
        } else {
            thread::sleep(Duration::from_millis(2));
        }

        if Instant::now() >= next_report {
            let db = |p: f32| -> f32 {
                if p <= 1e-6 {
                    -120.0
                } else {
                    20.0 * p.log10()
                }
            };
            println!(
                "[{:>2}s] IN={} fr  OUT={} fr  FB ok={} rep={} err={} last={}/ms | Peaks dBFS: Ch0={:6.1} Ch1={:6.1} Ch2={:6.1} Ch3={:6.1}",
                start.elapsed().as_secs(),
                queues.stats.capture_frames.load(Ordering::Relaxed),
                queues.stats.playback_frames.load(Ordering::Relaxed),
                queues.stats.feedback_valid.load(Ordering::Relaxed),
                queues.stats.feedback_repaired.load(Ordering::Relaxed),
                queues.stats.feedback_invalid.load(Ordering::Relaxed),
                queues.stats.feedback_last_ms.load(Ordering::Relaxed),
                db(peak[0]),
                db(peak[1]),
                db(peak[2]),
                db(peak[3]),
            );
            peak = [0.0; 4];
            next_report += Duration::from_secs(1);
        }
    }

    local_stop.store(true, Ordering::Relaxed);
    let summary = usb_thread
        .join()
        .map_err(|_| io::Error::other("USB thread panicked"))??;

    println!("\nTest complete:");
    println!(
        "  Capture frames:  {} (URB errors: {}, ring overruns: {})",
        summary.capture_frames,
        summary.capture_urb_errors,
        queues.capture_audio.overruns.load(Ordering::Relaxed)
    );
    println!(
        "  Playback frames: {} (URB errors: {}, ring underruns: {}, USB dropouts: {})",
        summary.playback_frames,
        summary.playback_urb_errors,
        queues.playback_audio.underruns.load(Ordering::Relaxed),
        queues.stats.dropouts.load(Ordering::Relaxed)
    );
    println!(
        "  Feedback stats:  valid={} repaired={} invalid={} nominal_fallbacks={} range={}..{} fr/ms",
        summary.feedback.valid_packets,
        summary.feedback.repaired_packets,
        summary.feedback.invalid_packets,
        summary.feedback.nominal_fallbacks,
        summary.feedback.min_frames_per_ms,
        summary.feedback.max_frames_per_ms
    );

    if let Some(path) = wav_path {
        write_wav_24bit(path, sample_rate.as_u32(), channels as u16, &recorded)?;
        println!(
            "  Saved {} captured frames ({}-ch 24-bit PCM WAV) to {}",
            recorded.len(),
            channels,
            path.display()
        );
    }

    Ok(())
}

/// Write a standard 24-bit PCM (`S24_3LE`) WAV file from captured `[i32; 4]` left-aligned frames.
pub fn write_wav_24bit(
    path: &Path,
    sample_rate: u32,
    channels: u16,
    frames: &[[i32; 4]],
) -> io::Result<()> {
    let ch = channels as usize;
    let bytes_per_sample = 3usize;
    let data_bytes = (frames.len() * ch * bytes_per_sample) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * (channels as u32) * (bytes_per_sample as u32);
    let block_align = channels * (bytes_per_sample as u16);

    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?; // PCM fmt chunk size
    w.write_all(&1u16.to_le_bytes())?; // PCM format = 1
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&24u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;

    for f in frames {
        for &sample in f.iter().take(ch) {
            let s = sample as u32;
            w.write_all(&[
                ((s >> 8) & 0xFF) as u8,
                ((s >> 16) & 0xFF) as u8,
                ((s >> 24) & 0xFF) as u8,
            ])?;
        }
    }
    w.flush()
}

/// Standalone live dual-port MIDI monitor & optional test-note transmitter.
pub fn run_midi_monitor(
    seconds: u64,
    send_test_note: bool,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<()> {
    let devices = find_dynacord_devices()?;
    let info = devices.into_iter().next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "No Dynacord USB device (0562:03eb) found",
        )
    })?;
    let mut dev = UsbDevice::open(info)?;
    let queues = StreamQueues::new();
    let local_stop = Arc::new(AtomicBool::new(false));

    println!(
        "Monitoring MIDI on {:?} for {}s (Ctrl-C to stop):",
        dev.endpoints.speed, seconds
    );
    println!("  Port 1: {}", MIDI_PORT_NAMES[0]);
    println!("  Port 2: {}", MIDI_PORT_NAMES[1]);

    let q_usb = Arc::clone(&queues);
    let stop_usb = Arc::clone(&local_stop);
    let cfg = EngineConfig {
        sample_rate: SampleRate::Hz48000,
        preset: LatencyPreset::Normal,
        enable_midi: true,
        realtime_priority: None,
        ..Default::default()
    };
    let usb_thread =
        thread::spawn(move || run_usb_streaming_session(&mut dev, cfg, q_usb, stop_usb));

    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut sent_on = false;
    let mut sent_off = false;

    while Instant::now() < end && !stop_flag.load(Ordering::Relaxed) && !usb_thread.is_finished() {
        if send_test_note && !sent_on && start.elapsed() >= Duration::from_millis(500) {
            println!("[TX Port 1] 90 3C 64  (Note On C4 vel=100)");
            queues.midi_out[0].push_slice(&[0x90, 0x3C, 0x64]);
            sent_on = true;
        }
        if send_test_note && !sent_off && start.elapsed() >= Duration::from_millis(1200) {
            println!("[TX Port 1] 80 3C 00  (Note Off C4)");
            queues.midi_out[0].push_slice(&[0x80, 0x3C, 0x00]);
            sent_off = true;
        }

        let mut got_any = false;
        for (port, name) in MIDI_PORT_NAMES.iter().enumerate() {
            let mut batch = Vec::new();
            while let Some(b) = queues.midi_in[port].pop_one() {
                batch.push(b);
                if batch.len() >= 16 {
                    break;
                }
            }
            if !batch.is_empty() {
                got_any = true;
                print!(
                    "[{:>6.3}s RX Port {} ({})] ",
                    start.elapsed().as_secs_f64(),
                    port + 1,
                    name
                );
                for b in &batch {
                    print!("{:02X} ", b);
                }
                println!();
            }
        }
        if !got_any {
            thread::sleep(Duration::from_millis(2));
        }
    }

    local_stop.store(true, Ordering::Relaxed);
    let summary = usb_thread
        .join()
        .map_err(|_| io::Error::other("USB thread panicked"))??;

    println!(
        "\nMIDI monitor finished: RX Port1={} B, RX Port2={} B, TX packets={}",
        summary.midi_in_bytes[0], summary.midi_in_bytes[1], summary.midi_out_packets
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dynacord_proto::dma_i2s::{decode_dma_buffer_4ch, encode_dma_block_4ch, DMA_BLOCK_BYTES};
    use dynacord_proto::feedback::FeedbackTracker;
    use dynacord_proto::midi::{decode_m4_m4_c1, MidiOutPacer};
    use dynacord_proto::pcm24::encode_s24_3le_4ch;

    #[test]
    fn test_wav_24bit_header_and_payload() {
        let frames = [
            [
                0x7FFF_FF00u32 as i32,
                0x8000_0000u32 as i32,
                0x1234_5600,
                -256,
            ],
            [0, 0x0001_0000, -0x0001_0000, 0x7FFF_FF00u32 as i32],
        ];
        let tmp = std::env::temp_dir().join("dynacord_test_wav_check.wav");
        write_wav_24bit(&tmp, 48_000, 4, &frames).unwrap();
        let bytes = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 4); // 4 channels
        assert_eq!(
            u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
            48_000
        );
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 24); // 24-bit
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]),
            24
        ); // 2 frames * 4 ch * 3 B
        assert_eq!(bytes.len(), 44 + 24);
        // Check first frame bytes: +0x7FFFFF, -0x800000, 0x123456, 0xFFFFFF
        assert_eq!(
            &bytes[44..56],
            &[0xFF, 0xFF, 0x7F, 0x00, 0x00, 0x80, 0x56, 0x34, 0x12, 0xFF, 0xFF, 0xFF]
        );
    }

    #[test]
    fn test_simulated_usb2_full_duplex_audio_and_midi_pipeline() {
        // Simulate 10 ms at 44.1 kHz (441 frames total) through:
        //  1) Bit-transposed 512-byte DMA Bulk IN blocks -> decode -> StreamQueues.capture_audio
        //  2) FeedbackTracker with a dropped packet repaired by pkt[1] -> Isochronous OUT S24_3LE
        //  3) Dual-port MIDI SysEx burst through StreamQueues.midi_out -> MidiOutPacer -> decode_m4_m4_c1
        let queues = StreamQueues::new();
        let mut src_frames = Vec::with_capacity(448);
        for i in 0..448usize {
            let phase = (i as f64) * std::f64::consts::TAU * 1000.0 / 44_100.0;
            src_frames.push([
                f32_to_s32_24((phase.sin() * 0.5) as f32),
                f32_to_s32_24((phase.cos() * 0.5) as f32),
                f32_to_s32_24((((i % 64) as f32) / 64.0) - 0.5),
                ((i as i32 * 0x1000) << 8),
            ]);
        }

        // Encode into 56 x 512-byte DMA blocks (56 * 8 = 448 frames), decode back into capture ring
        let mut raw_bulk = Vec::with_capacity(56 * DMA_BLOCK_BYTES);
        for chunk in src_frames.chunks_exact(8) {
            let arr: &[[i32; 4]; 8] = chunk.try_into().unwrap();
            raw_bulk.extend_from_slice(&encode_dma_block_4ch(arr));
        }
        let mut decoded = vec![[0i32; 4]; 448];
        let n_dec = decode_dma_buffer_4ch(&raw_bulk, &mut decoded);
        assert_eq!(n_dec, 448);
        assert_eq!(decoded, src_frames);
        queues.capture_audio.push_slice(&decoded);

        // Bridge capture -> playback and encode 10 ms of Isochronous OUT via Ploytec feedback
        let mut fb = FeedbackTracker::new(BusSpeed::HighSpeed, SampleRate::Hz44100, 4);
        let ms_counts: [u8; 10] = [44, 44, 44, 44, 45, 44, 44, 44, 44, 44];
        for i in 0..10 {
            if i == 4 {
                // Simulate dropped packet at ms 4
                fb.mark_missed_packet();
            } else {
                let prev = if i == 0 { 44 } else { ms_counts[i - 1] };
                fb.ingest_packet(&[ms_counts[i], prev, 0, 0]);
            }
        }
        assert_eq!(fb.stats.repaired_packets, 1);
        assert_eq!(fb.queued_packets(), 80);

        let mut pb_buf = vec![[0i32; 4]; 441];
        assert_eq!(queues.capture_audio.pop_slice(&mut pb_buf), 441);
        queues.playback_audio.push_slice(&pb_buf);

        let mut total_out_bytes = 0usize;
        let mut scratch = vec![[0i32; 4]; 16];
        let mut wire = [0u8; 16 * 12];
        for _uframe in 0..80 {
            let n = fb.next_out_packet_frames() as usize;
            assert_eq!(queues.playback_audio.pop_slice(&mut scratch[..n]), n);
            total_out_bytes += encode_s24_3le_4ch(&scratch[..n], &mut wire[..n * 12]);
        }
        assert_eq!(total_out_bytes, 441 * 12);
        assert_eq!(queues.playback_audio.underruns.load(Ordering::Relaxed), 0);

        // Dual-port MIDI SysEx burst roundtrip via M4_M4_C1 + 256-entry pacer
        let mut sysex_p1: Vec<u8> = vec![0xF0];
        sysex_p1.extend((0u8..62).map(|b| b & 0x7F));
        sysex_p1.push(0xF7);
        let ctrl_p2: Vec<u8> = vec![0xB0, 0x07, 0x64, 0xB0, 0x0A, 0x40, 0x90, 0x3C, 0x7F];

        queues.midi_out[0].push_slice(&sysex_p1);
        queues.midi_out[1].push_slice(&ctrl_p2);

        let mut pacer = MidiOutPacer::new();
        let mut rx_p1 = Vec::new();
        let mut rx_p2 = Vec::new();
        while let Some(pkt) = pacer.build_packet(
            || queues.midi_out[0].pop_one(),
            || queues.midi_out[1].pop_one(),
            None,
        ) {
            let dec = decode_m4_m4_c1(&pkt);
            assert_eq!(dec.cport, 0xE0);
            rx_p1.extend_from_slice(dec.port1_bytes());
            rx_p2.extend_from_slice(dec.port2_bytes());
        }
        assert_eq!(rx_p1, sysex_p1);
        assert_eq!(rx_p2, ctrl_p2);
    }
}
