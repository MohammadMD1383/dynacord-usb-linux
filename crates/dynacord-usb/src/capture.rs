//! Checks on the captured audio: repair of a known console fault and detection of lost input.

use std::time::Duration;

/// Finds samples of inputs 1 and 3 whose sign bit is left over from an earlier frame.
///
/// In some 48 and 96 kHz sessions a CMS 600-3 was seen to repeat byte 0 of the 64-byte frame, which
/// carries bit 23 of these two inputs (<https://github.com/dominics/Ozzy>, `TODO.md`). Each time a
/// quiet signal crosses zero it then jumps by the full scale for one sample: a loud click.
///
/// A drum hit or a clipped input can look like that for one sample, so a session is presumed good
/// and nothing is changed until it is proven faulty: again and again a single sample at full scale
/// with silence on both sides, which no microphone and no converter can produce. The fault then
/// stays for the whole session, and only from then on samples are repaired.
pub struct CaptureFilter {
    repair: bool,
    inputs: [Input; 2],
    /// Grows with each hit and falls by one per frame.
    evidence: u32,
    /// Hits that are not yet in a returned count.
    hits: u64,
    faulty: bool,
}

#[derive(Clone, Copy, Default)]
struct Input {
    /// The last samples as received, oldest first.
    raw: [i32; 4],
    /// The last sample after repair.
    good: i32,
}

const QUARTER: u32 = 1 << 29;
/// The sample with the other top bit.
fn flip(v: i32) -> i32 {
    v ^ i32::MIN
}
fn below(v: i32, limit: u32) -> bool {
    v.unsigned_abs() < limit
}

impl CaptureFilter {
    /// Ten hits, not counting the first two to four of each second.
    const HIT: u32 = 24_000;
    const PROOF: u32 = 9 * Self::HIT + 1;

    pub fn new(repair: bool) -> Self {
        Self {
            repair,
            inputs: Default::default(),
            evidence: 0,
            hits: 0,
            faulty: false,
        }
    }

    /// Returns how many faulty samples were found.
    pub fn process(&mut self, frames: &mut [[i32; 4]]) -> u64 {
        const SILENCE: u32 = QUARTER / 4; // -24 dBFS
        let Some(last) = frames.last().copied() else {
            return 0;
        };
        let before = self.inputs;
        for f in frames.iter() {
            self.evidence = self.evidence.saturating_sub(1);
            for (s, c) in self.inputs.iter_mut().zip([0, 2]) {
                let [a, b, x, d] = s.raw;
                if below(flip(x), SILENCE)
                    && (x < 0) == (b < 0)
                    && [a, b, d, f[c]].into_iter().all(|v| below(v, SILENCE))
                {
                    self.evidence = (self.evidence + Self::HIT).min(2 * Self::PROOF);
                    self.hits += 1;
                }
                s.raw = [b, x, d, f[c]];
            }
        }
        for (s, c) in self.inputs.iter_mut().zip([0, 2]) {
            s.good = last[c];
        }
        self.faulty |= self.evidence >= Self::PROOF;
        if !self.faulty {
            return 0;
        }
        if !self.repair {
            return std::mem::take(&mut self.hits);
        }
        // The hits before the proof stay as they are, but they are counted.
        let mut found = std::mem::take(&mut self.hits);
        for ((s, c), old) in self.inputs.iter_mut().zip([0, 2]).zip(before) {
            let (mut raw, mut good) = (old.raw[3], old.good);
            for i in 0..frames.len() {
                let x = frames[i][c];
                let next = |n: usize| frames.get(i + n).map(|f| f[c]);
                if is_stale(raw, good, x, next(1), next(2)) {
                    frames[i][c] = flip(x);
                    found += 1;
                }
                raw = x;
                good = frames[i][c];
            }
            s.good = good;
        }
        found
    }
}

/// Hides the start of a session. The first 16 frames are left over from the previous one, with a
/// spike of half the full scale on inputs 1 and 3 (seen in USB recordings of a CMS 600-3).
#[derive(Default)]
pub struct FadeIn {
    /// Frames seen so far.
    at: u64,
    rate: u64,
}

impl FadeIn {
    const SILENT_MS: u64 = 20;
    const FADE_MS: u64 = 10;

    pub fn new(rate: u32) -> Self {
        Self {
            at: 0,
            rate: rate as u64,
        }
    }

    #[cfg(test)]
    /// Frames that are not passed on unchanged.
    pub fn frames(rate: u32) -> usize {
        rate as usize * (Self::SILENT_MS + Self::FADE_MS) as usize / 1000
    }

    pub fn process(&mut self, frames: &mut [[i32; 4]]) {
        let start = self.rate * Self::SILENT_MS / 1000;
        let len = self.rate * Self::FADE_MS / 1000;
        for f in frames {
            if self.at >= start + len {
                return;
            }
            let gain = self.at.saturating_sub(start) as f64 / len as f64;
            for s in f {
                // Whole 24-bit steps, as the console sends them.
                *s = (*s as f64 * gain) as i32 & !0xFF;
            }
            self.at += 1;
        }
    }
}

/// Whether `x` has a wrong top bit, in a session with this fault. `good` is the sample before after
/// its repair, `raw` as it was received. `next` and `then` follow, if they have arrived.
fn is_stale(raw: i32, good: i32, x: i32, next: Option<i32>, then: Option<i32>) -> bool {
    if below(x, 2 * QUARTER) {
        return false;
    }
    let quiet = |v: i32| below(v, QUARTER);
    // One or two samples at full scale between quiet ones.
    if quiet(flip(x)) && quiet(good) {
        match (next, then) {
            (None, _) => return true,
            (Some(n), _) if quiet(n) => return true,
            (Some(n), t) if quiet(flip(n)) && t.map_or(true, quiet) => return true,
            _ => {}
        }
    }
    // In louder passages: the top bit did not change, and the other one fits better to both sides.
    let far = |a: i32, b: i32| (a as i64 - b as i64).abs();
    let fits = |n: i32| far(flip(x), n) < far(x, n);
    (x < 0) == (raw < 0) && next.is_some_and(|n| fits(n) && fits(good))
}

/// Time since boot as the hardware counts it. The normal clock runs up to 8 % too fast or too slow
/// while the system corrects its time over the network, which would look like lost audio.
pub fn hardware_time() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Counts input frames that the console threw away because no transfer was waiting for them.
///
/// The console does not report this. But its clock runs steadily, so the number of frames received
/// must grow with time. Single transfers arrive late whenever the computer is busy; the most punctual
/// one of a window is not. If even that falls behind and stays behind, the audio is really gone.
pub struct LossDetector {
    rate: f64,
    window_end: Duration,
    /// Frames received minus time passed, at the most punctual moment of the current window.
    best: f64,
    /// The same for the last good window; `None` during start-up.
    baseline: Option<f64>,
    /// Usual change from window to window: the console's crystal against the computer's clock.
    drift: f64,
    /// Result of the previous window if that was behind.
    behind: Option<f64>,
    /// The previous window was a little behind: perhaps in the middle of a gap.
    unsure: bool,
    /// Windows for which small gaps are taken seriously.
    suspicious: u32,
    /// Where the audio is probably missing (frames received before) and how late we were there.
    suspect: Option<(Duration, u64)>,
    /// Frames received by the end of the last good window.
    good_until: u64,
    started: bool,
}

/// Lost input audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loss {
    pub frames: u64,
    /// Frames received before the gap.
    pub after: u64,
}

impl LossDetector {
    const WINDOW: Duration = Duration::from_millis(250);

    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate as f64,
            window_end: Self::WINDOW,
            best: f64::MIN,
            baseline: None,
            drift: 0.0,
            behind: None,
            unsure: false,
            suspicious: 0,
            suspect: None,
            good_until: 0,
            started: false,
        }
    }

    /// The capture queue ran empty or a transfer failed: small gaps are possible after
    /// `captured_frames`. `late` tells how likely it is, compared to other suspects.
    pub fn suspect(&mut self, captured_frames: u64, late: Duration) {
        self.suspicious = 4;
        self.suspect = self.suspect.max(Some((late, captured_frames)));
    }

    /// Frames that should have arrived by `now` but did not, and were not reported by
    /// [`Self::update`]. For the end of a session. `None` during start-up.
    pub fn missing(&self, now: Duration, captured_frames: u64) -> Option<u64> {
        let due = self.baseline? + now.as_secs_f64() * self.rate;
        Some((due - captured_frames as f64).max(0.0) as u64)
    }

    /// Call after each batch of capture transfers. Returns newly found lost frames.
    pub fn update(&mut self, now: Duration, captured_frames: u64) -> Option<Loss> {
        self.best = self
            .best
            .max(captured_frames as f64 - now.as_secs_f64() * self.rate);
        if now < self.window_end {
            return None;
        }
        self.window_end = now + Self::WINDOW;
        let best = std::mem::replace(&mut self.best, f64::MIN);
        if !std::mem::replace(&mut self.started, true) {
            return None;
        }
        let Some(base) = self.baseline.map(|b| b + self.drift) else {
            self.baseline = Some(best);
            self.good_until = captured_frames;
            return None;
        };
        // Without a reason only a gap of 5 ms counts. Clock drift stays far below both limits.
        const SMALL: f64 = 16.0;
        let limit = if self.suspicious > 0 {
            SMALL
        } else {
            self.rate / 200.0
        };
        if (SMALL..limit).contains(&(base - best)) && !self.unsure {
            // If this is only the beginning of a gap, the next window shows all of it.
            self.unsure = true;
            self.baseline = Some(base);
            return None;
        }
        self.unsure = false;
        if base - best < limit {
            self.baseline = Some(best);
            if self.behind.take().is_none() {
                let max = self.rate * Self::WINDOW.as_secs_f64() * 300e-6;
                self.drift = (self.drift + 0.1 * (best - base)).clamp(-max, max);
            }
            self.good_until = captured_frames;
            self.suspicious = self.suspicious.saturating_sub(1);
            if self.suspicious == 0 {
                self.suspect = None;
            }
            return None;
        }
        match self.behind.take() {
            None => {
                self.behind = Some(best);
                None
            }
            Some(first) => {
                let base = base + self.drift; // two windows have passed
                let best = best.max(first);
                self.baseline = Some(best);
                // The gap may have begun shortly before the first of the two windows and ended in it:
                // then the rest shows in the next ones.
                self.suspicious = 2;
                // The console sends blocks of 8 frames.
                let frames = ((base - best) / 8.0).round() as u64 * 8;
                let after = self.suspect.map_or(self.good_until, |s| s.1);
                (frames > 0).then_some(Loss { frames, after })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(amplitude: f64, freq: f64, n: usize) -> Vec<[i32; 4]> {
        (0..n)
            .map(|i| {
                std::array::from_fn(|c| {
                    let p = std::f64::consts::TAU * freq * (c + 1) as f64 * i as f64 / 48_000.0;
                    ((p.sin() * amplitude * 8_388_607.0) as i32) << 8
                })
            })
            .collect()
    }

    /// Applies the console's fault to every n-th frame.
    fn make_stale(x: &mut [[i32; 4]], every: usize) {
        for i in (every..x.len()).step_by(every).rev() {
            for c in [0, 2] {
                x[i][c] = (x[i][c] & i32::MAX) | (x[i - 1][c] & i32::MIN);
            }
        }
    }

    #[test]
    fn stale_sign_bits_are_repaired_once_the_session_is_proven_faulty() {
        for amplitude in [0.0001, 0.01, 0.1] {
            let clean = signal(amplitude, 997.0, 48_000);
            let mut x = clean.clone();
            make_stale(&mut x, 5);
            let broken = x.iter().zip(&clean).filter(|(a, b)| a != b).count() as u64;
            assert!(broken > 100);
            let run = |repair: bool| {
                let mut y = x.clone();
                let mut f = CaptureFilter::new(repair);
                // As in the stream: the end of a transfer has no next sample yet.
                let found: u64 = y.chunks_mut(144).map(|b| f.process(b)).sum();
                (y, found)
            };
            let (y, found) = run(true);
            let left = y.iter().zip(&clean).rposition(|(a, b)| a != b);
            assert!(left.unwrap_or(0) < 6_000, "{amplitude}: {left:?}");
            assert!(found >= broken * 9 / 10, "{found} of {broken}");
            let (y, found) = run(false);
            assert!(found > 10);
            assert_eq!(y, x, "only counted when repair is off");
        }
    }

    #[test]
    fn a_session_starts_silently_and_its_first_spike_proves_nothing() {
        let clean = signal(0.1, 997.0, 48_000);
        let mut x = clean.clone();
        for f in &mut x[..16] {
            *f = [i32::MIN / 2, 0, i32::MIN / 2, 0];
        }
        let (mut filter, mut fade) = (CaptureFilter::new(true), FadeIn::new(48_000));
        let mut found = 0;
        for block in x.chunks_mut(144) {
            found += filter.process(block);
            fade.process(block);
        }
        assert_eq!(found, 0);
        assert!(x[..960].iter().all(|f| *f == [0; 4]));
        let end = FadeIn::frames(48_000);
        assert_eq!(x[end..], clean[end..]);
    }

    #[test]
    fn real_audio_is_never_touched() {
        // Loud, fast and clipped signals, and noise.
        let mut noise = 1u32;
        let mut random = move || {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            noise as i32
        };
        let mut loud = signal(1.0, 5_000.0, 48_000);
        loud.extend((0..48_000).map(|i| [if i % 7 < 3 { i32::MAX } else { -i32::MAX }; 4]));
        loud.extend((0..480_000).map(|_| std::array::from_fn(|_| (random() >> 1) & !0xFF)));
        // Drum hits out of silence, from quiet to far over full scale.
        for hit in 0..200 {
            let gain = 0.2 * (hit + 1) as f64;
            loud.extend((0..4_800).map(|i| {
                std::array::from_fn(|c| {
                    let t = (i as f64 + 0.05 * hit as f64) / 48_000.0;
                    let tone = (std::f64::consts::TAU * (300.0 + 1500.0 * c as f64) * t).cos();
                    let hiss = random() as f64 / i32::MAX as f64;
                    let v = (tone + hiss) * gain * (-t * 200.0).exp();
                    ((v.clamp(-1.0, 1.0) * 8_388_607.0) as i32) << 8
                })
            }));
        }
        let before = loud.clone();
        let mut f = CaptureFilter::new(true);
        let found: u64 = loud.chunks_mut(144).map(|b| f.process(b)).sum();
        assert_eq!(found, 0);
        assert_eq!(loud, before);
    }

    /// Bulk IN payload of USB recordings of a real console, see `tests/vm/README.md`:
    /// `DYNACORD_BULK_FILES=a.bin:b.bin cargo test -p dynacord-usb -- --ignored --nocapture real_rec`
    #[test]
    #[ignore = "needs USB recordings"]
    fn real_recordings() {
        for file in std::env::var("DYNACORD_BULK_FILES").unwrap().split(':') {
            let raw = std::fs::read(file).unwrap();
            let mut x = vec![[0; 4]; raw.len() / 64];
            let n = dynacord_proto::dma_i2s::decode_dma_buffer_4ch(&raw, &mut x);
            let peak: [f64; 4] = std::array::from_fn(|c| {
                let max = x[..n].iter().map(|f| f[c].unsigned_abs()).max().unwrap();
                20.0 * (max as f64 / i32::MAX as f64).log10()
            });
            let jumps: [usize; 4] = std::array::from_fn(|c| {
                let far = |w: &[[i32; 4]]| (w[1][c] as i64 - w[0][c] as i64).abs() > 1 << 30;
                x[..n].windows(2).filter(|w| far(w)).count()
            });
            let found = CaptureFilter::new(true).process(&mut x[..n]);
            println!(
                "{file}: {n} frames, peaks {peak:.1?} dBFS, jumps {jumps:?}, repaired {found}"
            );
        }
    }

    #[test]
    fn losses_are_counted_exactly_and_lateness_is_not_a_loss() {
        let mut d = LossDetector::new(48_000);
        let (mut found, mut lost, mut noise) = (Vec::new(), 0, 7u32);
        for n in 1..20_000u64 {
            // Transfers of 3 ms on a 150 ppm faster clock.
            let mut ms = n as f64 * 3.0 / 1.000_15;
            if n == 5_000 {
                lost += 144;
                d.suspect(4_999 * 144, Duration::from_millis(15));
            }
            // Busy computer: most wake-ups are late, some of them by a lot.
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if noise >> 30 != 0 {
                ms += (noise >> 20) as f64 % 20.0;
            }
            if n == 5_050 || n == 9_000 {
                d.suspect(n * 144, Duration::from_millis(12));
            }
            found.extend(d.update(Duration::from_secs_f64(ms / 1000.0), n * 144 - lost));
        }
        let loss = Loss {
            frames: 144,
            after: 4_999 * 144,
        };
        assert_eq!(found, [loss]);
    }
}
