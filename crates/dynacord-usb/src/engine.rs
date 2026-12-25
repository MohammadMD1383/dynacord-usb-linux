//! Core full-duplex USB audio & dual-port MIDI streaming engine.
//!
//! Runs a dedicated `poll()` loop over the `usbdevfs` file descriptor (optionally elevated to
//! `SCHED_FIFO` real-time priority), bridging:
//! - Audio Capture (USB -> Host `AudioRing`, 4-ch `S32_LE`)
//! - Audio Playback (Host `AudioRing` -> USB, 4-ch USB 2.0 or 2-ch USB 1.1 `S24_3LE`)
//! - Clock Feedback (USB 2.0 HS Isochronous IN -> `FeedbackTracker` -> Isochronous OUT framing)
//! - Dual-Port MIDI (`M4_M4_C1` 9-byte packets <-> `MidiByteRing` x 2 ports, RX & TX)

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dynacord_proto::descriptor::TransferType;
use dynacord_proto::dma_i2s::{
    calc_bulk_in_urb_size, decode_dma_buffer_4ch, BULK_IN_URB_COUNT, DMA_BLOCK_BYTES,
    FRAMES_PER_512B_BLOCK,
};
use dynacord_proto::feedback::{
    FeedbackStats, FeedbackTracker, FEEDBACK_PACKETS_PER_URB, FEEDBACK_PACKET_BYTES,
    FEEDBACK_URB_COUNT,
};
use dynacord_proto::midi::{decode_m4_m4_c1, MidiOutPacer, MIDI_IN_URB_COUNT, MIDI_PACKET_SIZE};
use dynacord_proto::pcm24::{
    decode_s24_3le_2ch_to_4ch, encode_s24_3le_2ch_from_4ch, encode_s24_3le_4ch,
};
use dynacord_proto::{BusSpeed, LatencyPreset, SampleRate};

use crate::capture::{hardware_time, CaptureFilter, FadeIn, LossDetector};
use crate::priority::{acquire_realtime, request_for_current_thread, PriorityMode, Realtime};
use crate::ringbuf::{AudioRing, MidiByteRing};
use crate::tap::Tap;
use crate::usbdevfs::{
    cancel_and_drain_urblist, poll_usb, reap_urb_nonblocking, AsyncUrb, UrbKind, UsbDevice,
    USBDEVFS_URB_TYPE_BULK, USBDEVFS_URB_TYPE_INTERRUPT, USBDEVFS_URB_TYPE_ISO,
};

/// Shared lock-free queues between the USB streaming thread and Linux audio/MIDI backends.
pub struct StreamQueues {
    /// Captured audio frames from Dynacord -> Host (`MAS-L/MON1, MAS-R/MON2, AUX1, AUX2`).
    pub capture_audio: AudioRing,
    /// Playback audio frames from Host -> Dynacord (`USB 1, USB 2, USB 3, USB 4`).
    pub playback_audio: AudioRing,
    /// MIDI IN byte queues: `[0]` = `DYNACORD USB-MIDI`, `[1]` = `DYNACORD SystemCtrl`.
    pub midi_in: Arc<[MidiByteRing; 2]>,
    /// MIDI OUT byte queues: `[0]` = `DYNACORD USB-MIDI`, `[1]` = `DYNACORD SystemCtrl`.
    pub midi_out: Arc<[MidiByteRing; 2]>,
    /// Live streaming telemetry counters.
    pub stats: StreamStatsAtomic,
    /// Frames the backend wants queued before playback starts (0 = start immediately).
    pub playback_prefill: AtomicUsize,
    /// `true` while the USB side is consuming `playback_audio`; cleared when it runs dry.
    pub playback_running: AtomicBool,
    /// [`StreamQueues::now_ns`] timestamps of the last USB pull / push, used by the backend to
    /// interpolate ring levels between the coarse per-URB steps.
    pub playback_pop_ns: AtomicU64,
    pub capture_push_ns: AtomicU64,
    /// Nominal audio frames moved per URB in the running session.
    pub urb_frames: AtomicUsize,
    /// Set by a backend that lost its connection (e.g. PipeWire was restarted). The USB stream and
    /// the recorder go on meanwhile.
    pub backend_failed: AtomicBool,
    /// Second copy of the captured audio for the recorder, independent of the audio backend.
    pub tap: Option<Arc<Tap>>,
    pub levels: [Levels; 2],
    /// Called by the USB thread after new capture data. Used when the console clocks PipeWire.
    pub on_capture: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Frames that stay in `capture_audio` while following another clock.
    pub capture_cushion: AtomicUsize,
    /// How the backend last filled `playback_audio` after a pause, while the console clocks it.
    pub playback_start: PlaybackStart,
    /// Frames from input to output while the console clocks PipeWire: a constant that follows from
    /// counting them.
    pub round_trip: AtomicUsize,
    /// `true` while the console clocks the whole PipeWire graph (no resampling).
    pub console_driving: AtomicBool,
    /// Block size of the audio backend, as last seen.
    pub backend_block: AtomicUsize,
    /// How the USB thread is scheduled ([`Realtime`] as `u32`).
    pub realtime: AtomicU32,
    /// USB playback audio queued in the kernel, in frames.
    pub usb_queue_frames: AtomicUsize,
    epoch: Instant,
}

/// Lets the USB thread drop the padding that turns out not to be needed. The backend pads for the
/// worst case, because it does not know how soon the USB side begins to read.
#[derive(Default)]
pub struct PlaybackStart {
    /// Silent frames in front of the first block; 0 = nothing may be dropped.
    pub pad: AtomicUsize,
    /// Frames that must be left when the next block arrives.
    pub margin: AtomicUsize,
    pub pushed_ns: AtomicU64,
}

impl StreamQueues {
    /// Called when the USB side begins to read `playback_audio`, `transfer` frames at a time.
    fn drop_spare_padding(&self, transfer: usize, rate: u32) {
        let start = &self.playback_start;
        let pad = start.pad.swap(0, Ordering::AcqRel);
        let block = self.backend_block.load(Ordering::Relaxed);
        if pad == 0 {
            return;
        }
        let age_ns = self
            .now_ns()
            .saturating_sub(start.pushed_ns.load(Ordering::Relaxed));
        let until_next = block.saturating_sub((age_ns as f64 * 1e-9 * rate as f64) as usize);
        let keep = transfer + until_next + start.margin.load(Ordering::Relaxed);
        let spare = self.playback_audio.available_read().saturating_sub(keep);
        self.playback_audio.skip_consumer(spare.min(pad));
    }

    pub fn new() -> Arc<Self> {
        Self::with_tap(None)
    }

    pub fn with_tap(tap: Option<Arc<Tap>>) -> Arc<Self> {
        let rings = || {
            Arc::new([
                MidiByteRing::with_capacity(65536),
                MidiByteRing::with_capacity(65536),
            ])
        };
        Self::with_midi(tap, rings(), rings())
    }

    /// Fresh audio queues that share the MIDI queues of `self`, so that the MIDI ports and what is
    /// connected to them survive when the console is switched off and on.
    pub fn next_session(&self, tap: Option<Arc<Tap>>) -> Arc<Self> {
        for ring in self.midi_out.iter() {
            ring.clear_consumer(); // do not play what was sent while the console was away
        }
        Self::with_midi(tap, Arc::clone(&self.midi_in), Arc::clone(&self.midi_out))
    }

    fn with_midi(
        tap: Option<Arc<Tap>>,
        midi_in: Arc<[MidiByteRing; 2]>,
        midi_out: Arc<[MidiByteRing; 2]>,
    ) -> Arc<Self> {
        Arc::new(Self {
            tap,
            levels: Default::default(),
            on_capture: Mutex::new(None),
            capture_cushion: AtomicUsize::new(0),
            playback_start: PlaybackStart::default(),
            round_trip: AtomicUsize::new(0),
            console_driving: AtomicBool::new(false),
            backend_block: AtomicUsize::new(0),
            realtime: AtomicU32::new(0),
            usb_queue_frames: AtomicUsize::new(0),
            // Large enough for PipeWire's biggest quantum (8192) at 96 kHz. This is capacity, not
            // latency: the backend regulates the actual fill level.
            capture_audio: AudioRing::with_capacity(32768),
            playback_audio: AudioRing::with_capacity(32768),
            midi_in,
            midi_out,
            stats: StreamStatsAtomic::default(),
            playback_prefill: AtomicUsize::new(0),
            playback_running: AtomicBool::new(false),
            playback_pop_ns: AtomicU64::new(0),
            capture_push_ns: AtomicU64::new(0),
            urb_frames: AtomicUsize::new(0),
            backend_failed: AtomicBool::new(false),
            epoch: Instant::now(),
        })
    }

    /// Monotonic nanoseconds since these queues were created.
    pub fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    /// Prepares for a new stream, also when the backend carries on from the previous one. Returns
    /// the value from which both frame counters go on: they must start equal, because their distance
    /// is the delay, and never go back.
    fn reset_for_session(&self, urb_frames: usize) -> u64 {
        let s = &self.stats;
        let base = s
            .capture_frames
            .load(Ordering::Relaxed)
            .max(s.playback_frames.load(Ordering::Relaxed));
        if base > 0 {
            self.playback_running.store(false, Ordering::Release);
            let old = self.playback_audio.available_read();
            self.playback_audio.skip_consumer(old);
        }
        s.capture_frames.store(base, Ordering::Relaxed);
        s.playback_frames.store(base, Ordering::Relaxed);
        self.urb_frames.store(urb_frames, Ordering::Release);
        self.playback_pop_ns.store(self.now_ns(), Ordering::Release);
        self.capture_push_ns.store(self.now_ns(), Ordering::Release);
        base
    }
}

/// Delay between the USB connection and the applications, in frames.
#[derive(Debug, Clone, Copy)]
pub struct Latency {
    /// From a sample's arrival over USB to the end of the block that contains it.
    pub capture: usize,
    /// From the start of a block to the moment its first sample leaves over USB.
    pub playback: usize,
    pub block: usize,
}

impl Latency {
    /// For a sample that an application passes from the inputs to the outputs.
    pub fn round_trip(&self) -> usize {
        self.capture + self.block + self.playback
    }
}

impl StreamQueues {
    /// `None` until the audio backend has run.
    pub fn latency(&self) -> Option<Latency> {
        let block = self.backend_block.load(Ordering::Relaxed);
        if block == 0 {
            return None;
        }
        // Input waits for its transfer to fill up, and at the output one transfer is on its way
        // while the others wait behind it.
        let transfer = self.urb_frames.load(Ordering::Relaxed);
        if self.console_driving.load(Ordering::Relaxed) {
            let capture = transfer / 2;
            let round_trip = self.round_trip.load(Ordering::Relaxed);
            return (round_trip > 0).then(|| Latency {
                capture,
                playback: round_trip.saturating_sub(block + capture),
                block,
            });
        }
        let cushion = self.playback_prefill.load(Ordering::Relaxed);
        let queued = self.usb_queue_frames.load(Ordering::Relaxed);
        Some(Latency {
            capture: self.capture_cushion.load(Ordering::Relaxed),
            playback: (cushion + queued).saturating_sub(transfer / 2),
            block,
        })
    }
}

/// Peak levels of one direction since the reader last took them.
#[derive(Default)]
pub struct Levels {
    pub peak: [AtomicU32; 4],
    /// Runs of consecutive full-scale samples.
    pub clips: [AtomicU32; 4],
}

impl Levels {
    fn note(&self, frames: &[[i32; 4]]) {
        /// Three full-scale samples in a row: one alone can be a legitimate peak.
        const CLIP_RUN: u32 = 3;
        const FULL_SCALE: u32 = 0x7FFF_FF00;
        for c in 0..4 {
            let (mut peak, mut run) = (0u32, 0u32);
            for f in frames {
                let v = f[c].unsigned_abs();
                peak = peak.max(v);
                run = if v >= FULL_SCALE { run + 1 } else { 0 };
                if run == CLIP_RUN {
                    self.clips[c].fetch_add(1, Ordering::Relaxed);
                }
            }
            self.peak[c].fetch_max(peak, Ordering::Relaxed);
        }
    }
}

/// Atomic telemetry snapshot updated by the USB streaming thread.
#[derive(Default)]
pub struct StreamStatsAtomic {
    pub capture_frames: AtomicU64,
    pub playback_frames: AtomicU64,
    pub capture_urb_errors: AtomicU64,
    pub playback_urb_errors: AtomicU64,
    pub feedback_valid: AtomicU64,
    pub feedback_repaired: AtomicU64,
    pub feedback_invalid: AtomicU64,
    pub feedback_last_ms: AtomicU64,
    pub midi_in_bytes_p1: AtomicU64,
    pub midi_in_bytes_p2: AtomicU64,
    pub midi_out_packets: AtomicU64,
    /// Times the audio backend had to refill its cushion (each one is an audible gap, except the
    /// first and those caused by applications pausing).
    pub playback_rebuffers: AtomicU64,
    pub capture_rebuffers: AtomicU64,
    /// Times the USB playback queue ran dry because this program was not scheduled in time.
    pub dropouts: AtomicU64,
    /// Times the console stopped by itself, see [`EngineConfig::silent_after`].
    pub halts: AtomicU64,
    /// Measured console clock offset against the audio server, in ppm (`i64` bits).
    pub capture_ppm: AtomicU64,
    /// Input frames the console lost because this program did not fetch them in time.
    pub capture_lost: AtomicU64,
    /// Samples with the stale sign bit described at [`CaptureFilter`].
    pub clicks: AtomicU64,
}

/// USB audio queued in each direction when realtime priority is not available.
const NON_REALTIME_QUEUE_MS: usize = 24;
/// The same with realtime priority and the default preset. The console stops completely when its
/// output runs dry, so 9 ms as on Windows is too close. A shorter preset is the user's decision.
const REALTIME_QUEUE_MS: usize = 15;

/// Configuration for a streaming session.
#[derive(Debug, Clone, Copy)]
pub struct EngineConfig {
    pub sample_rate: SampleRate,
    pub preset: LatencyPreset,
    pub enable_midi: bool,
    pub realtime_priority: Option<i32>,
    /// Whether to ask the user for realtime priority when the system does not grant it.
    pub priority_mode: PriorityMode,
    /// USB queue length in ms; `None` = automatic.
    pub buffer_ms: Option<u32>,
    /// Transfer length in ms if it must differ from the preset's.
    pub heartbeat_ms: Option<u32>,
    /// End with `ErrorKind::TimedOut` if the console has not sent any audio by then. `None` = carry
    /// on, because its outputs may still work.
    ///
    /// A console that did send audio and then stops, without reporting an error, has halted its
    /// outputs as well. That ends the session in any case.
    pub silent_after: Option<Duration>,
    /// Repair the samples counted in [`StreamStatsAtomic::clicks`].
    pub repair_clicks: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sample_rate: SampleRate::Hz48000,
            preset: LatencyPreset::Normal,
            enable_midi: true,
            realtime_priority: Some(70),
            priority_mode: PriorityMode::Never,
            buffer_ms: None,
            heartbeat_ms: None,
            repair_clicks: true,
            silent_after: None,
        }
    }
}

/// Summary returned when a streaming session exits cleanly or due to unplug/error.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    #[allow(dead_code)]
    pub speed: BusSpeed,
    #[allow(dead_code)]
    pub sample_rate: SampleRate,
    pub capture_frames: u64,
    pub playback_frames: u64,
    pub feedback: FeedbackStats,
    pub capture_urb_errors: u64,
    pub playback_urb_errors: u64,
    pub midi_in_bytes: [u64; 2],
    pub midi_out_packets: u64,
    pub disconnected: bool,
}

/// Run the full-duplex USB audio & MIDI streaming loop until `stop_flag` becomes `true`
/// or the device disconnects / encounters an unrecoverable USB error.
pub fn run_usb_streaming_session(
    dev: &mut UsbDevice,
    cfg: EngineConfig,
    queues: Arc<StreamQueues>,
    stop_flag: Arc<AtomicBool>,
) -> io::Result<SessionSummary> {
    let speed = dev.endpoints.speed;
    if !cfg.sample_rate.is_supported(speed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Sample rate {} Hz is not supported in {:?} mode (USB 1.1 supports 44100/48000 Hz)",
                cfg.sample_rate.as_u32(),
                speed
            ),
        ));
    }

    let class = cfg
        .realtime_priority
        .map_or(Realtime::None, acquire_realtime);
    let realtime = class != Realtime::None;
    queues.realtime.store(class as u32, Ordering::Relaxed);

    // 1. Configure & claim interfaces, activate alt settings
    dev.configure_and_claim_all()?;

    // 2. Internal clock, sample rate, capture arming and pipe reset in Windows driver order
    dev.prepare_streaming(cfg.sample_rate)?;

    let fd = dev.raw_fd();
    let eps = dev.endpoints;
    let hb_ms = cfg.heartbeat_ms.unwrap_or(cfg.preset.heartbeat_ms());
    // Without realtime priority other programs can delay this thread by many milliseconds, so keep
    // enough transfers queued in the kernel to ride that out. Plain desktops must work as they are.
    let queue_ms = match cfg.buffer_ms {
        Some(ms) => ms as usize,
        None if realtime && cfg.preset == LatencyPreset::Normal => REALTIME_QUEUE_MS,
        None if realtime => 0,
        None => NON_REALTIME_QUEUE_MS,
    };
    let min_urbs = queue_ms.div_ceil(hb_ms as usize);
    let out_urb_count = match cfg.buffer_ms {
        Some(_) => min_urbs.max(2),
        // The preset describes a queue length in time, also when shorter transfers are used.
        None => (cfg.preset.out_urb_count() * cfg.preset.heartbeat_ms() as usize)
            .div_ceil(hb_ms as usize)
            .max(min_urbs),
    };
    let in_urb_count = BULK_IN_URB_COUNT.max(min_urbs);
    let out_pkts_per_urb = speed.packets_per_out_urb(hb_ms);
    let out_bpf = speed.out_bytes_per_frame();
    // Never exceed the endpoint's real wMaxPacketSize: the kernel rejects the whole URB with
    // EMSGSIZE if a single isochronous packet is larger.
    let out_ep_max_pkt = eps.audio_out.total_max_packet_bytes();
    let out_max_frames_per_pkt = out_ep_max_pkt / out_bpf;
    let nominal_ms = cfg.sample_rate.as_u32() as usize / 1000 + 1;
    let needed_per_pkt = match speed {
        BusSpeed::HighSpeed => nominal_ms / 8 + 1,
        BusSpeed::FullSpeed => nominal_ms,
    };
    if out_max_frames_per_pkt < needed_per_pkt {
        eprintln!(
            "[dynacord-usb] Warning: OUT endpoint 0x{:02x} accepts only {out_ep_max_pkt} bytes per packet; {} Hz needs {}",
            eps.audio_out.address,
            cfg.sample_rate.as_u32(),
            needed_per_pkt * out_bpf
        );
    }

    // Feedback tracker
    let fb_interval = eps.feedback_in.map(|ep| ep.interval).unwrap_or(4);
    let mut feedback = FeedbackTracker::new(speed, cfg.sample_rate, fb_interval);

    // Allocate Audio IN URB pool
    let (bulk_in_urb_bytes, usb1_in_pkt_bytes, usb1_in_pkts_per_urb) = match speed {
        BusSpeed::HighSpeed => {
            let (_blocks, bytes) =
                calc_bulk_in_urb_size(cfg.sample_rate, hb_ms, eps.audio_in.max_packet_bytes());
            (bytes, 0usize, 0usize)
        }
        BusSpeed::FullSpeed => {
            let pkt = eps.audio_in.total_max_packet_bytes();
            let pkts = hb_ms as usize;
            (pkt * pkts, pkt, pkts)
        }
    };

    let mut audio_in_urbs: Vec<AsyncUrb> = (0..in_urb_count)
        .map(|i| match speed {
            BusSpeed::HighSpeed => AsyncUrb::new(
                UrbKind::AudioIn,
                i,
                USBDEVFS_URB_TYPE_BULK,
                eps.audio_in.address,
                bulk_in_urb_bytes,
                0,
            ),
            BusSpeed::FullSpeed => AsyncUrb::new(
                UrbKind::AudioIn,
                i,
                USBDEVFS_URB_TYPE_ISO,
                eps.audio_in.address,
                bulk_in_urb_bytes,
                usb1_in_pkts_per_urb,
            ),
        })
        .collect();

    // Allocate Isochronous OUT URB pool
    let mut audio_out_urbs: Vec<AsyncUrb> = (0..out_urb_count)
        .map(|i| {
            AsyncUrb::new(
                UrbKind::AudioOut,
                i,
                USBDEVFS_URB_TYPE_ISO,
                eps.audio_out.address,
                out_ep_max_pkt * out_pkts_per_urb,
                out_pkts_per_urb,
            )
        })
        .collect();

    // Allocate Isochronous IN Feedback URB pool (USB 2.0 HS only)
    let fb_slot_bytes = eps
        .feedback_in
        .map(|ep| ep.total_max_packet_bytes())
        .unwrap_or(FEEDBACK_PACKET_BYTES);
    let mut feedback_urbs: Vec<AsyncUrb> = if let Some(fb_ep) = eps.feedback_in {
        (0..FEEDBACK_URB_COUNT)
            .map(|i| {
                AsyncUrb::new(
                    UrbKind::FeedbackIn,
                    i,
                    USBDEVFS_URB_TYPE_ISO,
                    fb_ep.address,
                    fb_slot_bytes * FEEDBACK_PACKETS_PER_URB,
                    FEEDBACK_PACKETS_PER_URB,
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    // Allocate MIDI IN & MIDI OUT URBs
    let midi_in_buf_len = eps
        .midi_in
        .map(|ep| (ep.max_packet_bytes() as usize).max(MIDI_PACKET_SIZE))
        .unwrap_or(MIDI_PACKET_SIZE);
    let mut midi_in_urbs: Vec<AsyncUrb> = if cfg.enable_midi {
        if let Some(m_in) = eps.midi_in {
            let utype = match m_in.transfer_type() {
                TransferType::Bulk => USBDEVFS_URB_TYPE_BULK,
                _ => USBDEVFS_URB_TYPE_INTERRUPT,
            };
            (0..MIDI_IN_URB_COUNT)
                .map(|i| AsyncUrb::new(UrbKind::MidiIn, i, utype, m_in.address, midi_in_buf_len, 0))
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let mut midi_out_urbs: Vec<AsyncUrb> = if cfg.enable_midi {
        if let Some(m_out) = eps.midi_out {
            let utype = match m_out.transfer_type() {
                TransferType::Interrupt => USBDEVFS_URB_TYPE_INTERRUPT,
                _ => USBDEVFS_URB_TYPE_BULK,
            };
            vec![AsyncUrb::new(
                UrbKind::MidiOut,
                0,
                utype,
                m_out.address,
                MIDI_PACKET_SIZE,
                0,
            )]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let mut midi_pacer = MidiOutPacer::new();
    let mut next_midi_tx_allowed = Instant::now();

    // Scratch buffers (allocated once outside the RT loop!)
    let max_decode_frames = (bulk_in_urb_bytes / DMA_BLOCK_BYTES + 2) * FRAMES_PER_512B_BLOCK + 512;
    let mut decode_scratch = vec![[0i32; 4]; max_decode_frames];
    let mut encode_scratch = vec![[0i32; 4]; out_max_frames_per_pkt];
    let mut bulk_residual = [0u8; DMA_BLOCK_BYTES];
    let mut bulk_residual_len = 0usize;

    let urb_nominal_frames = cfg.sample_rate.as_u32() as usize * hb_ms as usize / 1000;
    let first_frame = queues.reset_for_session(urb_nominal_frames);
    queues
        .usb_queue_frames
        .store(urb_nominal_frames * out_urb_count, Ordering::Relaxed);

    // Helper closures for submitting each URB type
    let submit_audio_in = |urb: &mut AsyncUrb| -> io::Result<()> {
        match speed {
            BusSpeed::HighSpeed => urb.submit(fd, bulk_in_urb_bytes, 0),
            BusSpeed::FullSpeed => {
                for desc in urb.iso_descs_mut().iter_mut().take(usb1_in_pkts_per_urb) {
                    desc.length = usb1_in_pkt_bytes as u32;
                    desc.actual_length = 0;
                    desc.status = 0;
                }
                urb.submit(
                    fd,
                    usb1_in_pkt_bytes * usb1_in_pkts_per_urb,
                    usb1_in_pkts_per_urb,
                )
            }
        }
    };

    let submit_feedback = |urb: &mut AsyncUrb| -> io::Result<()> {
        for desc in urb
            .iso_descs_mut()
            .iter_mut()
            .take(FEEDBACK_PACKETS_PER_URB)
        {
            desc.length = fb_slot_bytes as u32;
            desc.actual_length = 0;
            desc.status = 0;
        }
        urb.submit(
            fd,
            fb_slot_bytes * FEEDBACK_PACKETS_PER_URB,
            FEEDBACK_PACKETS_PER_URB,
        )
    };

    let mut filter = CaptureFilter::new(cfg.repair_clicks && speed == BusSpeed::HighSpeed);
    let mut fade_in = FadeIn::new(cfg.sample_rate.as_u32());
    let mut deliver = |frames: &mut [[i32; 4]]| {
        let clicks = filter.process(frames);
        if clicks > 0 {
            queues.stats.clicks.fetch_add(clicks, Ordering::Relaxed);
        }
        fade_in.process(frames);
        queues.levels[0].note(frames);
        queues.capture_audio.push_slice(frames);
        if let Some(tap) = &queues.tap {
            tap.push(frames);
        }
    };
    if let Some(tap) = &queues.tap {
        tap.session(cfg.sample_rate.as_u32(), speed.channels());
    }
    let mut loss = LossDetector::new(cfg.sample_rate.as_u32());
    let mut last_bad_feedback = [0u8; 4];
    let mut total_playback_frames = first_frame;
    let mut total_capture_frames = first_frame;
    let mut capture_urb_errors: u64 = 0;
    let mut playback_urb_errors: u64 = 0;
    let mut midi_in_bytes = [0u64; 2];
    let mut midi_out_packets: u64 = 0;

    let fill_and_submit_audio_out = |urb: &mut AsyncUrb,
                                     fb: &mut FeedbackTracker,
                                     scratch: &mut [[i32; 4]],
                                     pb_counter: &mut u64|
     -> io::Result<()> {
        let mut byte_off = 0usize;
        // Hold back playback until the backend's cushion is filled. Without it every bit of clock
        // drift or scheduling jitter would immediately be audible.
        if !queues.playback_running.load(Ordering::Acquire) {
            let need = queues
                .playback_prefill
                .load(Ordering::Acquire)
                .max(urb_nominal_frames);
            if queues.playback_audio.available_read() >= need {
                queues.drop_spare_padding(urb_nominal_frames, cfg.sample_rate.as_u32());
                queues.playback_running.store(true, Ordering::Release);
            }
        }
        for pkt_idx in 0..out_pkts_per_urb {
            let frames = (fb.next_out_packet_frames() as usize).min(scratch.len());
            let mut popped = 0usize;
            if queues.playback_running.load(Ordering::Relaxed) {
                popped = queues.playback_audio.pop_slice(&mut scratch[..frames]);
                if popped < frames {
                    // Ran dry: refill the cushion once instead of crackling on every packet.
                    queues.playback_running.store(false, Ordering::Release);
                }
            }
            for f in &mut scratch[popped..frames] {
                *f = [0, 0, 0, 0];
            }
            queues.levels[1].note(&scratch[..frames]);
            let pkt_bytes = frames * out_bpf;
            let dst_slice = &mut urb.buffer[byte_off..byte_off + pkt_bytes];
            let written = match speed {
                BusSpeed::HighSpeed => encode_s24_3le_4ch(&scratch[..frames], dst_slice),
                BusSpeed::FullSpeed => encode_s24_3le_2ch_from_4ch(&scratch[..frames], dst_slice),
            };
            let desc = &mut urb.iso_descs_mut()[pkt_idx];
            desc.length = written as u32;
            desc.actual_length = 0;
            desc.status = 0;
            byte_off += written;
            *pb_counter += frames as u64;
        }
        queues
            .playback_pop_ns
            .store(queues.now_ns(), Ordering::Release);
        queues
            .stats
            .playback_frames
            .store(*pb_counter, Ordering::Relaxed);
        urb.submit(fd, byte_off, out_pkts_per_urb)
    };

    // Prime all initial URBs!
    let mut prime_res: io::Result<()> = Ok(());
    for urb in &mut feedback_urbs {
        if let Err(e) = submit_feedback(urb) {
            prime_res = Err(e);
            break;
        }
    }
    if prime_res.is_ok() {
        for urb in &mut audio_in_urbs {
            if let Err(e) = submit_audio_in(urb) {
                prime_res = Err(e);
                break;
            }
        }
    }
    if prime_res.is_ok() {
        for urb in &mut audio_out_urbs {
            if let Err(e) = fill_and_submit_audio_out(
                urb,
                &mut feedback,
                &mut encode_scratch,
                &mut total_playback_frames,
            ) {
                prime_res = Err(e);
                break;
            }
        }
    }
    if prime_res.is_ok() {
        for urb in &mut midi_in_urbs {
            if let Err(e) = urb.submit(fd, midi_in_buf_len, 0) {
                prime_res = Err(e);
                break;
            }
        }
    }

    if let Err(e) = prime_res {
        cancel_and_drain_urblist(
            fd,
            &mut [
                &mut audio_in_urbs,
                &mut audio_out_urbs,
                &mut feedback_urbs,
                &mut midi_in_urbs,
                &mut midi_out_urbs,
            ],
            500,
        );
        dev.set_idle_alt_settings();
        return Err(e);
    }

    // -----------------------------------------------------------------------
    // Main real-time USB poll + reap loop
    // -----------------------------------------------------------------------
    let mut disconnected = false;
    let mut consecutive_fatal_errors = 0u32;
    // Consecutive failed capture URBs. Tracked separately because healthy playback completions
    // must not hide a dead capture pipe.
    let mut capture_error_streak = 0u32;
    let mut midi_in_error_streak = 0u32;
    let mut fatal_error: Option<io::Error> = None;
    let started = Instant::now();
    let hw_started = hardware_time();
    let mut last_capture_visit = hw_started;
    let mut health_checked = false;
    let (mut last_in, mut last_out) = (started, started);
    let mut frames_at_last_check = first_frame;
    // Feedback packets in a row that arrived without an error and without content.
    let mut empty_feedback = 0u32;

    if !realtime && cfg.priority_mode == PriorityMode::Always {
        request_for_current_thread(
            cfg.realtime_priority.unwrap_or(70),
            "Realtime priority wanted",
        );
    }
    let mut dropouts = 0u32;

    while !stop_flag.load(Ordering::Relaxed) {
        if !health_checked && started.elapsed() >= Duration::from_secs(2) {
            health_checked = true;
            if total_capture_frames == first_frame {
                eprintln!(
                    "[dynacord-usb] Warning: no capture data received from the device after 2 s"
                );
            }
            if speed == BusSpeed::HighSpeed && feedback.stats.valid_packets == 0 {
                eprintln!(
                    "[dynacord-usb] Warning: no valid clock feedback after 2 s ({} invalid packets, last raw bytes {:02x?}); playback runs on the nominal clock",
                    feedback.stats.invalid_packets, last_bad_feedback
                );
            }
        }

        // Kick off MIDI OUT if idle and either TX queue has data (paced to 1 packet per ms, the
        // rate the 3.121 bytes/packet budget table is made for)
        let mut poll_timeout = Duration::from_millis(2);
        if let Some(m_out_urb) = midi_out_urbs.get_mut(0) {
            let now = Instant::now();
            if !m_out_urb.in_flight && now < next_midi_tx_allowed {
                poll_timeout = poll_timeout.min(next_midi_tx_allowed - now);
            } else if !m_out_urb.in_flight {
                if let Some(pkt) = midi_pacer.build_packet(
                    || queues.midi_out[0].pop_one(),
                    || queues.midi_out[1].pop_one(),
                    None,
                ) {
                    m_out_urb.buffer[..MIDI_PACKET_SIZE].copy_from_slice(&pkt);
                    if m_out_urb.submit(fd, MIDI_PACKET_SIZE, 0).is_ok() {
                        midi_out_packets += 1;
                        queues
                            .stats
                            .midi_out_packets
                            .store(midi_out_packets, Ordering::Relaxed);
                        // Advance on a fixed grid so wake-up latency does not add up.
                        next_midi_tx_allowed =
                            (next_midi_tx_allowed + Duration::from_millis(1)).max(now);
                    }
                }
            }
        }

        // Wait up to 2 ms for any URB completion (keeps MIDI OUT responsive even if audio pauses)
        let revents = match poll_usb(fd, poll_timeout) {
            Ok(r) => r,
            Err(e) => {
                if e.raw_os_error() == Some(libc::ENODEV) {
                    disconnected = true;
                }
                break;
            }
        };

        if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            // Drain any final reaps, then exit cleanly as disconnected
            disconnected = true;
            break;
        }

        // Reap all currently completed URBs
        let mut out_completed = 0usize;
        let mut ran_dry = false;
        let mut in_completed = 0usize;
        loop {
            let reaped = match reap_urb_nonblocking(fd) {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ENODEV) {
                        disconnected = true;
                    }
                    consecutive_fatal_errors += 1;
                    break;
                }
            };

            let (kind, idx) = reaped;
            match kind {
                UrbKind::FeedbackIn => {
                    if let Some(urb) = feedback_urbs.get_mut(idx) {
                        urb.in_flight = false;
                        if urb.urb_ref().status == 0 {
                            let mut off = 0usize;
                            for p in 0..FEEDBACK_PACKETS_PER_URB {
                                let d = urb.iso_descs()[p];
                                let stride = d.length as usize;
                                let actual = (d.actual_length as usize).min(stride);
                                if d.status == 0 {
                                    empty_feedback =
                                        if actual == 0 { empty_feedback + 1 } else { 0 };
                                }
                                if d.status == 0 && actual > 0 && off + actual <= urb.buffer.len() {
                                    let bad_before = feedback.stats.invalid_packets;
                                    feedback.ingest_packet(&urb.buffer[off..off + actual]);
                                    if feedback.stats.invalid_packets != bad_before {
                                        let n = actual.min(last_bad_feedback.len());
                                        last_bad_feedback[..n]
                                            .copy_from_slice(&urb.buffer[off..off + n]);
                                    }
                                } else {
                                    feedback.mark_missed_packet();
                                }
                                off += stride;
                            }
                            queues
                                .stats
                                .feedback_valid
                                .store(feedback.stats.valid_packets, Ordering::Relaxed);
                            queues
                                .stats
                                .feedback_repaired
                                .store(feedback.stats.repaired_packets, Ordering::Relaxed);
                            queues
                                .stats
                                .feedback_invalid
                                .store(feedback.stats.invalid_packets, Ordering::Relaxed);
                            queues
                                .stats
                                .feedback_last_ms
                                .store(feedback.stats.last_frames_per_ms as u64, Ordering::Relaxed);
                        }
                        if let Err(e) = submit_feedback(urb) {
                            // A URB that cannot be resubmitted is lost for good, so restart the
                            // session rather than running on with a shrinking pool.
                            if e.raw_os_error() == Some(libc::ENODEV) {
                                disconnected = true;
                            } else {
                                fatal_error = Some(e);
                            }
                            break;
                        }
                    }
                }

                UrbKind::AudioIn => {
                    if let Some(urb) = audio_in_urbs.get_mut(idx) {
                        urb.in_flight = false;
                        in_completed += 1;
                        let st = urb.urb_ref().status;
                        if st == 0 {
                            consecutive_fatal_errors = 0;
                            capture_error_streak = 0;
                            match speed {
                                BusSpeed::HighSpeed => {
                                    let actual = (urb.urb_ref().actual_length.max(0) as usize)
                                        .min(urb.buffer.len());
                                    let mut data_off = 0usize;

                                    // Finish any partial 512-byte block carried from prior URB
                                    if bulk_residual_len > 0 && actual > 0 {
                                        let need = DMA_BLOCK_BYTES - bulk_residual_len;
                                        let take = need.min(actual);
                                        bulk_residual[bulk_residual_len..bulk_residual_len + take]
                                            .copy_from_slice(&urb.buffer[..take]);
                                        bulk_residual_len += take;
                                        data_off = take;
                                        if bulk_residual_len == DMA_BLOCK_BYTES {
                                            let n = decode_dma_buffer_4ch(
                                                &bulk_residual,
                                                &mut decode_scratch[..FRAMES_PER_512B_BLOCK],
                                            );
                                            deliver(&mut decode_scratch[..n]);
                                            total_capture_frames += n as u64;
                                            bulk_residual_len = 0;
                                        }
                                    }

                                    let rem_slice = &urb.buffer[data_off..actual];
                                    let full_bytes =
                                        (rem_slice.len() / DMA_BLOCK_BYTES) * DMA_BLOCK_BYTES;
                                    if full_bytes > 0 {
                                        let n = decode_dma_buffer_4ch(
                                            &rem_slice[..full_bytes],
                                            &mut decode_scratch,
                                        );
                                        deliver(&mut decode_scratch[..n]);
                                        total_capture_frames += n as u64;
                                    }
                                    let tail = rem_slice.len() - full_bytes;
                                    if tail > 0 {
                                        bulk_residual[..tail]
                                            .copy_from_slice(&rem_slice[full_bytes..]);
                                        bulk_residual_len = tail;
                                    }
                                }
                                BusSpeed::FullSpeed => {
                                    let mut off = 0usize;
                                    for p in 0..usb1_in_pkts_per_urb {
                                        let d = urb.iso_descs()[p];
                                        let stride = d.length as usize;
                                        let actual = (d.actual_length as usize).min(stride);
                                        // USB 1.1 has no feedback endpoint: the capture packet
                                        // sizes are the clock reference for playback.
                                        feedback.ingest_capture_packet(
                                            (d.status == 0).then_some(actual / 6),
                                        );
                                        if d.status == 0
                                            && actual >= 6
                                            && off + actual <= urb.buffer.len()
                                        {
                                            let n = decode_s24_3le_2ch_to_4ch(
                                                &urb.buffer[off..off + actual],
                                                &mut decode_scratch,
                                            );
                                            deliver(&mut decode_scratch[..n]);
                                            total_capture_frames += n as u64;
                                        } else if d.status != 0 {
                                            loss.suspect(
                                                total_capture_frames,
                                                Duration::from_millis(1),
                                            );
                                        }
                                        off += stride;
                                    }
                                }
                            }
                            queues
                                .capture_push_ns
                                .store(queues.now_ns(), Ordering::Release);
                            queues
                                .stats
                                .capture_frames
                                .store(total_capture_frames, Ordering::Relaxed);
                        } else {
                            capture_urb_errors += 1;
                            queues
                                .stats
                                .capture_urb_errors
                                .fetch_add(1, Ordering::Relaxed);
                            if st == -libc::ENODEV || st == -libc::ESHUTDOWN {
                                disconnected = true;
                                break;
                            }
                            capture_error_streak += 1;
                            // The rest of a block that began in an earlier transfer is gone.
                            bulk_residual_len = 0;
                            loss.suspect(total_capture_frames, Duration::from_millis(hb_ms as u64));
                        }

                        if let Err(e) = submit_audio_in(urb) {
                            // A URB that cannot be resubmitted is lost for good, so restart the
                            // session rather than running on with a shrinking pool.
                            if e.raw_os_error() == Some(libc::ENODEV) {
                                disconnected = true;
                            } else {
                                fatal_error = Some(e);
                            }
                            break;
                        }
                    }
                }

                UrbKind::AudioOut => {
                    if let Some(urb) = audio_out_urbs.get_mut(idx) {
                        urb.in_flight = false;
                        out_completed += 1;
                        let st = urb.urb_ref().status;
                        let skipped = (-libc::EXDEV) as u32;
                        ran_dry |= urb.iso_descs()[..out_pkts_per_urb]
                            .iter()
                            .any(|d| d.status == skipped);
                        if st != 0 {
                            playback_urb_errors += 1;
                            queues
                                .stats
                                .playback_urb_errors
                                .fetch_add(1, Ordering::Relaxed);
                            if st == -libc::ENODEV || st == -libc::ESHUTDOWN {
                                disconnected = true;
                                break;
                            }
                        } else {
                            consecutive_fatal_errors = 0;
                        }
                        if let Err(e) = fill_and_submit_audio_out(
                            urb,
                            &mut feedback,
                            &mut encode_scratch,
                            &mut total_playback_frames,
                        ) {
                            // A URB that cannot be resubmitted is lost for good, so restart the
                            // session rather than running on with a shrinking pool.
                            if e.raw_os_error() == Some(libc::ENODEV) {
                                disconnected = true;
                            } else {
                                fatal_error = Some(e);
                            }
                            break;
                        }
                    }
                }

                UrbKind::MidiIn => {
                    if let Some(urb) = midi_in_urbs.get_mut(idx) {
                        urb.in_flight = false;
                        let st = urb.urb_ref().status;
                        if st == 0 {
                            let actual =
                                (urb.urb_ref().actual_length.max(0) as usize).min(urb.buffer.len());
                            for chunk in urb.buffer[..actual].chunks_exact(MIDI_PACKET_SIZE) {
                                let arr: &[u8; MIDI_PACKET_SIZE] = chunk.try_into().unwrap();
                                let dec = decode_m4_m4_c1(arr);
                                if !dec.port1_bytes().is_empty() {
                                    queues.midi_in[0].push_slice(dec.port1_bytes());
                                    midi_in_bytes[0] += dec.port1_bytes().len() as u64;
                                    queues
                                        .stats
                                        .midi_in_bytes_p1
                                        .store(midi_in_bytes[0], Ordering::Relaxed);
                                }
                                if !dec.port2_bytes().is_empty() {
                                    queues.midi_in[1].push_slice(dec.port2_bytes());
                                    midi_in_bytes[1] += dec.port2_bytes().len() as u64;
                                    queues
                                        .stats
                                        .midi_in_bytes_p2
                                        .store(midi_in_bytes[1], Ordering::Relaxed);
                                }
                            }
                            midi_in_error_streak = 0;
                        } else if st == -libc::ENODEV || st == -libc::ESHUTDOWN {
                            disconnected = true;
                            break;
                        } else {
                            // A halted MIDI pipe fails instantly on every resubmit; do not let it
                            // spin and starve audio.
                            midi_in_error_streak += 1;
                            if midi_in_error_streak >= 32 {
                                if midi_in_error_streak == 32 {
                                    eprintln!("[dynacord-usb] Warning: MIDI IN keeps failing (status {st}); disabling it, audio continues");
                                }
                                continue;
                            }
                        }
                        if let Err(e) = urb.submit(fd, midi_in_buf_len, 0) {
                            // A URB that cannot be resubmitted is lost for good, so restart the
                            // session rather than running on with a shrinking pool.
                            if e.raw_os_error() == Some(libc::ENODEV) {
                                disconnected = true;
                            } else {
                                fatal_error = Some(e);
                            }
                            break;
                        }
                    }
                }

                UrbKind::MidiOut => {
                    if let Some(urb) = midi_out_urbs.get_mut(idx) {
                        urb.in_flight = false;
                        // Next packet will be submitted at the top of the poll loop once >= 1 ms
                        // pacing interval elapses, keeping DIN-5 MIDI UART FIFO safe.
                    }
                }
            }
        }

        if disconnected || fatal_error.is_some() {
            break;
        }
        // Also without new input, because more than one block can be waiting. The lock is only ever
        // taken by someone else while the backend starts and stops.
        if let Ok(Some(notify)) = queues.on_capture.try_lock().as_deref() {
            notify();
        }
        if in_completed > 0 {
            let now = hardware_time();
            let since_last = now - std::mem::replace(&mut last_capture_visit, now);
            // Every queued capture transfer finished before we woke up: the console had nowhere to
            // put its data for a moment.
            if in_completed >= in_urb_count {
                loss.suspect(total_capture_frames, since_last);
            }
            if let Some(gap) = loss.update(now - hw_started, total_capture_frames) {
                queues
                    .stats
                    .capture_lost
                    .fetch_add(gap.frames, Ordering::Relaxed);
                // Keep the recording as long as the performance, so its tracks stay in time.
                if let Some(tap) = &queues.tap {
                    tap.lost(gap.frames, total_capture_frames - gap.after);
                }
            }
        }
        // Every queued playback transfer finished before we woke up, or the kernel had to skip a
        // packet: the console ran dry.
        if out_completed >= out_urb_count || ran_dry {
            dropouts += 1;
            queues.stats.dropouts.fetch_add(1, Ordering::Relaxed);
            if dropouts == 3 && !realtime && cfg.priority_mode == PriorityMode::Ask {
                request_for_current_thread(
                    cfg.realtime_priority.unwrap_or(70),
                    "The computer is too busy and audio dropped out",
                );
            }
        }
        // After running dry the real console stops without reporting anything: input and feedback
        // end, and what it receives is lost, until its alternate setting is selected again. Judged
        // after collecting all transfers, so that our own delay does not count.
        let now = Instant::now();
        if total_capture_frames != frames_at_last_check {
            frames_at_last_check = total_capture_frames;
            last_in = now;
        }
        if out_completed > 0 {
            last_out = now;
        }
        const STALL: Duration = Duration::from_millis(500);
        const EMPTY_FEEDBACK: u32 = 100; // one packet per ms
        let halted = feedback.stats.valid_packets > 0 && empty_feedback >= EMPTY_FEEDBACK
            || total_capture_frames > first_frame && now - last_in >= STALL
            || now - last_out >= STALL;
        let silent = total_capture_frames == first_frame
            && cfg.silent_after.is_some_and(|t| now - started >= t);
        if halted || silent {
            if halted {
                queues.stats.halts.fetch_add(1, Ordering::Relaxed);
                if !realtime && cfg.priority_mode == PriorityMode::Ask {
                    request_for_current_thread(
                        cfg.realtime_priority.unwrap_or(70),
                        "The computer was too busy and the console stopped",
                    );
                }
            }
            fatal_error = Some(io::Error::new(
                io::ErrorKind::TimedOut,
                if halted {
                    "the console stopped sending audio"
                } else {
                    "the console sends no sound"
                },
            ));
            break;
        }
        if consecutive_fatal_errors > 64 || capture_error_streak > 64 {
            fatal_error = Some(io::Error::other(
                "the USB connection keeps failing. Try another cable and USB port",
            ));
            break;
        }
    }

    // Let the backend build a new cushion if the stream goes on.
    queues.playback_running.store(false, Ordering::Release);
    // A console that halts because this computer was busy sends nothing any more that would show how
    // much is missing. Without this the recording gets shorter each time.
    if let Some(tap) = &queues.tap {
        let now = hardware_time() - hw_started;
        if let Some(frames) = loss.missing(now, total_capture_frames) {
            tap.ended(Duration::from_secs_f64(
                frames as f64 / cfg.sample_rate.as_u32() as f64,
            ));
        }
    }

    // Clean teardown: discard & reap all in-flight URBs, then return interfaces to Alt Setting 0
    cancel_and_drain_urblist(
        fd,
        &mut [
            &mut audio_in_urbs,
            &mut audio_out_urbs,
            &mut feedback_urbs,
            &mut midi_in_urbs,
            &mut midi_out_urbs,
        ],
        1000,
    );
    if !disconnected {
        dev.set_idle_alt_settings();
    }
    if let Some(e) = fatal_error {
        return Err(e);
    }

    Ok(SessionSummary {
        speed,
        sample_rate: cfg.sample_rate,
        capture_frames: total_capture_frames,
        playback_frames: total_playback_frames,
        feedback: feedback.stats,
        capture_urb_errors,
        playback_urb_errors,
        midi_in_bytes,
        midi_out_packets,
        disconnected,
    })
}
