#ifndef DYNACORD_PIPEWIRE_SHIM_H
#define DYNACORD_PIPEWIRE_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct dynacord_pw_ctx dynacord_pw_ctx;

/* Callback invoked on PipeWire RT thread to pull captured audio frames from USB ring.
 * dst receives interleaved S32_LE samples (frames * channels int32_t values). */
typedef size_t (*dynacord_pw_capture_cb)(void *userdata, int32_t *dst, size_t frames, uint32_t channels);

/* Callback invoked on PipeWire RT thread to push playback audio frames into USB ring.
 * src holds interleaved S32_LE samples (frames * channels int32_t values). */
typedef void (*dynacord_pw_playback_cb)(void *userdata, const int32_t *src, size_t frames, uint32_t channels);

/* Start PipeWire thread loop with virtual Audio/Source (capture) and Audio/Sink (playback) nodes.
 * Returns NULL on failure (e.g., PipeWire daemon not running). */
dynacord_pw_ctx *dynacord_pw_start(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    dynacord_pw_capture_cb capture_cb,
    dynacord_pw_playback_cb playback_cb,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
);

/* Stop PipeWire thread loop, disconnect streams, and free resources. */
void dynacord_pw_stop(dynacord_pw_ctx *ctx);

#ifdef __cplusplus
}
#endif

#endif /* DYNACORD_PIPEWIRE_SHIM_H */
