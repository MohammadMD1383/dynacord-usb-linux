//! Checks on the captured audio: repair of a known console fault and detection of lost input.

use std::time::Duration;

/// Finds samples of inputs 1 and 3 whose sign bit is left over from the previous frame.
///
/// In some 48 and 96 kHz sessions a CMS 600-3 was seen to repeat byte 0 of the 64-byte frame, which
/// carries bit 23 of these two inputs (<https://github.com/dominics/Ozzy>, `TODO.md`). Each time a
/// quiet signal crosses zero it then jumps by the full scale for one sample: a loud click.
///
/// Such a sample is recognized by three signs together: it is louder than -2.5 dBFS with the same top
/// bit as before, the signal was clearly quieter until now, and with that bit flipped the sample
/// is quiet (below -12 dBFS). Recorded sound does not do that. In passages near full scale the
/// fault cannot be told apart from real peaks, so it is left alone there.
pub struct CaptureFilter {
    repair: bool,
    /// Per input: slowly falling peak level, and the top bit as received.
    state: [(u32, bool); 4],
}

impl CaptureFilter {
    pub fn new(repair: bool) -> Self {
        Self {
            repair,
            state: [(u32::MAX >> 1, false); 4],
        }
    }

    /// Returns how many faulty samples were found.
    pub fn process(&mut self, frames: &mut [[i32; 4]]) -> u64 {
        const QUIET: u32 = 1 << 29; // a quarter of full scale
        let mut found = 0;
        for f in frames {
            for c in [0, 2] {
                let (peak, prev_sign) = self.state[c];
                let sign = f[c] < 0;
                let flipped = f[c] ^ i32::MIN;
                let mut good = f[c];
                if sign == prev_sign
                    && f[c].unsigned_abs() >= 3 * QUIET
                    && peak <= f[c].unsigned_abs() - QUIET
                    && flipped.unsigned_abs() <= QUIET
                {
                    found += 1;
                    good = flipped;
                    if self.repair {
                        f[c] = flipped;
                    }
                }
                let peak = good.unsigned_abs().max(peak - peak / 64);
                self.state[c] = (peak, sign);
            }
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
    /// Windows for which small gaps are taken seriously.
    suspicious: u32,
    started: bool,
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
            suspicious: 0,
            started: false,
        }
    }

    /// The capture queue ran empty or a transfer failed: small gaps are possible.
    pub fn suspect(&mut self) {
        self.suspicious = 4;
    }

    /// Call after each batch of capture transfers. Returns newly found lost frames.
    pub fn update(&mut self, now: Duration, captured_frames: u64) -> u64 {
        self.best = self
            .best
            .max(captured_frames as f64 - now.as_secs_f64() * self.rate);
        if now < self.window_end {
            return 0;
        }
        self.window_end = now + Self::WINDOW;
        let best = std::mem::replace(&mut self.best, f64::MIN);
        if !std::mem::replace(&mut self.started, true) {
            return 0;
        }
        let Some(base) = self.baseline.map(|b| b + self.drift) else {
            self.baseline = Some(best);
            return 0;
        };
        // Without a reason only a gap of 5 ms counts. Clock drift stays far below both limits.
        let limit = if self.suspicious > 0 {
            16.0
        } else {
            self.rate / 200.0
        };
        if base - best < limit {
            self.baseline = Some(best);
            if self.behind.take().is_none() {
                let max = self.rate * Self::WINDOW.as_secs_f64() * 300e-6;
                self.drift = (self.drift + 0.1 * (best - base)).clamp(-max, max);
            }
            self.suspicious = self.suspicious.saturating_sub(1);
            return 0;
        }
        match self.behind.take() {
            None => {
                self.behind = Some(best);
                0
            }
            Some(first) => {
                let base = base + self.drift; // two windows have passed
                let best = best.max(first);
                self.baseline = Some(best);
                self.suspicious = 0;
                // The console sends blocks of 8 frames.
                ((base - best) / 8.0).round() as u64 * 8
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
    fn stale_sign_bits_are_repaired_exactly() {
        for amplitude in [0.0001, 0.01, 0.4] {
            let clean = signal(amplitude, 997.0, 48_000);
            let mut x = clean.clone();
            make_stale(&mut x[1000..], 5);
            let broken = x.iter().zip(&clean).filter(|(a, b)| a != b).count() as u64;
            assert!(broken > 100);
            let mut kept = x.clone();
            assert!(CaptureFilter::new(true).process(&mut x) >= broken);
            assert_eq!(x, clean);
            let before = kept.clone();
            assert!(CaptureFilter::new(false).process(&mut kept) >= broken);
            assert_eq!(kept, before, "only counted when repair is off");
        }
    }

    #[test]
    fn real_audio_is_never_touched() {
        // Loud, fast and clipped signals, and noise.
        let mut noise = 1u32;
        let mut loud = signal(1.0, 5_000.0, 48_000);
        loud.extend((0..48_000).map(|i| [if i % 7 < 3 { i32::MAX } else { -i32::MAX }; 4]));
        loud.extend((0..480_000).map(|_| {
            std::array::from_fn(|_| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                ((noise as i32) >> 1) & !0xFF
            })
        }));
        let before = loud.clone();
        assert_eq!(CaptureFilter::new(true).process(&mut loud), 0);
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
        let (mut found, mut lost, mut noise) = (0, 0, 7u32);
        for n in 1..20_000u64 {
            // Transfers of 3 ms on a 150 ppm faster clock.
            let mut ms = n as f64 * 3.0 / 1.000_15;
            if n == 5_000 {
                lost += 144;
                d.suspect();
            }
            // Busy computer: most wake-ups are late, some of them by a lot.
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if noise >> 30 != 0 {
                ms += (noise >> 20) as f64 % 20.0;
            }
            if n == 9_000 {
                d.suspect();
            }
            found += d.update(Duration::from_secs_f64(ms / 1000.0), n * 144 - lost);
        }
        assert_eq!(found, 144);
    }
}
