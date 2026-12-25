//! Clock matching between the audio server and the console.
//!
//! The Dynacord hardware runs on its own crystal, while PipeWire schedules our nodes from another
//! clock (a sound card or the system timer). Even a 50 ppm difference is 2.4 frames per second at
//! 48 kHz, so a plain ring buffer between the two inevitably runs empty or full and clicks.
//!
//! [`Playback`] and [`Capture`] keep each ring at a fixed target level and return the relative
//! speed at which the resampler has to consume its input (`> 1` drains a ring that is too full).
//! They contain no I/O, so the tests can simulate long periods of drift.

/// Largest correction applied (0.5 %). Real crystals differ by well under 0.02 %.
const MAX_ADJUST: f64 = 0.005;

/// Critically damped second-order loop: ring level error in, relative rate correction out.
#[derive(Debug, Default)]
struct Loop {
    filtered: f64,
    integral: f64,
}

impl Loop {
    /// `error_s` is the level error in seconds of audio (positive = ring too full). Returns the
    /// relative speed-up of the side that consumes graph/ring input.
    fn update(&mut self, error_s: f64, dt_s: f64) -> f64 {
        const OMEGA: f64 = std::f64::consts::TAU * 0.02;
        let error_s = error_s.clamp(-0.02, 0.02);
        self.filtered += (1.0 - (-dt_s / 0.25).exp()) * (error_s - self.filtered);
        self.integral = (self.integral + OMEGA * OMEGA * self.filtered * dt_s)
            .clamp(-MAX_ADJUST / 2.0, MAX_ADJUST / 2.0);
        (2.0 * OMEGA * self.filtered + self.integral).clamp(-MAX_ADJUST, MAX_ADJUST)
    }

    /// Forget the transient but keep the learned crystal offset.
    fn restart(&mut self) {
        self.filtered = 0.0;
    }
}

/// Ring cushion in frames: one USB transfer plus 10 ms for scheduling jitter, since most desktops
/// run without realtime priority.
pub fn cushion_frames(sample_rate: u32, urb_frames: usize) -> usize {
    urb_frames + sample_rate as usize / 100
}

/// The same while the console leads the audio graph. There is no drift then, so only the variation
/// of the applications' computing time has to be covered.
pub fn console_cushion_frames(
    sample_rate: u32,
    urb_frames: usize,
    margin_ms: u32,
    realtime: bool,
) -> usize {
    let ms = if realtime {
        margin_ms
    } else {
        margin_ms.max(10)
    };
    urb_frames + (sample_rate * ms) as usize / 1000
}

/// Frames the USB side has moved since its last per-URB step, assuming it runs continuously.
fn interpolated(sample_rate: u32, urb_frames: usize, ns_since_urb: u64) -> f64 {
    (ns_since_urb as f64 * 1e-9 * sample_rate as f64).min(urb_frames as f64)
}

/// Controls the PipeWire -> USB direction.
#[derive(Debug, Default)]
pub struct Playback {
    ctl: Loop,
}

/// What to do with the block the audio server just delivered.
#[derive(Debug, PartialEq)]
pub struct PlaybackStep {
    /// Silence to queue in front of the block so the cushion is complete.
    pub pad_frames: usize,
    /// The console is not consuming yet and the cushion is full: discard this block, or it would
    /// stay queued as extra latency and take minutes to drain at the 0.5 % limit.
    pub drop_block: bool,
    pub speed: f64,
}

impl Playback {
    /// Call once per block, before pushing its `block` frames. `level` is the current ring level.
    pub fn step(
        &mut self,
        running: bool,
        level: usize,
        block: usize,
        sample_rate: u32,
        urb_frames: usize,
        ns_since_pop: u64,
    ) -> PlaybackStep {
        let target = cushion_frames(sample_rate, urb_frames);
        if !running {
            self.ctl.restart();
            return PlaybackStep {
                pad_frames: target.saturating_sub(level),
                drop_block: level >= target + block + 2 * urb_frames,
                speed: 1.0 + self.ctl.integral,
            };
        }
        let est = level as f64 - interpolated(sample_rate, urb_frames, ns_since_pop);
        let error_s = (est - target as f64) / sample_rate as f64;
        PlaybackStep {
            pad_frames: 0,
            drop_block: false,
            speed: 1.0 + self.ctl.update(error_s, block as f64 / sample_rate as f64),
        }
    }
}

/// Controls the USB -> PipeWire direction.
#[derive(Debug, Default)]
pub struct Capture {
    ctl: Loop,
    running: bool,
}

/// How to serve a request from the audio server.
#[derive(Debug, PartialEq)]
pub struct CaptureStep {
    /// Stale frames to drop first.
    pub skip_frames: usize,
    /// Frames to read from the ring; the rest of the block is silence.
    pub take_frames: usize,
    pub speed: f64,
}

impl Capture {
    /// Call once per block of `want` frames. `level` is the current ring level.
    pub fn step(
        &mut self,
        level: usize,
        want: usize,
        sample_rate: u32,
        urb_frames: usize,
        ns_since_push: u64,
    ) -> CaptureStep {
        let target = cushion_frames(sample_rate, urb_frames) as f64;
        let est = level as f64 + interpolated(sample_rate, urb_frames, ns_since_push) - want as f64;
        let idle = |speed| CaptureStep {
            skip_frames: 0,
            take_frames: 0,
            speed,
        };

        // Nobody was reading for a while: everything queued is stale. Start over.
        if est > target + (2 * want) as f64 + sample_rate as f64 / 10.0 {
            self.running = false;
            self.ctl.restart();
            return CaptureStep {
                skip_frames: level,
                ..idle(1.0 + self.ctl.integral)
            };
        }
        if !self.running {
            if est < target || level < want {
                return idle(1.0 + self.ctl.integral);
            }
            self.running = true;
            self.ctl.restart();
            let excess = (est - target) as usize;
            return CaptureStep {
                skip_frames: excess.min(level - want),
                take_frames: want,
                speed: 1.0 + self.ctl.integral,
            };
        }
        if level < want {
            self.running = false;
            return CaptureStep {
                skip_frames: 0,
                take_frames: level,
                speed: 1.0 + self.ctl.integral,
            };
        }
        let error_s = (est - target) / sample_rate as f64;
        CaptureStep {
            skip_frames: 0,
            take_frames: want,
            speed: 1.0 + self.ctl.update(error_s, want as f64 / sample_rate as f64),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Event-driven simulation: the graph clock is exact, the USB clock is `ppm` off and both
    /// sides wake up with up to `jitter_ms` of scheduling delay. Returns glitches after start-up.
    fn simulate(playback: bool, ppm: f64, quantum: usize, urb: usize, jitter_ms: f64) -> usize {
        let sr = 48_000u32;
        let dev = sr as f64 * (1.0 + ppm * 1e-6);
        let mut seed = 0x1234_5678u32;
        let mut jitter = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % 1000) as f64 / 1000.0 * jitter_ms * 1e-3
        };
        let (mut pb, mut cap) = (Playback::default(), Capture::default());
        let (mut level, mut running) = (0usize, false);
        let (mut frac, mut rate, mut last_usb, mut glitches) = (0.0f64, 1.0f64, 0.0f64, 0usize);
        let (mut n_graph, mut n_usb) = (1u64, 1u64);
        let (mut t_graph, mut t_usb) = (0.0f64, 0.001f64);
        let end = 600.0;
        while t_graph < end {
            if t_usb <= t_graph {
                if playback {
                    if !running && level >= cushion_frames(sr, urb) {
                        running = true;
                    }
                    if running {
                        if level < urb {
                            running = false;
                            level = 0;
                            glitches += usize::from(t_usb > 1.0);
                        } else {
                            level -= urb;
                        }
                    }
                } else {
                    level = (level + urb).min(32768);
                }
                last_usb = t_usb;
                n_usb += 1;
                t_usb = (n_usb as f64 * urb as f64 / dev + jitter()).max(last_usb);
            } else {
                // The resampler turns `quantum` graph frames into/out of quantum/rate or *rate.
                let ns = ((t_graph - last_usb) * 1e9) as u64;
                if playback {
                    let exact = quantum as f64 / rate + frac;
                    let block = exact as usize;
                    frac = exact - block as f64;
                    let s = pb.step(running, level, block, sr, urb, ns);
                    level += s.pad_frames + block;
                    rate = s.speed;
                } else {
                    let exact = quantum as f64 * rate + frac;
                    let want = exact as usize;
                    frac = exact - want as f64;
                    let s = cap.step(level, want, sr, urb, ns);
                    if t_graph > 1.0 && (s.take_frames < want || s.skip_frames > 0) {
                        glitches += 1;
                    }
                    level -= s.skip_frames + s.take_frames;
                    rate = s.speed;
                }
                n_graph += 1;
                t_graph = (n_graph as f64 * quantum as f64 / sr as f64 + jitter()).max(t_graph);
            }
        }
        glitches
    }

    #[test]
    fn ten_minutes_of_drift_without_a_glitch() {
        for playback in [true, false] {
            for ppm in [-300.0, -50.0, 0.0, 50.0, 300.0] {
                for (quantum, urb) in [(128, 144), (256, 144), (1024, 144), (2048, 144), (256, 48)]
                {
                    let n = simulate(playback, ppm, quantum, urb, 6.0);
                    assert_eq!(
                        n, 0,
                        "playback={playback} ppm={ppm} quantum={quantum} urb={urb}"
                    );
                }
            }
        }
    }

    #[test]
    fn stale_capture_is_discarded_after_idle() {
        let mut c = Capture::default();
        let s = c.step(32768, 256, 48_000, 144, 0);
        assert_eq!((s.skip_frames, s.take_frames), (32768, 0));
    }
}
