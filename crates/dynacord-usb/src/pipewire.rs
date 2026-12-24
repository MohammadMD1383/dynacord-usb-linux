//! Safe Rust wrapper over `pipewire_shim.c` exposing the Dynacord interface as native
//! PipeWire `Audio/Source` (Capture) and `Audio/Sink` (Playback) nodes.

use std::io;
#[cfg(feature = "pipewire")]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dynacord_proto::{BusSpeed, SampleRate};

#[cfg(feature = "pipewire")]
use crate::clockmatch::{cushion_frames, Capture, Playback};
use crate::engine::StreamQueues;

#[cfg(feature = "pipewire")]
mod ffi {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    pub struct DynacordPwCtx {
        _private: [u8; 0],
    }

    pub type CaptureCb =
        extern "C" fn(userdata: *mut c_void, dst: *mut i32, frames: usize, channels: u32) -> f64;
    pub type PlaybackCb =
        extern "C" fn(userdata: *mut c_void, src: *const i32, frames: usize, channels: u32) -> f64;
    pub type LostCb = extern "C" fn(userdata: *mut c_void);

    extern "C" {
        pub fn dynacord_pw_start(
            sample_rate: u32,
            channels: u32,
            quantum_frames: u32,
            capture_cb: CaptureCb,
            playback_cb: PlaybackCb,
            lost_cb: LostCb,
            userdata: *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> *mut DynacordPwCtx;

        pub fn dynacord_pw_stop(ctx: *mut DynacordPwCtx);
    }
}

/// Shared with the two process callbacks. PipeWire may run them on different data threads, so each
/// direction's controller is only ever touched by its own callback.
#[cfg(feature = "pipewire")]
struct CallbackState {
    queues: Arc<StreamQueues>,
    sample_rate: u32,
    capture: std::cell::UnsafeCell<Capture>,
    playback: std::cell::UnsafeCell<Playback>,
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_lost(userdata: *mut std::ffi::c_void) {
    if let Some(state) = unsafe { (userdata as *const CallbackState).as_ref() } {
        state.queues.backend_failed.store(true, Ordering::Release);
    }
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_capture(
    userdata: *mut std::ffi::c_void,
    dst: *mut i32,
    frames: usize,
    channels: u32,
) -> f64 {
    if userdata.is_null() || dst.is_null() || frames == 0 {
        return 1.0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    let ch = channels as usize;
    let out = unsafe { std::slice::from_raw_parts_mut(dst, frames * ch) };

    // Safety: only this callback accesses `capture`.
    let step = unsafe { &mut *state.capture.get() }.step(
        q.capture_audio.available_read(),
        frames,
        state.sample_rate,
        q.urb_frames.load(Ordering::Acquire),
        q.now_ns()
            .saturating_sub(q.capture_push_ns.load(Ordering::Acquire)),
    );
    q.capture_audio.skip_consumer(step.skip_frames);
    if step.take_frames < frames {
        q.stats.capture_rebuffers.fetch_add(1, Ordering::Relaxed);
    }
    q.stats
        .capture_ppm
        .store(((step.speed - 1.0) * 1e6) as i64 as u64, Ordering::Relaxed);

    let mut chunk = [[0i32; 4]; 64];
    let mut done = 0usize;
    while done < step.take_frames {
        let n = (step.take_frames - done).min(chunk.len());
        let got = q.capture_audio.pop_slice(&mut chunk[..n]);
        for (i, f) in chunk[..got].iter().enumerate() {
            out[(done + i) * ch..][..ch].copy_from_slice(&f[..ch]);
        }
        done += got;
        if got < n {
            break;
        }
    }
    out[done * ch..].fill(0);
    step.speed
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_playback(
    userdata: *mut std::ffi::c_void,
    src: *const i32,
    frames: usize,
    channels: u32,
) -> f64 {
    if userdata.is_null() || src.is_null() || frames == 0 {
        return 1.0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let q = &state.queues;
    let ch = channels as usize;
    let inp = unsafe { std::slice::from_raw_parts(src, frames * ch) };
    let urb_frames = q.urb_frames.load(Ordering::Acquire);
    q.playback_prefill.store(
        cushion_frames(state.sample_rate, urb_frames),
        Ordering::Release,
    );

    // Safety: only this callback accesses `playback`.
    let step = unsafe { &mut *state.playback.get() }.step(
        q.playback_running.load(Ordering::Acquire),
        q.playback_audio.available_read(),
        frames,
        state.sample_rate,
        urb_frames,
        q.now_ns()
            .saturating_sub(q.playback_pop_ns.load(Ordering::Acquire)),
    );

    if step.pad_frames > 0 {
        q.stats.playback_rebuffers.fetch_add(1, Ordering::Relaxed);
    }

    let mut chunk = [[0i32; 4]; 64];
    let mut pad = step.pad_frames;
    while pad > 0 {
        let n = pad.min(chunk.len());
        q.playback_audio.push_slice(&chunk[..n]);
        pad -= n;
    }
    for block in inp.chunks(chunk.len() * ch) {
        let n = block.len() / ch;
        for (f, s) in chunk.iter_mut().zip(block.chunks_exact(ch)) {
            f[..ch].copy_from_slice(s);
        }
        q.playback_audio.push_slice(&chunk[..n]);
    }
    step.speed
}

/// Active PipeWire audio bridge. Stops cleanly on `Drop`.
pub struct PipeWireBridge {
    #[cfg(feature = "pipewire")]
    ctx: *mut ffi::DynacordPwCtx,
    #[cfg(feature = "pipewire")]
    _state: Box<CallbackState>,
}

impl PipeWireBridge {
    #[cfg(feature = "pipewire")]
    pub fn start(
        speed: BusSpeed,
        sample_rate: SampleRate,
        quantum_frames: u32,
        queues: Arc<StreamQueues>,
    ) -> io::Result<Self> {
        let channels = speed.channels() as u32;
        let mut state = Box::new(CallbackState {
            queues,
            sample_rate: sample_rate.as_u32(),
            capture: Default::default(),
            playback: Default::default(),
        });
        let state_ptr = (&mut *state as *mut CallbackState) as *mut std::ffi::c_void;

        let mut err_buf = [0 as std::ffi::c_char; 256];
        let ctx = unsafe {
            ffi::dynacord_pw_start(
                sample_rate.as_u32(),
                channels,
                quantum_frames,
                on_pw_capture,
                on_pw_playback,
                on_pw_lost,
                state_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if ctx.is_null() {
            let msg = unsafe { std::ffi::CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(io::Error::other(msg));
        }

        Ok(Self { ctx, _state: state })
    }

    #[cfg(not(feature = "pipewire"))]
    pub fn start(
        _speed: BusSpeed,
        _sample_rate: SampleRate,
        _quantum_frames: u32,
        _queues: Arc<StreamQueues>,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Binary compiled without the 'pipewire' feature",
        ))
    }
}

impl Drop for PipeWireBridge {
    fn drop(&mut self) {
        #[cfg(feature = "pipewire")]
        {
            if !self.ctx.is_null() {
                unsafe { ffi::dynacord_pw_stop(self.ctx) };
                self.ctx = std::ptr::null_mut();
            }
        }
    }
}
