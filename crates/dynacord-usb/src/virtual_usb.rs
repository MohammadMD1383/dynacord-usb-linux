//! A virtual console that answers at the `usbdevfs` ioctl level.
//!
//! Everything above the ioctls is the real driver: descriptor parsing, EP0 start-up, URB handling,
//! clock feedback, codecs, recorder and audio backends. It is used by the tests and by
//! `dynacord-usb run --virtual`, which lets people try the driver without the hardware.
//!
//! What the model is based on:
//! - The descriptors are the ones read from a real console (`doctor`).
//! - Feedback packets carry the frame counts of the last three milliseconds, as seen in public USB
//!   recordings of a CMS 600-3 with the vendor's Windows driver. (The driver uses the first two.)
//! - The console buffers next to nothing: capture data is lost while no capture transfer is queued.
//!
//! What it cannot show: real USB controller timing, analog behaviour and firmware bugs that nobody
//! has described.

use std::collections::VecDeque;
use std::ffi::{c_int, c_uint, c_void};
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use dynacord_proto::dma_i2s::{
    encode_dma_block_4ch, DMA_BLOCK_BYTES, DMA_FRAME_BYTES, FRAMES_PER_512B_BLOCK,
};
use dynacord_proto::midi::{DEFAULT_CPORT_BYTE, MIDI_PACKET_SIZE, MIDI_PAD_BYTE};
use dynacord_proto::BusSpeed;

use crate::capture::hardware_time;
use crate::usbdevfs::{self as sys, DiscoveredDevice, UsbdevfsCtrlTransfer, UsbdevfsUrb};

/// Device and configuration descriptors of a real console (firmware 1.0.2).
pub const REAL_DESCRIPTORS: [u8; 98] = [
    0x12, 0x01, 0x00, 0x02, 0xff, 0xff, 0xff, 0x40, 0x62, 0x05, 0xeb, 0x03, 0x00, 0x02, 0x01, 0x02,
    0x03, 0x01, 0x09, 0x02, 0x50, 0x00, 0x02, 0x01, 0x00, 0x80, 0x7d, 0x09, 0x04, 0x00, 0x00, 0x00,
    0xff, 0x00, 0x00, 0x00, 0x09, 0x04, 0x00, 0x01, 0x03, 0xff, 0x00, 0x00, 0x00, 0x07, 0x05, 0x02,
    0x05, 0x9c, 0x00, 0x01, 0x07, 0x05, 0x83, 0x02, 0x00, 0x02, 0x04, 0x07, 0x05, 0x04, 0x02, 0x00,
    0x02, 0x04, 0x09, 0x04, 0x01, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x09, 0x04, 0x01, 0x01, 0x02,
    0xff, 0x00, 0x00, 0x00, 0x07, 0x05, 0x81, 0x05, 0x40, 0x00, 0x04, 0x07, 0x05, 0x86, 0x02, 0x00,
    0x02, 0x01,
];

const EP_AUDIO_OUT: u8 = 0x02;
const EP_MIDI_IN: u8 = 0x83;
const EP_MIDI_OUT: u8 = 0x04;
const EP_FEEDBACK: u8 = 0x81;
const EP_AUDIO_IN: u8 = 0x86;

/// One high-speed microframe.
const TICK_NS: u64 = 125_000;
const BYTES_PER_FRAME: usize = 12;
/// Frames between a sample leaving on the outputs and arriving on the inputs in loopback mode.
pub const LOOPBACK_DELAY_FRAMES: usize = 32;

/// What the virtual console's inputs carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A different steady tone on each input, slowly fading in and out.
    Tones,
    /// Outputs 1-4 wired back to inputs 1-4.
    Loopback,
    /// [`counter_sample`]: every sample identifies its frame and channel.
    #[cfg_attr(not(test), allow(dead_code))]
    Counter,
}

impl Source {
    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "tones" => Some(Self::Tones),
            "loopback" => Some(Self::Loopback),
            _ => None,
        }
    }
}

/// Test pattern of [`Source::Counter`]: unique within 2^22 frames, 24 bits, left-aligned.
pub fn counter_sample(frame: u64, channel: usize) -> i32 {
    (((frame * 4 + channel as u64) & 0xFF_FFFF) << 8) as u32 as i32
}

/// Faults that can be switched on while streaming.
#[derive(Default)]
pub struct Faults {
    /// Every n-th feedback packet is lost (0 = none).
    pub lose_feedback_every: AtomicU32,
    /// Every n-th input frame repeats byte 0 of the previous one, a fault seen on a real CMS 600-3:
    /// the sign of inputs 1 and 3 is stale (0 = never).
    pub stale_byte_every: AtomicU32,
    /// Drop this many capture blocks (8 frames each) as soon as possible.
    pub lose_capture_blocks: AtomicU32,
    /// Fail this many capture transfers with `-EPROTO`.
    pub fail_capture_urbs: AtomicU32,
    /// End this many capture transfers early, in the middle of a block.
    pub short_capture_urbs: AtomicU32,
    /// Carry on when the playback queue runs dry. A real console halts: input stops in the middle of
    /// a transfer, feedback packets are empty, and playback is swallowed, all without an error,
    /// until an alternate setting is selected.
    pub survive_underrun: AtomicBool,
    /// Halt now, as after an underrun.
    pub halt: AtomicBool,
    /// Accept no sample rate but 48 kHz.
    pub only_48k: AtomicBool,
    /// Send no more input until the stream is restarted, without any error.
    pub stop_input: AtomicBool,
    /// Milliseconds for which the console disappears from the bus.
    pub unplug_ms: AtomicU32,
    /// Refuse to be started this many times, with the system error `fail_setup_errno`.
    pub fail_setup: AtomicU32,
    pub fail_setup_errno: AtomicU32,
}

/// Counters for the tests.
#[derive(Default)]
pub struct Observed {
    /// Milliseconds during which no playback transfer was queued although streaming had begun.
    pub underrun_ticks: AtomicU64,
    /// Capture frames lost because no transfer was queued.
    pub lost_capture_frames: AtomicU64,
    /// Control requests that arrived while transfers were queued; the firmware may not survive it.
    pub ep0_while_streaming: AtomicU64,
    pub out_frames: AtomicU64,
}

#[derive(Clone, Copy)]
struct UrbPtr(*mut UsbdevfsUrb);
// Safety: the driver keeps every submitted URB alive and untouched until it is reaped, exactly as
// the kernel requires; access is serialized by the console's mutex.
unsafe impl Send for UrbPtr {}

struct Pending {
    urb: UrbPtr,
    /// Isochronous packets or bytes already transferred.
    done: usize,
    offset: usize,
}

/// Uses up one of the requested faults. Only the console thread takes from these counters.
fn take_one(count: &AtomicU32) -> bool {
    let some = count.load(Ordering::Relaxed) > 0;
    if some {
        count.fetch_sub(1, Ordering::Relaxed);
    }
    some
}

struct State {
    /// Start of the simulation. Its clock is a crystal, which the computer's time service cannot change.
    epoch: Duration,
    /// Microframes simulated since `epoch`.
    ticks: u64,
    rate: u32,
    input_select: u8,
    alt: [u32; 2],
    /// Streaming started at this tick (first audio transfer after arming).
    clock_start: Option<u64>,
    /// Frames the console's converters have produced since `clock_start`.
    frames: u64,
    captured_frames: u64,
    halted: bool,
    input_stopped: bool,
    fb_history: [u8; 3],
    fb_prev_frames: u64,
    fb_count: u32,
    out_started: bool,
    audio_in: VecDeque<Pending>,
    audio_out: VecDeque<Pending>,
    feedback: VecDeque<Pending>,
    midi_in: VecDeque<Pending>,
    done: VecDeque<UrbPtr>,
    midi_bytes: [VecDeque<u8>; 2],
    loopback: VecDeque<[i32; 4]>,
    played: VecDeque<[i32; 4]>,
    stale_byte0: u8,
    stale_count: u32,
    gone_until: Option<Instant>,
    refused: u32,
}

pub struct VirtualConsole {
    id: u32,
    pub source: Source,
    /// Deviation of the console's crystal from the computer's clock.
    pub ppm: f64,
    pub faults: Faults,
    pub observed: Observed,
    /// Send received MIDI back to the computer.
    midi_loop: bool,
    st: Mutex<State>,
}

static OPEN: RwLock<Vec<(RawFd, Arc<VirtualConsole>)>> = RwLock::new(Vec::new());
static ANY_OPEN: AtomicBool = AtomicBool::new(false);
static INSTALLED: RwLock<Option<Arc<VirtualConsole>>> = RwLock::new(None);
static CONSOLES: RwLock<Vec<Arc<VirtualConsole>>> = RwLock::new(Vec::new());

/// The virtual console behind `fd`, if it is one.
pub fn lookup(fd: RawFd) -> Option<Arc<VirtualConsole>> {
    if !ANY_OPEN.load(Ordering::Acquire) {
        return None;
    }
    let open = OPEN.read().unwrap();
    open.iter()
        .find(|(f, _)| *f == fd)
        .map(|(_, c)| Arc::clone(c))
}

/// Make device discovery find `console` instead of real hardware.
pub fn install(console: &Arc<VirtualConsole>) {
    *INSTALLED.write().unwrap() = Some(Arc::clone(console));
}

pub fn installed() -> Option<Arc<VirtualConsole>> {
    INSTALLED.read().unwrap().clone()
}

/// Open a virtual device node. `None` if `node` is not one.
pub fn open(node: &Path) -> Option<io::Result<RawFd>> {
    let id: u32 = node.to_str()?.strip_prefix("virtual:")?.parse().ok()?;
    let console = CONSOLES
        .read()
        .unwrap()
        .iter()
        .find(|c| c.id == id)
        .map(Arc::clone)?;
    if !console.is_plugged() {
        return Some(Err(errno(libc::ENODEV)));
    }
    // A real descriptor number, so that it can never collide with another file.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Some(Err(io::Error::last_os_error()));
    }
    console.st.lock().unwrap().reset_streaming();
    OPEN.write().unwrap().push((fd, console));
    ANY_OPEN.store(true, Ordering::Release);
    Some(Ok(fd))
}

/// Forget `fd` before the caller closes it.
pub fn close(fd: RawFd) {
    let mut open = OPEN.write().unwrap();
    open.retain(|(f, _)| *f != fd);
    ANY_OPEN.store(!open.is_empty(), Ordering::Release);
}

fn errno(code: c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

impl State {
    fn reset_streaming(&mut self) {
        self.clock_start = None;
        self.frames = 0;
        self.captured_frames = 0;
        self.halted = false;
        self.input_stopped = false;
        self.fb_prev_frames = 0;
        self.fb_history = [(self.rate / 1000) as u8; 3];
        self.out_started = false;
        self.loopback.clear();
        self.loopback
            .extend(std::iter::repeat([0; 4]).take(LOOPBACK_DELAY_FRAMES));
        for q in &mut self.midi_bytes {
            q.clear();
        }
    }

    fn queued(&self) -> usize {
        self.audio_in.len() + self.audio_out.len() + self.feedback.len() + self.midi_in.len()
    }

    fn finish(&mut self, p: Pending, status: c_int, actual: usize) {
        // Safety: see `UrbPtr`.
        let urb = unsafe { &mut *p.urb.0 };
        urb.status = status;
        urb.actual_length = actual as c_int;
        self.done.push_back(p.urb);
    }

    fn fail_all(&mut self, status: c_int) {
        let all: Vec<Pending> = self
            .audio_in
            .drain(..)
            .chain(self.audio_out.drain(..))
            .chain(self.feedback.drain(..))
            .chain(self.midi_in.drain(..))
            .collect();
        for p in all {
            self.finish(p, status, 0);
        }
    }
}

impl VirtualConsole {
    pub fn new(source: Source, ppm: f64) -> Arc<Self> {
        Self::with_midi_loop(source, ppm, true)
    }

    pub fn with_midi_loop(source: Source, ppm: f64, midi_loop: bool) -> Arc<Self> {
        static NEXT_ID: AtomicU32 = AtomicU32::new(1);
        let console = Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            source,
            ppm,
            faults: Faults::default(),
            observed: Observed::default(),
            midi_loop,
            st: Mutex::new(State {
                epoch: hardware_time(),
                ticks: 0,
                rate: 48_000,
                input_select: 0x02,
                alt: [0; 2],
                clock_start: None,
                frames: 0,
                captured_frames: 0,
                halted: false,
                input_stopped: false,
                fb_history: [48; 3],
                fb_prev_frames: 0,
                fb_count: 0,
                out_started: false,
                audio_in: VecDeque::new(),
                audio_out: VecDeque::new(),
                feedback: VecDeque::new(),
                midi_in: VecDeque::new(),
                done: VecDeque::new(),
                midi_bytes: Default::default(),
                loopback: VecDeque::new(),
                played: VecDeque::new(),
                stale_byte0: 0,
                stale_count: 0,
                gone_until: None,
                refused: 0,
            }),
        });
        CONSOLES.write().unwrap().push(Arc::clone(&console));
        console
    }

    pub fn is_plugged(&self) -> bool {
        let mut st = self.st.lock().unwrap();
        if st.gone_until.is_some_and(|t| Instant::now() >= t) {
            st.gone_until = None;
        }
        st.gone_until.is_none()
    }

    /// What discovery reports for this console.
    pub fn discovered(&self) -> DiscoveredDevice {
        DiscoveredDevice {
            sysfs_path: PathBuf::from("(virtual)"),
            dev_node: PathBuf::from(format!("virtual:{}", self.id)),
            bus_num: 0,
            dev_num: self.id,
            speed_mbps: "480".into(),
            speed: BusSpeed::HighSpeed,
            manufacturer: "DYNACORD".into(),
            product: "Virtual console (no hardware)".into(),
            serial: String::new(),
            bcd_device: "0200".into(),
            current_config: Some(1),
            raw_descriptors: REAL_DESCRIPTORS.to_vec(),
        }
    }

    /// Frames received on the outputs, oldest first (the last few seconds).
    #[cfg_attr(not(all(test, feature = "pipewire")), allow(dead_code))]
    pub fn take_played(&self) -> Vec<[i32; 4]> {
        self.st.lock().unwrap().played.drain(..).collect()
    }

    fn sample(&self, st: &mut State, frame: u64) -> [i32; 4] {
        match self.source {
            Source::Counter => std::array::from_fn(|c| counter_sample(frame, c)),
            Source::Loopback => st.loopback.pop_front().unwrap_or([0; 4]),
            Source::Tones => {
                const FREQS: [f64; 4] = [440.0, 550.0, 660.0, 880.0];
                let t = frame as f64 / st.rate as f64;
                std::array::from_fn(|c| {
                    let fade = 0.5 + 0.45 * (std::f64::consts::TAU * t / (5.0 + c as f64)).sin();
                    let v = 0.4 * fade * (std::f64::consts::TAU * FREQS[c] * t).sin();
                    ((v * 8_388_607.0) as i32) << 8
                })
            }
        }
    }

    /// Let the simulated bus catch up with the clock on the wall.
    fn advance(&self, st: &mut State) {
        let unplug = self.faults.unplug_ms.swap(0, Ordering::Relaxed);
        if unplug > 0 {
            st.gone_until = Some(Instant::now() + Duration::from_millis(unplug as u64));
            st.fail_all(-libc::ENODEV);
        }
        let now = ((hardware_time() - st.epoch).as_nanos() as u64) / TICK_NS;
        if st.gone_until.is_some() {
            st.ticks = now;
            return;
        }
        while st.ticks < now {
            st.ticks += 1;
            self.tick(st);
        }
    }

    fn tick(&self, st: &mut State) {
        st.halted |= self.faults.halt.swap(false, Ordering::Relaxed);
        let armed = st.input_select & 0x30 == 0x30;
        if st.clock_start.is_none() && armed && !st.audio_in.is_empty() {
            st.clock_start = Some(st.ticks);
        }
        if let Some(start) = st.clock_start {
            let secs = (st.ticks - start) as f64 * TICK_NS as f64 * 1e-9;
            st.frames = (secs * st.rate as f64 * (1.0 + self.ppm * 1e-6)) as u64;
            st.input_stopped |= self.faults.stop_input.swap(false, Ordering::Relaxed);
            if !st.input_stopped && !st.halted {
                self.capture(st);
            }
        }
        self.playback(st);
        if st.ticks % 8 == 0 {
            self.feedback(st);
            self.midi(st);
        }
    }

    fn capture(&self, st: &mut State) {
        const BLOCK: u64 = FRAMES_PER_512B_BLOCK as u64;
        while st.captured_frames + BLOCK <= st.frames {
            let first = st.captured_frames;
            let frames: [[i32; 4]; FRAMES_PER_512B_BLOCK] =
                std::array::from_fn(|i| self.sample(st, first + i as u64));
            st.captured_frames += BLOCK;

            if take_one(&self.faults.lose_capture_blocks) || st.audio_in.is_empty() {
                self.observed
                    .lost_capture_frames
                    .fetch_add(BLOCK, Ordering::Relaxed);
                continue;
            }

            let mut block = encode_dma_block_4ch(&frames);
            let every = self.faults.stale_byte_every.load(Ordering::Relaxed);
            for f in block.chunks_exact_mut(DMA_FRAME_BYTES) {
                let real = f[0];
                st.stale_count += 1;
                if every > 0 && st.stale_count % every == 0 {
                    f[0] = st.stale_byte0;
                }
                st.stale_byte0 = real;
            }

            let p = st.audio_in.front_mut().unwrap();
            // Safety: see `UrbPtr`; the length was checked against the buffer on submission.
            let (len, actual) = unsafe {
                let urb = &mut *p.urb.0;
                let len = urb.buffer_length as usize;
                let n = DMA_BLOCK_BYTES.min(len - p.done);
                std::ptr::copy_nonoverlapping(
                    block.as_ptr(),
                    (urb.buffer as *mut u8).add(p.done),
                    n,
                );
                p.done += n;
                (len, p.done)
            };
            if actual >= len {
                let p = st.audio_in.pop_front().unwrap();
                if take_one(&self.faults.fail_capture_urbs) {
                    st.finish(p, -libc::EPROTO, 0);
                } else if take_one(&self.faults.short_capture_urbs) {
                    st.finish(p, 0, len - DMA_BLOCK_BYTES);
                } else {
                    st.finish(p, 0, actual);
                }
            }
        }
    }

    fn playback(&self, st: &mut State) {
        let Some(p) = st.audio_out.front_mut() else {
            if st.out_started {
                self.observed.underrun_ticks.fetch_add(1, Ordering::Relaxed);
                st.halted |= !self.faults.survive_underrun.load(Ordering::Relaxed);
            }
            return;
        };
        // Safety: see `UrbPtr`.
        let (packets, bytes, desc) = unsafe {
            let urb = &mut *p.urb.0;
            let desc = &mut *sys::iso_desc_ptr(p.urb.0).add(p.done);
            let bytes = std::slice::from_raw_parts(
                (urb.buffer as *const u8).add(p.offset),
                desc.length as usize,
            )
            .to_vec();
            (urb.number_of_packets as usize, bytes, desc)
        };
        desc.actual_length = desc.length;
        desc.status = 0;
        p.offset += bytes.len();
        p.done += 1;
        let complete = p.done >= packets;
        st.out_started = true;
        let mut n = 0u64;
        for f in bytes.chunks_exact(BYTES_PER_FRAME) {
            let frame: [i32; 4] = std::array::from_fn(|c| {
                i32::from_le_bytes([0, f[c * 3], f[c * 3 + 1], f[c * 3 + 2]])
            });
            if st.halted {
                continue;
            }
            if self.source == Source::Loopback && st.loopback.len() < 1 << 16 {
                st.loopback.push_back(frame);
            }
            st.played.push_back(frame);
            n += 1;
        }
        let excess = st.played.len().saturating_sub(4 * st.rate as usize);
        st.played.drain(..excess);
        self.observed.out_frames.fetch_add(n, Ordering::Relaxed);
        if complete {
            let p = st.audio_out.pop_front().unwrap();
            let len = p.offset;
            st.finish(p, 0, len);
        }
    }

    fn feedback(&self, st: &mut State) {
        let count = if st.clock_start.is_some() {
            (st.frames - st.fb_prev_frames) as u8
        } else {
            (st.rate / 1000) as u8
        };
        st.fb_prev_frames = st.frames;
        st.fb_history = [count, st.fb_history[0], st.fb_history[1]];
        let Some(p) = st.feedback.front_mut() else {
            return;
        };
        st.fb_count += 1;
        let every = self.faults.lose_feedback_every.load(Ordering::Relaxed);
        let lost = every > 0 && st.fb_count % every == 0;
        // Safety: see `UrbPtr`.
        let packets = unsafe {
            let urb = &mut *p.urb.0;
            let desc = &mut *sys::iso_desc_ptr(p.urb.0).add(p.done);
            if st.halted {
                desc.actual_length = 0;
                desc.status = 0;
            } else if lost {
                desc.actual_length = 0;
                desc.status = (-libc::EPROTO) as c_uint;
            } else {
                std::ptr::copy_nonoverlapping(
                    st.fb_history.as_ptr(),
                    (urb.buffer as *mut u8).add(p.offset),
                    3,
                );
                desc.actual_length = 3;
                desc.status = 0;
            }
            p.offset += desc.length as usize;
            urb.number_of_packets as usize
        };
        p.done += 1;
        if p.done >= packets {
            let p = st.feedback.pop_front().unwrap();
            let len = p.offset;
            st.finish(p, 0, len);
        }
    }

    fn midi(&self, st: &mut State) {
        if st.midi_bytes.iter().all(VecDeque::is_empty) || st.midi_in.is_empty() {
            return;
        }
        let mut pkt = [MIDI_PAD_BYTE; MIDI_PACKET_SIZE];
        pkt[8] = DEFAULT_CPORT_BYTE;
        for (port, q) in st.midi_bytes.iter_mut().enumerate() {
            for slot in &mut pkt[port * 4..port * 4 + 3] {
                if let Some(b) = q.pop_front() {
                    *slot = b;
                }
            }
        }
        let p = st.midi_in.pop_front().unwrap();
        // Safety: see `UrbPtr`.
        unsafe {
            let urb = &mut *p.urb.0;
            std::ptr::copy_nonoverlapping(pkt.as_ptr(), urb.buffer as *mut u8, pkt.len());
        }
        st.finish(p, 0, MIDI_PACKET_SIZE);
    }

    /// When the next queued transfer can complete.
    fn next_completion(&self, st: &State) -> Duration {
        let mut ticks = 16u64;
        if let Some(p) = st.audio_out.front() {
            // Safety: see `UrbPtr`.
            let packets = unsafe { (*p.urb.0).number_of_packets } as usize;
            ticks = ticks.min((packets - p.done) as u64);
        }
        if let Some(p) = st.audio_in.front() {
            // Safety: see `UrbPtr`.
            let left = unsafe { (*p.urb.0).buffer_length } as usize - p.done;
            let frames = (left / DMA_FRAME_BYTES) as u64;
            ticks = ticks.min(frames * 8000 / st.rate as u64);
        }
        let due = (st.ticks + ticks.max(1)) * TICK_NS;
        Duration::from_nanos(due.saturating_sub((hardware_time() - st.epoch).as_nanos() as u64))
    }

    /// `ppoll` on the device node.
    pub fn poll(&self, timeout: Duration) -> i16 {
        let deadline = Instant::now() + timeout;
        loop {
            let wait = {
                let mut st = self.st.lock().unwrap();
                self.advance(&mut st);
                if st.gone_until.is_some() {
                    return libc::POLLERR | libc::POLLHUP;
                }
                if !st.done.is_empty() {
                    return libc::POLLOUT;
                }
                self.next_completion(&st)
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return 0;
            }
            thread::sleep(wait.min(left).max(Duration::from_micros(20)));
        }
    }

    /// `ioctl` on the device node.
    ///
    /// # Safety
    /// `arg` must be valid for `req`, as for the real system call.
    pub unsafe fn ioctl(&self, req: libc::c_ulong, arg: *mut c_void) -> io::Result<c_int> {
        let mut st = self.st.lock().unwrap();
        self.advance(&mut st);
        if req == sys::USBDEVFS_REAPURBNDELAY {
            return match st.done.pop_front() {
                Some(u) => {
                    *(arg as *mut *mut UsbdevfsUrb) = u.0;
                    Ok(0)
                }
                None if st.gone_until.is_some() => Err(errno(libc::ENODEV)),
                None => Err(errno(libc::EAGAIN)),
            };
        }
        if st.gone_until.is_some() {
            return Err(errno(libc::ENODEV));
        }
        let code = self.faults.fail_setup_errno.load(Ordering::Relaxed) as c_int;
        let step = match code {
            libc::EBUSY => sys::USBDEVFS_DISCONNECT_CLAIM,
            libc::ENOSPC => sys::USBDEVFS_SETINTERFACE,
            _ => sys::USBDEVFS_CONTROL,
        };
        let refuse = req == step && self.faults.fail_setup.load(Ordering::Relaxed) > 0;
        if refuse && st.queued() == 0 {
            // Control requests are repeated up to this often before the driver gives up.
            let tries = if step == sys::USBDEVFS_CONTROL { 8 } else { 0 };
            st.refused += 1;
            if st.refused > tries {
                st.refused = 0;
                self.faults.fail_setup.fetch_sub(1, Ordering::Relaxed);
            }
            return Err(errno(code));
        }
        match req {
            sys::USBDEVFS_GET_SPEED => Ok(sys::USB_SPEED_HIGH),
            sys::USBDEVFS_SUBMITURB => self.submit(&mut st, UrbPtr(arg as *mut UsbdevfsUrb)),
            sys::USBDEVFS_DISCARDURB => {
                let target = arg as *mut UsbdevfsUrb;
                let st = &mut *st;
                let found = [
                    &mut st.audio_in,
                    &mut st.audio_out,
                    &mut st.feedback,
                    &mut st.midi_in,
                ]
                .into_iter()
                .find_map(|q| {
                    let i = q.iter().position(|p| p.urb.0 == target)?;
                    q.remove(i)
                });
                if let Some(p) = found {
                    st.finish(p, -libc::ENOENT, 0);
                    st.out_started = false;
                    return Ok(0);
                }
                Err(errno(libc::EINVAL))
            }
            sys::USBDEVFS_CONTROL => {
                if st.queued() > 0 {
                    self.observed
                        .ep0_while_streaming
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.control(&mut st, &*(arg as *const UsbdevfsCtrlTransfer))
            }
            sys::USBDEVFS_SETINTERFACE => {
                let si = &*(arg as *const sys::UsbdevfsSetInterface);
                let slot = st
                    .alt
                    .get_mut(si.interface as usize)
                    .ok_or_else(|| errno(libc::EINVAL))?;
                *slot = si.altsetting;
                st.reset_streaming();
                Ok(0)
            }
            sys::USBDEVFS_RESET => {
                st.reset_streaming();
                Ok(0)
            }
            sys::USBDEVFS_DISCONNECT_CLAIM
            | sys::USBDEVFS_CLAIMINTERFACE
            | sys::USBDEVFS_RELEASEINTERFACE
            | sys::USBDEVFS_SETCONFIGURATION
            | sys::USBDEVFS_CLEAR_HALT
            | sys::USBDEVFS_IOCTL => Ok(0),
            _ => Err(errno(libc::ENOTTY)),
        }
    }

    unsafe fn submit(&self, st: &mut State, ptr: UrbPtr) -> io::Result<c_int> {
        let urb = &mut *ptr.0;
        let interface = usize::from(matches!(urb.endpoint, EP_FEEDBACK | EP_AUDIO_IN));
        if st.alt[interface] != 1 {
            return Err(errno(libc::ENOENT));
        }
        let p = Pending {
            urb: ptr,
            done: 0,
            offset: 0,
        };
        match urb.endpoint {
            EP_AUDIO_IN => {
                if urb.buffer_length <= 0 || urb.buffer_length as usize % DMA_BLOCK_BYTES != 0 {
                    return Err(errno(libc::EINVAL));
                }
                st.audio_in.push_back(p);
            }
            EP_AUDIO_OUT => {
                let mut total = 0;
                for i in 0..urb.number_of_packets as usize {
                    let len = (*sys::iso_desc_ptr(ptr.0).add(i)).length;
                    if len > 156 {
                        return Err(errno(libc::EMSGSIZE));
                    }
                    total += len;
                }
                if total != urb.buffer_length as c_uint || urb.number_of_packets == 0 {
                    return Err(errno(libc::EINVAL));
                }
                st.audio_out.push_back(p);
            }
            EP_FEEDBACK => st.feedback.push_back(p),
            EP_MIDI_IN => st.midi_in.push_back(p),
            EP_MIDI_OUT => {
                let data =
                    std::slice::from_raw_parts(urb.buffer as *const u8, urb.buffer_length as usize);
                if self.midi_loop {
                    for pkt in data.chunks_exact(MIDI_PACKET_SIZE) {
                        for port in 0..2 {
                            let bytes = pkt[port * 4..port * 4 + 4].iter();
                            st.midi_bytes[port].extend(bytes.filter(|b| **b != MIDI_PAD_BYTE));
                        }
                    }
                }
                let len = data.len();
                st.finish(p, 0, len);
            }
            _ => return Err(errno(libc::ENOENT)),
        }
        Ok(0)
    }

    unsafe fn control(&self, st: &mut State, c: &UsbdevfsCtrlTransfer) -> io::Result<c_int> {
        let reply = |bytes: &[u8]| {
            let n = bytes.len().min(c.w_length as usize);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), c.data as *mut u8, n);
            Ok(n as c_int)
        };
        match (c.b_request_type, c.b_request) {
            (0xC0, 0x56) => reply(&[0x31, 1, 2, 0, 0, 0, 0, 0]),
            (0xC0, 0x49) => reply(&[st.input_select]),
            (0x40, 0x49) => {
                st.input_select = c.w_value as u8;
                Ok(0)
            }
            (0x40, 0x72) => Ok(0),
            (0x80, 0x00) => reply(&[0, 0]),
            (0x22, 0x01) if c.w_length == 3 => {
                let mut b = [0u8; 4];
                std::ptr::copy_nonoverlapping(c.data as *const u8, b.as_mut_ptr(), 3);
                let hz = u32::from_le_bytes(b);
                let only_48k = self.faults.only_48k.load(Ordering::Relaxed);
                if ![44_100, 48_000, 88_200, 96_000].contains(&hz) || only_48k && hz != 48_000 {
                    return Err(errno(libc::EPIPE));
                }
                st.rate = hz;
                Ok(3)
            }
            (0xA2, 0x81) => {
                let hz = st.rate.to_le_bytes();
                reply(&hz[..3])
            }
            _ => Err(errno(libc::EPIPE)),
        }
    }
}
