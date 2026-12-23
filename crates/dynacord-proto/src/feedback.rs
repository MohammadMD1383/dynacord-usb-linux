//! Proprietary Ploytec Isochronous IN feedback parser and 8-microframe OUT scheduler.
//!
//! Verified from `dyncrd_u.sys`:
//! - Feedback URB setup (`fn_800037850`, `fn_800037a30`): 9 URBs in flight, 5 packets/URB, 4 bytes/packet.
//! - `bInterval == 4` (1 ms feedback on USB 2.0 HS, `fn_80004bcd0`):
//!   - `pkt[0]` (`i8`): exact total audio frames for the current 1 ms interval, valid in `[base-2 ..= base+2]`.
//!   - `pkt[1]` (`i8`): previous 1 ms interval's audio frame count (repairs missed/corrupt previous packet).
//!   - `fn_80004ae40`: distributes that 1 ms frame count evenly across 8 microframes.
//! - `bInterval != 4` (`fn_80004bb50`):
//!   - `pkt[0]` (`i8`): direct single-packet audio frame count.

use crate::{BusSpeed, SampleRate};

/// Number of concurrent Isochronous IN feedback URBs (`dyncrd_u.sys`).
pub const FEEDBACK_URB_COUNT: usize = 9;
/// Isochronous packets per feedback URB (`dyncrd_u.sys`).
pub const FEEDBACK_PACKETS_PER_URB: usize = 5;
/// Bytes per Isochronous feedback packet (`dyncrd_u.sys`).
pub const FEEDBACK_PACKET_BYTES: usize = 4;

/// Capacity of the internal microframe schedule queue (must be power of 2).
const QUEUE_CAP: usize = 256;
const QUEUE_MASK: usize = QUEUE_CAP - 1;

/// Spreads a 1 ms audio frame count `frames_per_ms` evenly across 8 × 125 µs high-speed
/// microframes, matching `PGFramePatternObserver` (`fn_80004ae40`).
///
/// Examples:
/// - `44` -> `[6, 5, 6, 5, 6, 5, 6, 5]` (sum = 44)
/// - `45` -> `[6, 6, 5, 6, 5, 6, 5, 6]` (sum = 45)
/// - `48` -> `[6, 6, 6, 6, 6, 6, 6, 6]` (sum = 48)
/// - `88` -> `[11; 8]` (sum = 88)
/// - `89` -> `[12, 11, 11, 11, 11, 11, 11, 11]` (sum = 89)
/// - `96` -> `[12; 8]` (sum = 96)
pub const fn distribute_8_microframes(frames_per_ms: u16) -> [u16; 8] {
    let base = frames_per_ms / 8;
    let rem = frames_per_ms % 8;
    let mut out = [base; 8];
    let mut acc: u16 = 0;
    let mut i = 0;
    while i < 8 {
        acc += rem;
        if acc >= 8 {
            acc -= 8;
            out[i] = base + 1;
        }
        i += 1;
    }
    // Note: rotate left by 1 when rem > 0 so microframe 0 receives the first extra frame
    // (gives [6,5,6,5,6,5,6,5] for 44 instead of [5,6,5,6,5,6,5,6]).
    if rem > 0 {
        let mut rot = [base; 8];
        let mut acc2: u16 = 8 - rem; // pre-biased Bresenham so index 0 triggers first
        let mut j = 0;
        while j < 8 {
            acc2 += rem;
            if acc2 >= 8 {
                acc2 -= 8;
                rot[j] = base + 1;
            }
            j += 1;
        }
        return rot;
    }
    out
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

    /// Ingest one completed feedback packet (`pkt` of 1..=4 bytes).
    ///
    /// Implements both `bInterval == 4` (`fn_80004bcd0`) and `bInterval != 4` (`fn_80004bb50`).
    pub fn ingest_packet(&mut self, pkt: &[u8]) {
        if pkt.is_empty() {
            self.mark_missed_packet();
            return;
        }

        let base_ms = self.sample_rate.base_frames_per_ms() as i16;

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
                    for f in distribute_8_microframes(prev_u) {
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
                for f in distribute_8_microframes(curr_u) {
                    self.push_packet_frames(f);
                }
            } else {
                self.mark_missed_packet();
            }
        } else {
            // Case B: direct per-packet frame count (fn_80004bb50)
            let nominal_pkt = match self.speed {
                BusSpeed::HighSpeed => (base_ms + 4) / 8,
                BusSpeed::FullSpeed => base_ms,
            };
            let margin = 2;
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
