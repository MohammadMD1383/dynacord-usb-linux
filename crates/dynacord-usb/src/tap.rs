//! The way of the captured audio from the USB thread to the recorder. Nothing here waits: whatever
//! the disk does, the USB thread only writes to memory that was reserved at the start.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::ringbuf::{AudioRing, SpscRing};

/// 43 seconds at 96 kHz: how long the disk may be busy before audio is lost.
const RING_FRAMES: usize = 1 << 22;
/// After an overflow wait for this much room, so that there is one hole and not hundreds.
const ROOM_AFTER_OVERFLOW: usize = 1 << 16;

/// Something that happened between two samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Event {
    #[default]
    None,
    /// The samples that follow have this format.
    Session { rate: u32, channels: u32 },
    /// The stream was interrupted for this many frames.
    Gap(u64),
    /// The console lost this many frames, because the computer was too late.
    Lost(u64),
    /// This many frames did not fit, because the disk was too slow.
    Overflow(u64),
}

/// `at` counts frames like the positions of the ring.
#[derive(Debug, Clone, Copy, Default)]
pub struct Note {
    pub at: usize,
    pub event: Event,
}

pub struct Tap {
    pub audio: AudioRing,
    pub notes: SpscRing<Note>,
    /// Only used by the USB thread; atomic because it is shared.
    rate: AtomicU32,
    last_push_ns: AtomicU64,
    interrupted: AtomicBool,
    overflow: AtomicU64,
}

/// Goes on while the computer sleeps.
fn now_ns() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

impl Tap {
    pub fn new() -> Self {
        Self::with_capacity(RING_FRAMES)
    }

    pub fn with_capacity(frames: usize) -> Self {
        Self {
            audio: AudioRing::with_capacity(frames),
            notes: SpscRing::with_capacity(1024),
            rate: AtomicU32::new(0),
            last_push_ns: AtomicU64::new(0),
            interrupted: AtomicBool::new(false),
            overflow: AtomicU64::new(0),
        }
    }

    fn note(&self, at: usize, event: Event) -> bool {
        self.notes.push_one(Note { at, event })
    }

    /// A streaming session begins.
    pub fn session(&self, rate: u32, channels: usize) {
        let channels = channels as u32;
        self.note(self.audio.written(), Event::Session { rate, channels });
        self.rate.store(rate, Ordering::Relaxed);
        self.interrupted.store(true, Ordering::Relaxed);
    }

    pub fn push(&self, frames: &[[i32; 4]]) {
        let now = now_ns();
        let last = self.last_push_ns.swap(now, Ordering::Relaxed);
        if self.interrupted.swap(false, Ordering::Relaxed) && last > 0 {
            let rate = self.rate.load(Ordering::Relaxed) as f64;
            let gap = ((now - last) as f64 * 1e-9 * rate) as u64;
            let gap = gap.saturating_sub(frames.len() as u64);
            self.note(self.audio.written(), Event::Gap(gap));
        }
        let mut overflow = self.overflow.load(Ordering::Relaxed);
        if overflow > 0
            && self.audio.available_write() >= ROOM_AFTER_OVERFLOW.min(self.audio.capacity() / 2)
            && self.note(self.audio.written(), Event::Overflow(overflow))
        {
            overflow = 0;
        }
        let stored = match overflow {
            0 => self.audio.push_slice(frames),
            _ => 0,
        };
        overflow += (frames.len() - stored) as u64;
        self.overflow.store(overflow, Ordering::Relaxed);
    }

    /// `frames` are missing in front of the last `ago` frames.
    pub fn lost(&self, frames: u64, ago: u64) {
        let at = self.audio.written().wrapping_sub(ago as usize);
        self.note(at, Event::Lost(frames));
    }

    /// The stream ends, and the last sample is this old. After the computer was busy that can be
    /// long before the last [`Self::push`]; the next gap begins there.
    pub fn ended(&self, age: Duration) {
        let end = now_ns().saturating_sub(age.as_nanos() as u64);
        let last = self.last_push_ns.load(Ordering::Relaxed);
        self.last_push_ns.store(last.min(end), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_that_does_not_fit_leaves_one_note_with_its_length() {
        let tap = Tap::with_capacity(1024);
        tap.session(48_000, 4);
        let block = [[1; 4]; 100];
        for _ in 0..13 {
            tap.push(&block);
        }
        let mut out = [[0; 4]; 1024];
        assert_eq!(tap.audio.pop_slice(&mut out[..300]), 300);
        tap.push(&block); // still too full
        assert_eq!(tap.audio.pop_slice(&mut out[..600]), 600);
        tap.push(&block);
        let notes: Vec<_> = std::iter::from_fn(|| tap.notes.pop_one()).collect();
        let session = Event::Session {
            rate: 48_000,
            channels: 4,
        };
        assert_eq!((notes[0].at, notes[0].event), (0, session));
        assert_eq!((notes[1].at, notes[1].event), (1024, Event::Overflow(376)));
        assert_eq!(tap.audio.available_read(), 1024 + 100 - 900);
    }
}
