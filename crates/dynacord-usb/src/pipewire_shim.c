#include "pipewire_shim.h"

#include <pipewire/impl.h>
#include <pipewire/pipewire.h>
#include <pipewire/version.h>
#include <spa/node/io.h>
#include <spa/param/audio/format-utils.h>
#include <spa/pod/builder.h>

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* The four-channel nodes. The everyday stereo devices keep the names that these had up to v0.2.0,
 * so a default device saved in the desktop settings stays plain stereo. */
#define CAPTURE_NODE "dynacord_usb_capture_4ch"
#define PLAYBACK_NODE "dynacord_usb_playback_4ch"

static const char *const channel_names[] = { "FL", "FR", "RL", "RR" };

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
    struct pw_context *split_context; /* hosts the per-channel devices; NULL when disabled */
    int split_wanted;
    int split_loaded;
    int capture_ready;
    int playback_ready;
};

/* One selectable mono or stereo device on top of the four-channel one. */
struct split_device {
    const char *name;
    const char *description;
    uint32_t first; /* first console channel */
    uint32_t count; /* 1 = mono, 2 = stereo */
    int priority;   /* the main stereo pair wins if the session manager must pick a default */
};

static const struct split_device split_sources[] = {
    { "dynacord_usb_capture", "Dynacord IN L/R (stereo)", 0, 2, 30 },
    { "dynacord_in_l", "Dynacord IN L (mono)", 0, 1, 5 },
    { "dynacord_in_r", "Dynacord IN R (mono)", 1, 1, 5 },
    { "dynacord_in_aux", "Dynacord IN AUX 1-2 (stereo)", 2, 2, 10 },
    { "dynacord_in_aux1", "Dynacord IN AUX 1 (mono)", 2, 1, 5 },
    { "dynacord_in_aux2", "Dynacord IN AUX 2 (mono)", 3, 1, 5 },
};

static const struct split_device split_sinks[] = {
    { "dynacord_usb_playback", "Dynacord OUT L/R, USB 1-2 (stereo)", 0, 2, 30 },
    { "dynacord_out_1", "Dynacord OUT L, USB 1 (mono)", 0, 1, 5 },
    { "dynacord_out_2", "Dynacord OUT R, USB 2 (mono)", 1, 1, 5 },
    { "dynacord_out_34", "Dynacord OUT USB 3-4 (stereo)", 2, 2, 10 },
    { "dynacord_out_3", "Dynacord OUT USB 3 (mono)", 2, 1, 5 },
    { "dynacord_out_4", "Dynacord OUT USB 4 (mono)", 3, 1, 5 },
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

/* Runs one PipeWire loopback between `d` and its channels of the four-channel node `target`. Both
 * ends live in the same graph cycle, so the device shares the console's clock matching. */
static void load_split_device(struct dynacord_pw_ctx *ctx, const struct split_device *d,
                              int is_source, const char *target) {
    if (d->first + d->count > ctx->channels) {
        return; /* USB 1.1 has only the first pair */
    }

    const char *pos = d->count == 1 ? "MONO" : "FL FR";
    char raw_pos[32];
    snprintf(raw_pos, sizeof(raw_pos), "%s %s", channel_names[d->first],
             d->count == 2 ? channel_names[d->first + 1] : "");

    char device[512];
    char link[512];
    snprintf(device, sizeof(device),
             "media.class = Audio/%s node.name = \"%s\" node.description = \"%s\" "
             "node.nick = \"%s\" priority.session = %d device.icon-name = audio-card-usb "
             "audio.position = [ %s ]",
             is_source ? "Source" : "Sink", d->name, d->description, d->description,
             d->priority, pos);
    /* Passive: an unused device must not keep the graph running. */
    snprintf(link, sizeof(link),
             "node.name = \"%s.link\" node.description = \"%s\" target.object = \"%s\" "
             "node.target = \"%s\" stream.dont-remix = true node.passive = true "
             "node.dont-reconnect = true audio.position = [ %s ]",
             d->name, d->description, target, target, raw_pos);

    char args[1400];
    snprintf(args, sizeof(args),
             "{ audio.rate = %u audio.channels = %u node.latency = %u/%u "
             "capture.props = { %s } playback.props = { %s } }",
             ctx->sample_rate, d->count, ctx->quantum_frames, ctx->sample_rate,
             is_source ? link : device, is_source ? device : link);

    if (!pw_context_load_module(ctx->split_context, "libpipewire-module-loopback", args, NULL)) {
        fprintf(stderr, "[dynacord-usb] Warning: could not create '%s': %s\n",
                d->description, strerror(errno));
    }
}

/* Called on the loop thread once both four-channel nodes exist, so that the session manager finds
 * the link targets right away. */
static void load_split_devices(struct dynacord_pw_ctx *ctx) {
    ctx->split_loaded = 1;
    ctx->split_context = pw_context_new(pw_thread_loop_get_loop(ctx->loop), NULL, 0);
    if (!ctx->split_context) {
        fprintf(stderr, "[dynacord-usb] Warning: no single-channel devices: %s\n",
                strerror(errno));
        return;
    }
    for (size_t i = 0; i < SPA_N_ELEMENTS(split_sources); i++) {
        load_split_device(ctx, &split_sources[i], 1, CAPTURE_NODE);
    }
    for (size_t i = 0; i < SPA_N_ELEMENTS(split_sinks); i++) {
        load_split_device(ctx, &split_sinks[i], 0, PLAYBACK_NODE);
    }
}

static void on_state_changed(struct dynacord_pw_ctx *ctx, int *ready, enum pw_stream_state old,
                             enum pw_stream_state state) {
    if (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING) {
        *ready = 1;
        if (ctx->split_wanted && !ctx->split_loaded && ctx->capture_ready && ctx->playback_ready) {
            load_split_devices(ctx);
        }
    }
    if (ctx->stopping || !ctx->lost_cb) {
        return;
    }
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) {
        ctx->lost_cb(ctx->userdata);
    }
}

static void on_capture_state_changed(void *userdata, enum pw_stream_state old,
                                     enum pw_stream_state state, const char *error) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    on_state_changed(ctx, &ctx->capture_ready, old, state);
}

static void on_playback_state_changed(void *userdata, enum pw_stream_state old,
                                      enum pw_stream_state state, const char *error) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    on_state_changed(ctx, &ctx->playback_ready, old, state);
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
    .state_changed = on_capture_state_changed,
    .io_changed = on_capture_io_changed,
    .process = on_capture_process,
};

static const struct pw_stream_events playback_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_playback_state_changed,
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
    /* Do not use AUXn here, although PipeWire's "Pro Audio" profile does: WirePlumber forces every
     * application that opens an AUX device to two channels. A four-channel recording then has
     * silence in 3-4, and playback to 3-4 lands in 1-2. FL,FR,RL,RR is what applications ask for
     * when they open four channels, so all of them map 1:1. */
    info.position[0] = SPA_AUDIO_CHANNEL_FL;
    info.position[1] = SPA_AUDIO_CHANNEL_FR;
    if (channels >= 4) {
        info.position[2] = SPA_AUDIO_CHANNEL_RL;
        info.position[3] = SPA_AUDIO_CHANNEL_RR;
    }
    return spa_format_audio_raw_build(b, SPA_PARAM_EnumFormat, &info);
}

dynacord_pw_ctx *dynacord_pw_start(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    int split_devices,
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
    ctx->split_wanted = split_devices;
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
        ? "Dynacord IN, all 4 channels (L, R, AUX 1, AUX 2)"
        : "Dynacord PowerMate / CMS (USB 1.1 Capture)";
    const char *pb_desc = (channels >= 4)
        ? "Dynacord OUT, all 4 channels (USB 1-4)"
        : "Dynacord PowerMate / CMS (USB 1.1 Playback)";

    /* Port names shown by recording apps (needs PipeWire >= 0.3.65; older ones show AUX0-3). */
    const char *cap_names = (channels >= 4) ? "[ \"L\", \"R\", \"AUX1\", \"AUX2\" ]" : "[ \"L\", \"R\" ]";
    const char *pb_names = (channels >= 4) ? "[ \"USB1\", \"USB2\", \"USB3\", \"USB4\" ]" : "[ \"USB1\", \"USB2\" ]";

    struct pw_properties *cap_props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_CLASS, "Audio/Source",
        PW_KEY_NODE_NAME, CAPTURE_NODE,
        PW_KEY_NODE_DESCRIPTION, cap_desc,
        PW_KEY_NODE_NICK, "Dynacord Capture",
        PW_KEY_NODE_GROUP, "dynacord-usb-audio",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        PW_KEY_PRIORITY_SESSION, "20",
        "node.channel-names", cap_names,
        PW_KEY_NODE_RATE, rate_str,
        PW_KEY_NODE_LATENCY, lat_str,
        NULL
    );

    struct pw_properties *pb_props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_CLASS, "Audio/Sink",
        PW_KEY_NODE_NAME, PLAYBACK_NODE,
        PW_KEY_NODE_DESCRIPTION, pb_desc,
        PW_KEY_NODE_NICK, "Dynacord Playback",
        PW_KEY_NODE_GROUP, "dynacord-usb-audio",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        PW_KEY_PRIORITY_SESSION, "20",
        "node.channel-names", pb_names,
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
    if (ctx->split_context) {
        pw_context_destroy(ctx->split_context); /* unloads the loopback modules too */
        ctx->split_context = NULL;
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
