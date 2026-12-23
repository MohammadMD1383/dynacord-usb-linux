//! Safe Rust wrapper over `pipewire_shim.c` exposing the Dynacord interface as native
//! PipeWire `Audio/Source` (Capture) and `Audio/Sink` (Playback) nodes.

use std::io;
use std::sync::Arc;

use dynacord_proto::{BusSpeed, SampleRate};

use crate::engine::StreamQueues;

#[cfg(feature = "pipewire")]
mod ffi {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    pub struct DynacordPwCtx {
        _private: [u8; 0],
    }

    pub type CaptureCb =
        extern "C" fn(userdata: *mut c_void, dst: *mut i32, frames: usize, channels: u32) -> usize;
    pub type PlaybackCb =
        extern "C" fn(userdata: *mut c_void, src: *const i32, frames: usize, channels: u32);

    extern "C" {
        pub fn dynacord_pw_start(
            sample_rate: u32,
            channels: u32,
            quantum_frames: u32,
            capture_cb: CaptureCb,
            playback_cb: PlaybackCb,
            userdata: *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> *mut DynacordPwCtx;

        pub fn dynacord_pw_stop(ctx: *mut DynacordPwCtx);
    }
}

#[cfg(feature = "pipewire")]
struct CallbackState {
    queues: Arc<StreamQueues>,
    /// Target drift watermark: keep ring latency bounded without cutting live audio.
    max_ring_frames: usize,
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_capture(
    userdata: *mut std::ffi::c_void,
    dst: *mut i32,
    frames: usize,
    channels: u32,
) -> usize {
    if userdata.is_null() || dst.is_null() || frames == 0 {
        return 0;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let ch = channels as usize;
    let out = unsafe { std::slice::from_raw_parts_mut(dst, frames * ch) };

    // Bound capture backlog so latency stays low if PipeWire started reading late
    let avail = state.queues.capture_audio.available_read();
    if avail > state.max_ring_frames {
        let drop_n = avail - (state.max_ring_frames / 2);
        state.queues.capture_audio.skip_consumer(drop_n);
    }

    // Fast path for 4-channel USB 2.0 (zero extra scratch allocation!)
    if ch == 4 {
        let dst_frames = unsafe {
            std::slice::from_raw_parts_mut(dst as *mut [i32; 4], frames)
        };
        let popped = state.queues.capture_audio.pop_slice(dst_frames);
        for f in &mut dst_frames[popped..frames] {
            *f = [0, 0, 0, 0];
        }
        return frames;
    }

    // 2-channel USB 1.1 path
    let mut written = 0usize;
    for i in 0..frames {
        let mut tmp = [[0i32; 4]; 1];
        if state.queues.capture_audio.pop_slice(&mut tmp) == 1 {
            out[i * ch] = tmp[0][0];
            if ch >= 2 {
                out[i * ch + 1] = tmp[0][1];
            }
            written += 1;
        } else {
            for c in 0..ch {
                out[i * ch + c] = 0;
            }
        }
    }
    written
}

#[cfg(feature = "pipewire")]
extern "C" fn on_pw_playback(
    userdata: *mut std::ffi::c_void,
    src: *const i32,
    frames: usize,
    channels: u32,
) {
    if userdata.is_null() || src.is_null() || frames == 0 {
        return;
    }
    let state = unsafe { &*(userdata as *const CallbackState) };
    let ch = channels as usize;

    if ch == 4 {
        let src_frames = unsafe {
            std::slice::from_raw_parts(src as *const [i32; 4], frames)
        };
        state.queues.playback_audio.push_slice(src_frames);
        return;
    }

    let inp = unsafe { std::slice::from_raw_parts(src, frames * ch) };
    for i in 0..frames {
        let l = inp[i * ch];
        let r = if ch >= 2 { inp[i * ch + 1] } else { 0 };
        state.queues.playback_audio.push_one([l, r, 0, 0]);
    }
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
        let max_ring_frames = ((sample_rate.as_u32() as usize) / 25).max(quantum_frames as usize * 8);
        let mut state = Box::new(CallbackState {
            queues,
            max_ring_frames,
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
                state_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if ctx.is_null() {
            let msg = unsafe { std::ffi::CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(io::Error::new(io::ErrorKind::Other, msg));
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
