//! Proprietary Ploytec Isochronous IN feedback parser and 8-microframe OUT scheduler.
//!
//! Verified from `dyncrd_u.sys`:
//! - Feedback URB setup (`fn_800037850`, `fn_80004cb80`): 9 URBs in flight, 5 packets/URB, each packet
//!   requested at the full endpoint `wMaxPacketSize`. The device answers with **3 bytes**
//!   (`fn_800053b70` counts any other length as an error; the in-tree Linux `snd-usb-us144mkii`
//!   driver for the sibling Ploytec TASCAM US-144MKII also uses 3).
//! - `bInterval == 4` (1 ms feedback on USB 2.0 HS, `fn_80004bcd0`):
//!   - `pkt[0]` (`i8`): exact total audio frames for the current 1 ms interval, valid in `[base-2 ..= base+2]`.
//!   - `pkt[1]` (`i8`): previous 1 ms interval's audio frame count (repairs missed/corrupt previous packet).
//!   - `fn_80004ae40`: distributes that 1 ms frame count evenly across 8 microframes.
//! - `bInterval != 4` (`fn_80004bb50`):
//!   - `pkt[0]` (`i8`): direct single-packet audio frame count, valid in `[base-1 ..= base+1]`.
//! - USB 1.1 Full-Speed (`fn_80004c040`): there is no feedback endpoint. The frame count of every
//!   Isochronous IN packet is replayed as the frame count of one Isochronous OUT packet.

use crate::{BusSpeed, SampleRate};

/// Number of concurrent Isochronous IN feedback URBs (`dyncrd_u.sys`).
pub const FEEDBACK_URB_COUNT: usize = 9;
/// Isochronous packets per feedback URB (`dyncrd_u.sys`).
pub const FEEDBACK_PACKETS_PER_URB: usize = 5;
/// Payload bytes the device returns per Isochronous feedback packet (`fn_800053b70`).
pub const FEEDBACK_PACKET_BYTES: usize = 3;

/// Capacity of the internal microframe schedule queue (must be power of 2).
const QUEUE_CAP: usize = 256;
const QUEUE_MASK: usize = QUEUE_CAP - 1;

/// Spreads a 1 ms audio frame count `frames_per_ms` evenly across 8 × 125 µs high-speed
/// microframes. Exact port of `fn_80004ae40` (`dyncrd_u.sys`): start from `base` in every slot,
/// then repeatedly add/remove one frame every `8 / |diff|` slots until the sum matches.
///
/// Verified bit-exactly against the emulated Windows function (see `golden` test):
/// - `44` -> `[6, 5, 6, 5, 6, 5, 6, 5]`
/// - `45` -> `[6, 6, 5, 6, 5, 6, 5, 6]`
/// - `47` -> `[5, 6, 6, 6, 6, 6, 6, 6]` (from `base = 6`)
/// - `48` -> `[6, 6, 6, 6, 6, 6, 6, 6]`
pub const fn distribute_8_microframes_from(base: u16, frames_per_ms: u16) -> [u16; 8] {
    let target = frames_per_ms as i32;
    let mut out = [base as i32; 8];
    let mut sum = base as i32 * 8;
    while sum != target {
        let diff = target - sum;
        let step = (8 / diff.unsigned_abs()) as usize;
        if step == 0 {
            // More than 8 frames away from `base`: move every slot by one and retry. (The Windows
            // driver bails out here; its inputs are always within +/-2 so it never happens.)
            let mut i = 0;
            while i < 8 {
                out[i] += diff.signum();
                i += 1;
            }
            sum += 8 * diff.signum();
            continue;
        }
        let mut i = 0;
        while i < 8 {
            out[i] += diff.signum();
            sum += diff.signum();
            i += step;
        }
    }
    let mut res = [0u16; 8];
    let mut i = 0;
    while i < 8 {
        res[i] = if out[i] > 0 { out[i] as u16 } else { 0 };
        i += 1;
    }
    res
}

/// [`distribute_8_microframes_from`] with `base = frames_per_ms / 8`.
pub const fn distribute_8_microframes(frames_per_ms: u16) -> [u16; 8] {
    distribute_8_microframes_from(frames_per_ms / 8, frames_per_ms)
}

/// Statistics tracked by `FeedbackTracker` for live diagnostics (`doctor` / `test-tone`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedbackStats {
    pub valid_packets: u64,
    pub repaired_packets: u64,
    pub invalid_packets: u64,
    pub nominal_fallbacks: u64,
    pub last_frames_per_ms: u16,
    pub min_frames_per_ms: u16,
    pub max_frames_per_ms: u16,
}

/// Stateful Ploytec Isochronous feedback observer and Isochronous OUT frame-count scheduler.
#[derive(Debug, Clone)]
pub struct FeedbackTracker {
    speed: BusSpeed,
    sample_rate: SampleRate,
    feedback_interval: u8,
    /// Bresenham accumulator for nominal 1 ms cadence fallback (mod 1000).
    nominal_rem_acc: u32,
    /// Whether the immediately preceding feedback packet was missed/invalid.
    prev_missed: bool,
    /// Ring queue of upcoming per-packet (microframe on HS, frame on FS) audio frame counts.
    queue: [u16; QUEUE_CAP],
    q_head: usize,
    q_tail: usize,
    pub stats: FeedbackStats,
}

impl FeedbackTracker {
    pub fn new(speed: BusSpeed, sample_rate: SampleRate, feedback_interval: u8) -> Self {
        Self {
            speed,
            sample_rate,
            feedback_interval,
            nominal_rem_acc: 0,
            prev_missed: false,
            queue: [0; QUEUE_CAP],
            q_head: 0,
            q_tail: 0,
            stats: FeedbackStats::default(),
        }
    }

    pub fn queued_packets(&self) -> usize {
        self.q_tail.wrapping_sub(self.q_head) & QUEUE_MASK
    }

    /// Generate the next nominal 1 ms audio frame count using exact integer Bresenham math
    /// (e.g., 44.1 kHz -> nine `44`s and one `45` every 10 ms).
    pub fn next_nominal_frames_per_ms(&mut self) -> u16 {
        let base = self.sample_rate.base_frames_per_ms();
        let rem = self.sample_rate.rem_frames_per_ms() as u32;
        self.nominal_rem_acc += rem;
        if self.nominal_rem_acc >= 1000 {
            self.nominal_rem_acc -= 1000;
            base + 1
        } else {
            base
        }
    }

    #[inline]
    fn push_packet_frames(&mut self, count: u16) {
        let next_tail = (self.q_tail + 1) & QUEUE_MASK;
        if next_tail == self.q_head {
            // Queue full: drop oldest to stay phase-fresh
            self.q_head = (self.q_head + 1) & QUEUE_MASK;
        }
        self.queue[self.q_tail] = count;
        self.q_tail = next_tail;
    }

    fn record_ms_count(&mut self, ms_frames: u16) {
        self.stats.last_frames_per_ms = ms_frames;
        if self.stats.min_frames_per_ms == 0 || ms_frames < self.stats.min_frames_per_ms {
            self.stats.min_frames_per_ms = ms_frames;
        }
        if ms_frames > self.stats.max_frames_per_ms {
            self.stats.max_frames_per_ms = ms_frames;
        }
    }

    /// Notify the tracker that a feedback packet slot had a USB error or zero length.
    pub fn mark_missed_packet(&mut self) {
        self.stats.invalid_packets += 1;
        self.prev_missed = true;
    }

    /// Ingest one completed feedback packet (normally 3 bytes; only the first two carry data).
    ///
    /// Implements both `bInterval == 4` (`fn_80004bcd0`) and `bInterval != 4` (`fn_80004bb50`).
    pub fn ingest_packet(&mut self, pkt: &[u8]) {
        if pkt.is_empty() {
            self.mark_missed_packet();
            return;
        }

        let base_ms = self.sample_rate.base_frames_per_ms() as i16;
        let base_uframe = (base_ms / 8) as u16;

        if self.speed == BusSpeed::HighSpeed && self.feedback_interval == 4 {
            // Case A: 1 ms feedback packet (fn_80004bcd0)
            let lo = base_ms - 2;
            let hi = base_ms + 2;

            // If previous packet was missed, attempt repair using pkt[1]
            if self.prev_missed && pkt.len() >= 2 {
                let prev = (pkt[1] as i8) as i16;
                if prev >= lo && prev <= hi {
                    let prev_u = prev as u16;
                    self.stats.repaired_packets += 1;
                    self.record_ms_count(prev_u);
                    for f in distribute_8_microframes_from(base_uframe, prev_u) {
                        self.push_packet_frames(f);
                    }
                }
            }

            let curr = (pkt[0] as i8) as i16;
            if curr >= lo && curr <= hi {
                let curr_u = curr as u16;
                self.prev_missed = false;
                self.stats.valid_packets += 1;
                self.record_ms_count(curr_u);
                for f in distribute_8_microframes_from(base_uframe, curr_u) {
                    self.push_packet_frames(f);
                }
            } else {
                self.mark_missed_packet();
            }
        } else {
            // Case B: direct per-packet frame count (fn_80004bb50). Base and margin as initialized
            // by fn_80004b050: rate/8000 +/-1 on High-Speed, rate/1000 +/-2 on Full-Speed.
            let (nominal_pkt, margin) = match self.speed {
                BusSpeed::HighSpeed => (base_ms / 8, 1),
                BusSpeed::FullSpeed => (base_ms, 2),
            };
            let curr = (pkt[0] as i8) as i16;
            if curr >= nominal_pkt - margin && curr <= nominal_pkt + margin && curr > 0 {
                self.prev_missed = false;
                self.stats.valid_packets += 1;
                self.push_packet_frames(curr as u16);
            } else {
                self.mark_missed_packet();
            }
        }
    }

    /// USB 1.1 Full-Speed implicit feedback (`fn_80004c040`): replay the frame count of one
    /// received Isochronous IN packet as the size of one Isochronous OUT packet. Packets that are
    /// lost or more than 2 frames off nominal are replaced by the nominal cadence.
    pub fn ingest_capture_packet(&mut self, frames: Option<usize>) {
        let base = self.sample_rate.base_frames_per_ms();
        let count = match frames {
            Some(n) if n + 2 >= base as usize && n <= base as usize + 2 => {
                self.stats.valid_packets += 1;
                n as u16
            }
            _ => {
                self.stats.invalid_packets += 1;
                self.next_nominal_frames_per_ms()
            }
        };
        self.record_ms_count(count);
        self.push_packet_frames(count);
    }

    /// Pop the next Isochronous OUT packet's audio frame count (microframe on USB 2.0 HS,
    /// full-speed 1 ms frame on USB 1.1 FS). Falls back seamlessly to exact nominal cadence
    /// during startup or if feedback packets are temporarily unavailable.
    pub fn next_out_packet_frames(&mut self) -> u16 {
        if self.q_head != self.q_tail {
            let v = self.queue[self.q_head];
            self.q_head = (self.q_head + 1) & QUEUE_MASK;
            return v;
        }

        // Queue empty -> synthesize 1 ms of nominal frames
        self.stats.nominal_fallbacks += 1;
        let ms_frames = self.next_nominal_frames_per_ms();
        match self.speed {
            BusSpeed::HighSpeed => {
                let uframes = distribute_8_microframes(ms_frames);
                let first = uframes[0];
                let mut i = 1;
                while i < 8 {
                    self.push_packet_frames(uframes[i]);
                    i += 1;
                }
                first
            }
            BusSpeed::FullSpeed => ms_frames,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_distribute_8_microframes_exact_sums() {
        for n in 40..=100 {
            let d = distribute_8_microframes(n);
            let sum: u16 = d.iter().sum();
            assert_eq!(sum, n, "sum mismatch for {n}: {d:?}");
            let min = *d.iter().min().unwrap();
            let max = *d.iter().max().unwrap();
            assert!(max - min <= 1, "uneven distribution for {n}: {d:?}");
        }
        assert_eq!(distribute_8_microframes(44), [6, 5, 6, 5, 6, 5, 6, 5]);
        assert_eq!(distribute_8_microframes(48), [6, 6, 6, 6, 6, 6, 6, 6]);
        assert_eq!(
            distribute_8_microframes(96),
            [12, 12, 12, 12, 12, 12, 12, 12]
        );
    }

    /// Patterns produced by executing `fn_80004b050` / `fn_80004ae40` of the real `dyncrd_u.sys`
    /// in an emulator: `(frames_per_ms, base, patterns for frames_per_ms - 2 ..= +2)`.
    #[test]
    fn test_microframe_patterns_match_windows_driver_golden() {
        let golden: [(u16, u16, [[u16; 8]; 5]); 4] = [
            (
                44,
                5,
                [
                    [6, 5, 5, 5, 6, 5, 5, 5],
                    [5, 5, 6, 5, 6, 5, 6, 5],
                    [6, 5, 6, 5, 6, 5, 6, 5],
                    [6, 6, 5, 6, 5, 6, 5, 6],
                    [5, 6, 6, 6, 5, 6, 6, 6],
                ],
            ),
            (
                48,
                6,
                [
                    [5, 6, 6, 6, 5, 6, 6, 6],
                    [5, 6, 6, 6, 6, 6, 6, 6],
                    [6, 6, 6, 6, 6, 6, 6, 6],
                    [7, 6, 6, 6, 6, 6, 6, 6],
                    [7, 6, 6, 6, 7, 6, 6, 6],
                ],
            ),
            (
                88,
                11,
                [
                    [10, 11, 11, 11, 10, 11, 11, 11],
                    [10, 11, 11, 11, 11, 11, 11, 11],
                    [11, 11, 11, 11, 11, 11, 11, 11],
                    [12, 11, 11, 11, 11, 11, 11, 11],
                    [12, 11, 11, 11, 12, 11, 11, 11],
                ],
            ),
            (
                96,
                12,
                [
                    [11, 12, 12, 12, 11, 12, 12, 12],
                    [11, 12, 12, 12, 12, 12, 12, 12],
                    [12, 12, 12, 12, 12, 12, 12, 12],
                    [13, 12, 12, 12, 12, 12, 12, 12],
                    [13, 12, 12, 12, 13, 12, 12, 12],
                ],
            ),
        ];
        for (ms, base, patterns) in golden {
            for (i, want) in patterns.iter().enumerate() {
                assert_eq!(
                    distribute_8_microframes_from(base, ms + i as u16 - 2),
                    *want,
                    "ms={ms} i={i}"
                );
            }
        }
    }

    #[test]
    fn test_full_speed_implicit_feedback() {
        let mut fb = FeedbackTracker::new(BusSpeed::FullSpeed, SampleRate::Hz48000, 0);
        for n in [48, 49, 47, 48] {
            fb.ingest_capture_packet(Some(n));
        }
        fb.ingest_capture_packet(None); // lost packet -> nominal
        fb.ingest_capture_packet(Some(3)); // implausible -> nominal
        let got: Vec<u16> = (0..6).map(|_| fb.next_out_packet_frames()).collect();
        assert_eq!(got, [48, 49, 47, 48, 48, 48]);
        assert_eq!(fb.stats.nominal_fallbacks, 0);
        assert_eq!(fb.stats.invalid_packets, 2);
    }

    #[test]
    fn test_feedback_binterval4_and_missed_packet_repair() {
        let mut fb = FeedbackTracker::new(BusSpeed::HighSpeed, SampleRate::Hz44100, 4);
        // Normal 44-frame packet
        fb.ingest_packet(&[44, 44, 0, 0]);
        assert_eq!(fb.queued_packets(), 8);
        assert_eq!(fb.stats.valid_packets, 1);

        // Missed / corrupt packet (0x00 out of range [42..=46])
        fb.ingest_packet(&[0, 0, 0, 0]);
        assert_eq!(fb.stats.invalid_packets, 1);
        assert_eq!(fb.queued_packets(), 8);

        // Next valid packet reports curr=45, prev=44 -> repairs the missed slot + pushes curr!
        fb.ingest_packet(&[45, 44, 0, 0]);
        assert_eq!(fb.stats.repaired_packets, 1);
        assert_eq!(fb.stats.valid_packets, 2);
        assert_eq!(fb.queued_packets(), 24);

        let mut total = 0u32;
        for _ in 0..24 {
            total += fb.next_out_packet_frames() as u32;
        }
        assert_eq!(total, 44 + 44 + 45);
    }

    #[test]
    fn test_nominal_fallback_exact_44100() {
        let mut fb = FeedbackTracker::new(BusSpeed::HighSpeed, SampleRate::Hz44100, 4);
        // Over 10 ms (80 microframes), exact sum must be 441 frames
        let mut sum = 0u32;
        for _ in 0..80 {
            sum += fb.next_out_packet_frames() as u32;
        }
        assert_eq!(sum, 441);
    }
}
