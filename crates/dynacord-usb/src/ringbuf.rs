//! Lock-free single-producer single-consumer (SPSC) ring buffers for zero-allocation
//! real-time bridging between the USB URB loop and audio/MIDI backends.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Lock-free SPSC ring buffer storing arbitrary `Copy` items (e.g. `[i32; 4]` audio frames
/// or `u8` MIDI bytes). Capacity is always a power of two.
pub struct SpscRing<T: Copy + Default> {
    buf: Box<[UnsafeCell<T>]>,
    mask: usize,
    read_idx: AtomicUsize,
    write_idx: AtomicUsize,
    pub overruns: AtomicU64,
    pub underruns: AtomicU64,
}

// Safety: `SpscRing` enforces single-producer / single-consumer access via `Acquire`/`Release`
// index handoff on `read_idx` and `write_idx`, so producer and consumer never touch the same slot.
unsafe impl<T: Copy + Default + Send> Sync for SpscRing<T> {}
unsafe impl<T: Copy + Default + Send> Send for SpscRing<T> {}

impl<T: Copy + Default> SpscRing<T> {
    /// Create a new ring buffer with capacity rounded up to a power of two (minimum 64).
    pub fn with_capacity(min_cap: usize) -> Self {
        let cap = min_cap.max(64).next_power_of_two();
        let mut vec = Vec::with_capacity(cap);
        for _ in 0..cap {
            vec.push(UnsafeCell::new(T::default()));
        }
        Self {
            buf: vec.into_boxed_slice(),
            mask: cap - 1,
            read_idx: AtomicUsize::new(0),
            write_idx: AtomicUsize::new(0),
            overruns: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn available_read(&self) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Relaxed);
        w.wrapping_sub(r)
    }

    /// Items ever written, wrapping around. For the producer.
    pub fn written(&self) -> usize {
        self.write_idx.load(Ordering::Relaxed)
    }

    /// Items ever read, wrapping around. For the consumer.
    pub fn read(&self) -> usize {
        self.read_idx.load(Ordering::Relaxed)
    }

    #[inline]
    #[allow(dead_code)]
    pub fn available_write(&self) -> usize {
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        self.buf.len() - w.wrapping_sub(r)
    }

    /// Clear all queued items (call only when producer & consumer are idle, or from consumer).
    #[allow(dead_code)]
    pub fn clear_consumer(&self) {
        let w = self.write_idx.load(Ordering::Acquire);
        self.read_idx.store(w, Ordering::Release);
    }

    /// Push as many items from `src` as fit. Returns count written; increments `overruns`
    /// if `src` could not be completely written.
    pub fn push_slice(&self, src: &[T]) -> usize {
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        let free = self.buf.len() - w.wrapping_sub(r);
        let n = src.len().min(free);
        if n < src.len() {
            self.overruns
                .fetch_add((src.len() - n) as u64, Ordering::Relaxed);
        }
        for (i, &item) in src.iter().enumerate().take(n) {
            let slot = (w.wrapping_add(i)) & self.mask;
            // Safety: slot is owned exclusively by producer until write_idx advances.
            unsafe {
                *self.buf[slot].get() = item;
            }
        }
        self.write_idx.store(w.wrapping_add(n), Ordering::Release);
        n
    }

    /// Push a single item. Returns `false` and increments `overruns` if full.
    #[inline]
    #[allow(dead_code)]
    pub fn push_one(&self, item: T) -> bool {
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= self.buf.len() {
            self.overruns.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let slot = w & self.mask;
        unsafe {
            *self.buf[slot].get() = item;
        }
        self.write_idx.store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pop up to `dst.len()` items into `dst`. Returns count read; increments `underruns`
    /// if fewer than `dst.len()` items were available.
    pub fn pop_slice(&self, dst: &mut [T]) -> usize {
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let n = dst.len().min(avail);
        if n < dst.len() {
            self.underruns
                .fetch_add((dst.len() - n) as u64, Ordering::Relaxed);
        }
        for (i, out) in dst.iter_mut().enumerate().take(n) {
            let slot = (r.wrapping_add(i)) & self.mask;
            // Safety: slot is owned exclusively by consumer until read_idx advances.
            *out = unsafe { *self.buf[slot].get() };
        }
        self.read_idx.store(r.wrapping_add(n), Ordering::Release);
        n
    }

    /// Pop a single item without counting underruns (ideal for event-driven MIDI FIFOs).
    #[inline]
    pub fn pop_one(&self) -> Option<T> {
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        if w == r {
            return None;
        }
        let slot = r & self.mask;
        let v = unsafe { *self.buf[slot].get() };
        self.read_idx.store(r.wrapping_add(1), Ordering::Release);
        Some(v)
    }

    /// Drop oldest `count` items from the consumer side (used for latency drift bounding).
    #[allow(dead_code)]
    pub fn skip_consumer(&self, count: usize) -> usize {
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        let n = count.min(w.wrapping_sub(r));
        self.read_idx.store(r.wrapping_add(n), Ordering::Release);
        n
    }
}

pub type AudioRing = SpscRing<[i32; 4]>;
pub type MidiByteRing = SpscRing<u8>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spsc_wraparound_and_xruns() {
        let rb = AudioRing::with_capacity(64);
        let input: Vec<[i32; 4]> = (0..50).map(|i| [i, i * 2, i * 3, i * 4]).collect();
        assert_eq!(rb.push_slice(&input), 50);
        assert_eq!(rb.available_read(), 50);

        let mut out = vec![[0i32; 4]; 30];
        assert_eq!(rb.pop_slice(&mut out), 30);
        assert_eq!(out[0], [0, 0, 0, 0]);
        assert_eq!(out[29], [29, 58, 87, 116]);

        // Push 44 more to force wraparound past 64
        let input2: Vec<[i32; 4]> = (100..144).map(|i| [i, 0, 0, 0]).collect();
        assert_eq!(rb.push_slice(&input2), 44);
        assert_eq!(rb.available_read(), 64);

        // One more overflows
        assert!(!rb.push_one([999, 0, 0, 0]));
        assert_eq!(rb.overruns.load(Ordering::Relaxed), 1);

        let mut out2 = vec![[0i32; 4]; 64];
        assert_eq!(rb.pop_slice(&mut out2), 64);
        assert_eq!(out2[0], [30, 60, 90, 120]);
        assert_eq!(out2[20], [100, 0, 0, 0]);
        assert_eq!(out2[63], [143, 0, 0, 0]);
    }
}
