//! Optional ALSA PCM loopback fallback backend (e.g., `snd-aloop`) for non-PipeWire systems
//! such as headless servers or older PulseAudio/ALSA-only distributions.
//!
//! Usage:
//!   `sudo modprobe snd-aloop`
//!   `dynacord-usb run --backend alsa --alsa-capture hw:Loopback,1,0 --alsa-playback hw:Loopback,1,1`
//! Applications then record from `hw:Loopback,0,0` and play to `hw:Loopback,0,1`.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use dynacord_proto::{BusSpeed, SampleRate};

use crate::engine::StreamQueues;

pub struct AlsaLoopbackBridge {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl AlsaLoopbackBridge {
    pub fn start(
        capture_dev: &str,
        playback_dev: &str,
        speed: BusSpeed,
        sample_rate: SampleRate,
        period_frames: u32,
        queues: Arc<StreamQueues>,
        external_stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let channels = speed.channels() as u32;
        let rate = sample_rate.as_u32();

        // Capture bridge writes USB-captured audio into an ALSA Playback PCM (e.g. Loopback,1,0)
        // so user apps can capture from the paired Loopback,0,0.
        let pcm_to_host = open_pcm(
            capture_dev,
            Direction::Playback,
            rate,
            channels,
            period_frames,
        )?;
        // Playback bridge reads host playback audio from an ALSA Capture PCM (e.g. Loopback,1,1)
        // fed by user apps playing into Loopback,0,1.
        let pcm_from_host = open_pcm(
            playback_dev,
            Direction::Capture,
            rate,
            channels,
            period_frames,
        )?;

        // Fixed cushion against scheduling jitter. Unlike the PipeWire backend this one does not
        // match clocks, so an occasional dropout from drift is expected.
        queues
            .playback_prefill
            .store(period_frames as usize * 2, Ordering::Release);

        let local_stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        {
            let q = Arc::clone(&queues);
            let s1 = Arc::clone(&local_stop);
            let s2 = Arc::clone(&external_stop);
            threads.push(
                thread::Builder::new()
                    .name("dynacord-alsa-cap".to_string())
                    .spawn(move || {
                        run_capture_writer(
                            pcm_to_host,
                            channels as usize,
                            period_frames as usize,
                            q,
                            s1,
                            s2,
                        );
                    })?,
            );
        }

        {
            let q = Arc::clone(&queues);
            let s1 = Arc::clone(&local_stop);
            let s2 = Arc::clone(&external_stop);
            threads.push(
                thread::Builder::new()
                    .name("dynacord-alsa-pb".to_string())
                    .spawn(move || {
                        run_playback_reader(
                            pcm_from_host,
                            channels as usize,
                            period_frames as usize,
                            q,
                            s1,
                            s2,
                        );
                    })?,
            );
        }

        Ok(Self {
            stop: local_stop,
            threads,
        })
    }
}

impl Drop for AlsaLoopbackBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn open_pcm(
    name: &str,
    dir: Direction,
    rate: u32,
    channels: u32,
    period_frames: u32,
) -> io::Result<PCM> {
    let pcm = PCM::new(name, dir, false).map_err(|e| {
        io::Error::other(format!("Failed to open ALSA PCM '{name}' ({dir:?}): {e}"))
    })?;
    {
        let hwp = HwParams::any(&pcm).map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_channels(channels)
            .map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_rate(rate, ValueOr::Nearest)
            .map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_format(Format::s32())
            .map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_access(Access::RWInterleaved)
            .map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_period_size_near(period_frames as i64, ValueOr::Nearest)
            .map_err(|e| io::Error::other(e.to_string()))?;
        hwp.set_buffer_size_near((period_frames * 4) as i64)
            .map_err(|e| io::Error::other(e.to_string()))?;
        pcm.hw_params(&hwp)
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    pcm.prepare().map_err(|e| io::Error::other(e.to_string()))?;
    Ok(pcm)
}

fn run_capture_writer(
    pcm: PCM,
    channels: usize,
    period: usize,
    queues: Arc<StreamQueues>,
    local_stop: Arc<AtomicBool>,
    external_stop: Arc<AtomicBool>,
) {
    let Ok(io_w) = pcm.io_i32() else {
        return;
    };
    let mut frames_4ch = vec![[0i32; 4]; period];
    let mut interleaved = vec![0i32; period * channels];

    while !local_stop.load(Ordering::Relaxed) && !external_stop.load(Ordering::Relaxed) {
        let popped = queues.capture_audio.pop_slice(&mut frames_4ch);
        for f in &mut frames_4ch[popped..period] {
            *f = [0, 0, 0, 0];
        }
        for i in 0..period {
            for c in 0..channels {
                interleaved[i * channels + c] = frames_4ch[i][c];
            }
        }
        match io_w.writei(&interleaved) {
            Ok(_) => {}
            Err(e) => {
                let _ = pcm.try_recover(e, true);
            }
        }
    }
}

fn run_playback_reader(
    pcm: PCM,
    channels: usize,
    period: usize,
    queues: Arc<StreamQueues>,
    local_stop: Arc<AtomicBool>,
    external_stop: Arc<AtomicBool>,
) {
    let Ok(io_r) = pcm.io_i32() else {
        return;
    };
    let mut interleaved = vec![0i32; period * channels];
    let mut frames_4ch = vec![[0i32; 4]; period];

    while !local_stop.load(Ordering::Relaxed) && !external_stop.load(Ordering::Relaxed) {
        match io_r.readi(&mut interleaved) {
            Ok(n) => {
                for i in 0..n {
                    let mut f = [0i32; 4];
                    for c in 0..channels {
                        f[c] = interleaved[i * channels + c];
                    }
                    frames_4ch[i] = f;
                }
                queues.playback_audio.push_slice(&frames_4ch[..n]);
            }
            Err(e) => {
                let _ = pcm.try_recover(e, true);
            }
        }
    }
}
