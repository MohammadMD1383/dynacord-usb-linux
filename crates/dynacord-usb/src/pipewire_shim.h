#ifndef DYNACORD_PIPEWIRE_SHIM_H
#define DYNACORD_PIPEWIRE_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct dynacord_pw_ctx dynacord_pw_ctx;

/* How the audio of one graph cycle is clocked. */
enum dynacord_pw_clock {
    /* Another device leads: the callback's return value steers PipeWire's resampler. */
    DYNACORD_PW_FOLLOW = 0,
    /* The console leads: every frame is passed on unchanged and the return value is ignored. For
     * capture, dst is NULL if the applications missed a cycle; its frames must be dropped. */
    DYNACORD_PW_CONSOLE = 1,
    /* Like CONSOLE, in the first cycle after a pause. */
    DYNACORD_PW_CONSOLE_START = 2,
};

/* Callback invoked on PipeWire RT thread to pull captured audio frames from USB ring.
 * dst receives interleaved S32_LE samples (frames * channels int32_t values).
 * Returns the relative speed at which PipeWire's resampler must consume its input to follow the
 * console's clock (> 1 = ring too full). */
typedef double (*dynacord_pw_capture_cb)(void *userdata, int32_t *dst, size_t frames, uint32_t channels, int clock);

/* Callback invoked on PipeWire RT thread to push playback audio frames into USB ring.
 * src holds interleaved S32_LE samples (frames * channels int32_t values).
 * Returns the relative speed at which PipeWire's resampler must consume its input to follow the
 * console's clock (> 1 = ring too full). */
typedef double (*dynacord_pw_playback_cb)(void *userdata, const int32_t *src, size_t frames, uint32_t channels, int clock);

/* Captured frames that wait in the USB ring. `transfer` receives the frames of one USB
 * transfer, `age_ns` the time since the last one. */
typedef size_t (*dynacord_pw_available_cb)(void *userdata, size_t *transfer, uint64_t *age_ns);

/* Delay in frames, on top of one graph cycle, that applications must compensate: [0] = capture,
 * [1] = playback. Called about once per second from the PipeWire thread loop. */
typedef void (*dynacord_pw_latency_cb)(void *userdata, uint32_t frames[2]);

/* Callback invoked once if the connection to the PipeWire daemon is lost. */
typedef void (*dynacord_pw_lost_cb)(void *userdata);

/* Start PipeWire thread loop with virtual Audio/Source (capture) and Audio/Sink (playback) nodes.
 * `split_devices` != 0 also creates mono and stereo devices for the single channels and pairs.
 * `console_clock` != 0 lets the console clock the whole audio graph, without any resampling. The
 * USB thread must then call dynacord_pw_capture_ready() after new data has arrived.
 * Returns NULL on failure (e.g., PipeWire daemon not running). */
dynacord_pw_ctx *dynacord_pw_start(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    int split_devices,
    int console_clock,
    dynacord_pw_capture_cb capture_cb,
    dynacord_pw_playback_cb playback_cb,
    dynacord_pw_available_cb available_cb,
    dynacord_pw_latency_cb latency_cb,
    dynacord_pw_lost_cb lost_cb,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
);

/* Tell the graph that captured audio has arrived. Realtime safe, may be called from any thread. */
void dynacord_pw_capture_ready(dynacord_pw_ctx *ctx);

/* Stop PipeWire thread loop, disconnect streams, and free resources. */
void dynacord_pw_stop(dynacord_pw_ctx *ctx);

#ifdef __cplusplus
}
#endif

#endif /* DYNACORD_PIPEWIRE_SHIM_H */
