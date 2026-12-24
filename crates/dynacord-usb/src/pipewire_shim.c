#include "pipewire_shim.h"

#include <pipewire/pipewire.h>
#include <pipewire/version.h>
#include <spa/node/io.h>
#include <spa/param/audio/format-utils.h>
#include <spa/pod/builder.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct dynacord_pw_ctx {
    struct pw_thread_loop *loop;
    struct pw_stream *capture_stream;  /* Audio/Source: produces frames into PipeWire */
    struct pw_stream *playback_stream; /* Audio/Sink:   consumes frames from PipeWire */
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t quantum_frames;
    dynacord_pw_capture_cb capture_cb;
    dynacord_pw_playback_cb playback_cb;
    dynacord_pw_lost_cb lost_cb;
    void *userdata;
    struct spa_io_rate_match *capture_rate;  /* resampler control areas, owned by PipeWire */
    struct spa_io_rate_match *playback_rate;
    int stopping;
};

/* `speed` > 1 means the resampler must consume its input faster (ring too full). PipeWire's
 * `rate` is the inverse: values > 1 make it produce more output per input frame. Verified against
 * PipeWire 1.6 with a device clock 200 ppm off: the wrong sign runs away to the limit. */
static void apply_rate(struct spa_io_rate_match *rm, double speed) {
    if (rm) {
        rm->rate = 1.0 / speed;
        SPA_FLAG_SET(rm->flags, SPA_IO_RATE_MATCH_FLAG_ACTIVE);
    }
}

static void on_capture_io_changed(void *userdata, uint32_t id, void *area, uint32_t size) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (id == SPA_IO_RateMatch) {
        ctx->capture_rate = area && size >= sizeof(*ctx->capture_rate) ? area : NULL;
    }
}

static void on_playback_io_changed(void *userdata, uint32_t id, void *area, uint32_t size) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (id == SPA_IO_RateMatch) {
        ctx->playback_rate = area && size >= sizeof(*ctx->playback_rate) ? area : NULL;
    }
}

static void on_state_changed(void *userdata, enum pw_stream_state old,
                             enum pw_stream_state state, const char *error) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (ctx->stopping || !ctx->lost_cb) {
        return;
    }
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) {
        ctx->lost_cb(ctx->userdata);
    }
}

static void set_err(char *buf, size_t len, const char *msg) {
    if (buf && len > 0) {
        snprintf(buf, len, "%s", msg ? msg : "unknown PipeWire error");
    }
}

static void on_capture_process(void *userdata) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(ctx->capture_stream);
    if (!b) {
        return;
    }

    struct spa_buffer *buf = b->buffer;
    if (!buf || buf->n_datas < 1 || !buf->datas[0].data) {
        pw_stream_queue_buffer(ctx->capture_stream, b);
        return;
    }

    uint32_t stride = ctx->channels * (uint32_t)sizeof(int32_t);
    uint32_t max_frames = buf->datas[0].maxsize / stride;
    uint32_t n_frames = ctx->quantum_frames;

#if PW_CHECK_VERSION(0, 3, 49)
    if (b->requested > 0) {
        n_frames = (uint32_t)b->requested;
    }
#endif
    if (n_frames == 0 || n_frames > max_frames) {
        n_frames = max_frames;
    }

    int32_t *dst = (int32_t *)buf->datas[0].data;
    if (ctx->capture_cb) {
        apply_rate(ctx->capture_rate,
                   ctx->capture_cb(ctx->userdata, dst, n_frames, ctx->channels));
    } else {
        memset(dst, 0, (size_t)n_frames * stride);
    }

    buf->datas[0].chunk->offset = 0;
    buf->datas[0].chunk->stride = (int32_t)stride;
    buf->datas[0].chunk->size = n_frames * stride;

    pw_stream_queue_buffer(ctx->capture_stream, b);
}

static void on_playback_process(void *userdata) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(ctx->playback_stream);
    if (!b) {
        return;
    }

    struct spa_buffer *buf = b->buffer;
    if (buf && buf->n_datas >= 1 && buf->datas[0].data && buf->datas[0].chunk) {
        uint32_t stride = ctx->channels * (uint32_t)sizeof(int32_t);
        uint32_t offset = buf->datas[0].chunk->offset;
        uint32_t size = buf->datas[0].chunk->size;
        if (offset < buf->datas[0].maxsize && size > 0) {
            uint32_t avail = buf->datas[0].maxsize - offset;
            if (size > avail) {
                size = avail;
            }
            uint32_t n_frames = size / stride;
            if (n_frames > 0 && ctx->playback_cb) {
                const uint8_t *base = (const uint8_t *)buf->datas[0].data + offset;
                apply_rate(ctx->playback_rate,
                           ctx->playback_cb(ctx->userdata, (const int32_t *)base, n_frames,
                                            ctx->channels));
            }
        }
    }

    pw_stream_queue_buffer(ctx->playback_stream, b);
}

static const struct pw_stream_events capture_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .io_changed = on_capture_io_changed,
    .process = on_capture_process,
};

static const struct pw_stream_events playback_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .io_changed = on_playback_io_changed,
    .process = on_playback_process,
};

static const struct spa_pod *build_audio_format(
    struct spa_pod_builder *b,
    uint32_t sample_rate,
    uint32_t channels
) {
    struct spa_audio_info_raw info;
    memset(&info, 0, sizeof(info));
    info.format = SPA_AUDIO_FORMAT_S32;
    info.rate = sample_rate;
    info.channels = channels;
    if (channels >= 4) {
        /* All four channels must be AUXn, like PipeWire's own "Pro Audio" profile. PipeWire's
         * channel mixer silences AUX channels in a layout that also contains FL/FR, and would
         * upmix stereo into the second pair for FL,FR,RL,RR. With an all-AUX layout channels are
         * paired 1:1, so stereo applications use exactly the first pair (USB 1/2, MAS-L/R). */
        info.position[0] = SPA_AUDIO_CHANNEL_AUX0;
        info.position[1] = SPA_AUDIO_CHANNEL_AUX1;
        info.position[2] = SPA_AUDIO_CHANNEL_AUX2;
        info.position[3] = SPA_AUDIO_CHANNEL_AUX3;
    } else {
        info.position[0] = SPA_AUDIO_CHANNEL_FL;
        info.position[1] = SPA_AUDIO_CHANNEL_FR;
    }
    return spa_format_audio_raw_build(b, SPA_PARAM_EnumFormat, &info);
}

dynacord_pw_ctx *dynacord_pw_start(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    dynacord_pw_capture_cb capture_cb,
    dynacord_pw_playback_cb playback_cb,
    dynacord_pw_lost_cb lost_cb,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
) {
    static int pw_initialized = 0;
    if (!pw_initialized) {
        pw_init(NULL, NULL);
        pw_initialized = 1;
    }

    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)calloc(1, sizeof(*ctx));
    if (!ctx) {
        set_err(err_buf, err_buf_len, "out of memory allocating PipeWire context");
        return NULL;
    }

    ctx->sample_rate = sample_rate;
    ctx->channels = channels;
    ctx->quantum_frames = quantum_frames > 0 ? quantum_frames : 128;
    ctx->capture_cb = capture_cb;
    ctx->playback_cb = playback_cb;
    ctx->lost_cb = lost_cb;
    ctx->userdata = userdata;

    ctx->loop = pw_thread_loop_new("dynacord-pw", NULL);
    if (!ctx->loop) {
        set_err(err_buf, err_buf_len, "pw_thread_loop_new failed");
        free(ctx);
        return NULL;
    }

    char rate_str[32];
    char chan_str[16];
    char lat_str[32];
    snprintf(rate_str, sizeof(rate_str), "%u", sample_rate);
    snprintf(chan_str, sizeof(chan_str), "%u", channels);
    snprintf(lat_str, sizeof(lat_str), "%u/%u", ctx->quantum_frames, sample_rate);

    const char *cap_desc = (channels >= 4)
        ? "Dynacord PowerMate / CMS (MAS-L/R, AUX 1-2)"
        : "Dynacord PowerMate / CMS (USB 1.1 Capture)";
    const char *pb_desc = (channels >= 4)
        ? "Dynacord PowerMate / CMS (USB 1-4)"
        : "Dynacord PowerMate / CMS (USB 1.1 Playback)";

    struct pw_properties *cap_props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_CLASS, "Audio/Source",
        PW_KEY_NODE_NAME, "dynacord_usb_capture",
        PW_KEY_NODE_DESCRIPTION, cap_desc,
        PW_KEY_NODE_NICK, "Dynacord Capture",
        PW_KEY_NODE_GROUP, "dynacord-usb-audio",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        PW_KEY_NODE_RATE, rate_str,
        PW_KEY_NODE_LATENCY, lat_str,
        NULL
    );

    struct pw_properties *pb_props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_CLASS, "Audio/Sink",
        PW_KEY_NODE_NAME, "dynacord_usb_playback",
        PW_KEY_NODE_DESCRIPTION, pb_desc,
        PW_KEY_NODE_NICK, "Dynacord Playback",
        PW_KEY_NODE_GROUP, "dynacord-usb-audio",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        PW_KEY_NODE_RATE, rate_str,
        PW_KEY_NODE_LATENCY, lat_str,
        NULL
    );

    struct pw_loop *raw_loop = pw_thread_loop_get_loop(ctx->loop);
    ctx->capture_stream = pw_stream_new_simple(
        raw_loop,
        "dynacord-usb-capture",
        cap_props,
        &capture_events,
        ctx
    );
    ctx->playback_stream = pw_stream_new_simple(
        raw_loop,
        "dynacord-usb-playback",
        pb_props,
        &playback_events,
        ctx
    );

    if (!ctx->capture_stream || !ctx->playback_stream) {
        set_err(err_buf, err_buf_len, "pw_stream_new_simple failed (is PipeWire running?)");
        dynacord_pw_stop(ctx);
        return NULL;
    }

    uint8_t cap_pod_buf[1024];
    struct spa_pod_builder cap_b = SPA_POD_BUILDER_INIT(cap_pod_buf, sizeof(cap_pod_buf));
    const struct spa_pod *cap_params[1];
    cap_params[0] = build_audio_format(&cap_b, sample_rate, channels);

    uint8_t pb_pod_buf[1024];
    struct spa_pod_builder pb_b = SPA_POD_BUILDER_INIT(pb_pod_buf, sizeof(pb_pod_buf));
    const struct spa_pod *pb_params[1];
    pb_params[0] = build_audio_format(&pb_b, sample_rate, channels);

    enum pw_stream_flags flags =
        (enum pw_stream_flags)(PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS);

    /* Audio/Source produces audio OUT into PipeWire */
    int rc1 = pw_stream_connect(
        ctx->capture_stream,
        PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        flags,
        cap_params,
        1
    );
    /* Audio/Sink consumes audio IN from PipeWire */
    int rc2 = pw_stream_connect(
        ctx->playback_stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        flags,
        pb_params,
        1
    );

    if (rc1 < 0 || rc2 < 0) {
        set_err(err_buf, err_buf_len, "pw_stream_connect failed (is PipeWire daemon active?)");
        dynacord_pw_stop(ctx);
        return NULL;
    }

    if (pw_thread_loop_start(ctx->loop) < 0) {
        set_err(err_buf, err_buf_len, "pw_thread_loop_start failed");
        dynacord_pw_stop(ctx);
        return NULL;
    }

    return ctx;
}

void dynacord_pw_stop(dynacord_pw_ctx *ctx) {
    if (!ctx) {
        return;
    }
    ctx->stopping = 1;
    if (ctx->loop) {
        pw_thread_loop_stop(ctx->loop);
    }
    if (ctx->capture_stream) {
        pw_stream_destroy(ctx->capture_stream);
        ctx->capture_stream = NULL;
    }
    if (ctx->playback_stream) {
        pw_stream_destroy(ctx->playback_stream);
        ctx->playback_stream = NULL;
    }
    if (ctx->loop) {
        pw_thread_loop_destroy(ctx->loop);
        ctx->loop = NULL;
    }
    free(ctx);
}
