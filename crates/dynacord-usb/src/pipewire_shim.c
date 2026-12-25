#define _GNU_SOURCE /* RTLD_DEFAULT */

#include "pipewire_shim.h"

#include <pipewire/impl.h>
#include <pipewire/pipewire.h>
#include <pipewire/version.h>
#include <spa/node/io.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/latency-utils.h>
#include <spa/param/props.h>
#include <spa/pod/builder.h>

#include <dlfcn.h>
#include <errno.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

/* The four-channel nodes. The everyday stereo devices keep the names that these had up to v0.2.0,
 * so a default device saved in the desktop settings stays plain stereo. */
#define CAPTURE_NODE "dynacord_usb_capture_4ch"
#define PLAYBACK_NODE "dynacord_usb_playback_4ch"

static const char *const channel_names[] = { "FL", "FR", "RL", "RR" };

/* Smooths the times at which blocks arrive (a delay-locked loop with the same formulas as
 * spa/utils/dll.h, which PipeWire 0.3.48 does not install). */
struct smoother {
    double z1, z2, z3;
    double w0, w1, w2;
};

static void smoother_init(struct smoother *s, uint64_t block, uint32_t rate) {
    const double bandwidth_hz = 0.128;
    double w = 2.0 * M_PI * bandwidth_hz * block / rate;
    s->z1 = s->z2 = s->z3 = 0.0;
    s->w0 = 1.0 - exp(-20.0 * w);
    s->w1 = w * 1.5 / block;
    s->w2 = w / 1.5;
}

/* `late` is in frames. Returns the speed of the console's clock, 1 = nominal. */
static double smoother_update(struct smoother *s, double late) {
    s->z1 += s->w0 * (s->w1 * late - s->z1);
    s->z2 += s->w0 * (s->z1 - s->z2);
    s->z3 += s->w2 * s->z2;
    return 1.0 - (s->z2 + s->z3);
}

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
    struct spa_source *volume_event;
    struct pw_context *split_context; /* hosts the per-channel devices; NULL when disabled */
    int split_wanted;
    int split_loaded;
    int capture_ready;
    int playback_ready;

    /* Console clock */
    int console_clock;
    dynacord_pw_available_cb available_cb;
    dynacord_pw_latency_cb latency_cb;
    struct pw_loop *data_loop;       /* realtime loop of the capture stream */
    struct spa_source *ready_event;  /* on data_loop, signalled by the USB thread */
    struct spa_source *cycle_timer;  /* on data_loop */
    struct spa_source *latency_timer;
    uint32_t reported_latency[2];
    /* Only used on data_loop: */
    struct spa_io_position *position;
    struct smoother smoother;
    uint64_t last_cycle_ns;
    double expected_ns; /* smoothed time at which the next block is complete */
    double cycle_speed;
    double due_ns;      /* start of the next cycle, or 0 while its block is incomplete */
    int first_cycle;
};

/* End of `struct spa_io_clock`. Our release is built with the headers of PipeWire 0.3.48, which
 * still call these bytes padding. Their place has been fixed since PipeWire 0.3.65. */
struct clock_target {
    struct spa_fraction rate;
    uint64_t duration;
};

static struct clock_target *clock_target(struct spa_io_clock *clock) {
    return (struct clock_target *)(&clock->next_nsec + 1);
}

/* Up to PipeWire 1.2 only this configuration gives the audio threads of a program realtime
 * priority. Without it a busy desktop delays our nodes, and with them the whole audio graph. Since
 * 1.4 the default configuration does it, and the other one no longer exists. */
static const char *realtime_config(void) {
    int major = 0, minor = 0;
    sscanf(pw_get_library_version(), "%d.%d", &major, &minor);
    return major < 1 || (major == 1 && minor < 3) ? "client-rt.conf" : "client.conf";
}

/* The console can only lead with a PipeWire that lets drivers read their target. */
static int runtime_can_lead(void) {
    int major = 0;
    return sscanf(pw_get_library_version(), "%d", &major) == 1 && major >= 1;
}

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

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return SPA_TIMESPEC_TO_NSEC(&ts);
}

static int console_leads(struct dynacord_pw_ctx *ctx) {
    return ctx->console_clock && pw_stream_is_driving(ctx->capture_stream);
}

/* USB delivers audio in steps of one transfer, so blocks are complete a little early or late. This
 * starts the cycles at even distances instead, which gives applications the full block time. It adds
 * nothing to the round trip: that is a fixed number of samples, whenever they are processed.
 *
 * Runs on the realtime loop whenever audio has arrived and when a cycle is due. */
static void clock_graph(struct dynacord_pw_ctx *ctx) {
    struct spa_io_position *pos = ctx->position;
    if (!pos || !console_leads(ctx) ||
        pw_stream_get_state(ctx->capture_stream, NULL) != PW_STREAM_STATE_STREAMING) {
        ctx->last_cycle_ns = 0;
        ctx->due_ns = 0;
        return;
    }
    struct clock_target *target = clock_target(&pos->clock);
    if (target->duration == 0 || target->rate.denom == 0) {
        return;
    }
    size_t frames = target->duration * ctx->sample_rate / target->rate.denom;
    size_t transfer = 0;
    uint64_t age_ns = 0;
    size_t available = ctx->available_cb(ctx->userdata, &transfer, &age_ns);
    if (available < frames) {
        return;
    }
    uint64_t now = now_ns();
    double cycle_ns = (double)target->duration * SPA_NSEC_PER_SEC / target->rate.denom;

    if (ctx->due_ns == 0) {
        /* A new block is complete. */
        /* When its last sample was recorded: count back from the last transfer. */
        double complete_ns =
            (double)(now - age_ns) - 1e9 * (available - frames) / ctx->sample_rate;
        double late_ns = complete_ns - ctx->expected_ns;
        ctx->first_cycle = now - ctx->last_cycle_ns > cycle_ns + 100 * SPA_NSEC_PER_MSEC;
        if (ctx->first_cycle || late_ns > 5e6 || late_ns < -5e6) {
            smoother_init(&ctx->smoother, target->duration, target->rate.denom);
            ctx->expected_ns = complete_ns;
            late_ns = 0;
        }
        ctx->cycle_speed = smoother_update(&ctx->smoother, late_ns * 1e-9 * target->rate.denom);
        /* The sample may have to wait for the rest of its transfer. If the computer was busy and
         * several cycles are due, still give the applications time to finish each. */
        ctx->due_ns = SPA_MAX(ctx->expected_ns + 1e9 * transfer / ctx->sample_rate,
                              ctx->last_cycle_ns + cycle_ns * 0.5);
        ctx->expected_ns += cycle_ns / ctx->cycle_speed;
    }
    if (now + 20 * SPA_NSEC_PER_USEC < ctx->due_ns) {
        uint64_t due = (uint64_t)ctx->due_ns;
        struct timespec at = {
            .tv_sec = due / SPA_NSEC_PER_SEC,
            .tv_nsec = due % SPA_NSEC_PER_SEC,
        };
        pw_loop_update_timer(ctx->data_loop, ctx->cycle_timer, &at, NULL, true);
        return;
    }

    pos->clock.nsec = (uint64_t)ctx->due_ns;
    pos->clock.rate = target->rate;
    pos->clock.position += pos->clock.duration;
    pos->clock.duration = target->duration;
    pos->clock.delay = 0;
    pos->clock.rate_diff = ctx->cycle_speed;
    pos->clock.next_nsec = (uint64_t)(ctx->due_ns + cycle_ns / ctx->cycle_speed);
    ctx->last_cycle_ns = now;
    ctx->due_ns = 0;
    pw_stream_trigger_process(ctx->capture_stream);
}

static void on_capture_ready(void *userdata, uint64_t count) {
    clock_graph((struct dynacord_pw_ctx *)userdata);
}

void dynacord_pw_capture_ready(dynacord_pw_ctx *ctx) {
    pw_loop_signal_event(ctx->data_loop, ctx->ready_event);
}

/* Tell applications the delay of `stream`, so that they can line up recorded tracks. */
static void publish_latency(struct pw_stream *stream, enum spa_direction direction,
                            uint32_t frames) {
    uint8_t buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    struct spa_latency_info info;
    memset(&info, 0, sizeof(info));
    info.direction = direction;
    info.min_quantum = info.max_quantum = 1.0f;
    info.min_rate = info.max_rate = frames;
    const struct spa_pod *params[1] = { spa_latency_build(&b, SPA_PARAM_Latency, &info) };
    pw_stream_update_params(stream, params, 1);
}

static void on_latency_timer(void *userdata, uint64_t expirations) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    uint32_t frames[2] = { 0, 0 };
    ctx->latency_cb(ctx->userdata, frames);
    for (int i = 0; i < 2; i++) {
        uint32_t old = ctx->reported_latency[i];
        uint32_t change = frames[i] > old ? frames[i] - old : old - frames[i];
        /* Applications recompute their delay compensation each time: skip insignificant changes. */
        if (change <= 4) {
            continue;
        }
        ctx->reported_latency[i] = frames[i];
        if (i == 0) {
            publish_latency(ctx->capture_stream, SPA_DIRECTION_OUTPUT, frames[i]);
        } else {
            publish_latency(ctx->playback_stream, SPA_DIRECTION_INPUT, frames[i]);
        }
    }
}

/* `speed` > 1 means the resampler must consume its input faster (ring too full). PipeWire's
 * `rate` is the inverse: values > 1 make it produce more output per input frame. Verified against
 * PipeWire 1.6 with a device clock 200 ppm off: the wrong sign runs away to the limit. */
static void apply_rate(struct spa_io_rate_match *rm, double speed) {
    if (rm) {
        rm->rate = 1.0 / speed;
        SPA_FLAG_SET(rm->flags, SPA_IO_RATE_MATCH_FLAG_ACTIVE);
    }
}

static void stop_resampling(struct spa_io_rate_match *rm) {
    if (rm) {
        rm->rate = 1.0;
        SPA_FLAG_CLEAR(rm->flags, SPA_IO_RATE_MATCH_FLAG_ACTIVE);
    }
}

static void on_capture_io_changed(void *userdata, uint32_t id, void *area, uint32_t size) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (id == SPA_IO_RateMatch) {
        ctx->capture_rate = area && size >= sizeof(*ctx->capture_rate) ? area : NULL;
    } else if (id == SPA_IO_Position) {
        ctx->position = area && size >= sizeof(*ctx->position) ? area : NULL;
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
             "node.want-driver = true audio.position = [ %s ]",
             is_source ? "Source" : "Sink", d->name, d->description, d->description,
             d->priority, pos);
    /* Passive: an unused device must not keep the graph running. */
    snprintf(link, sizeof(link),
             "media.class = Stream/%s/Audio/Internal "
             "node.name = \"%s.link\" node.description = \"%s\" target.object = \"%s\" "
             "node.target = \"%s\" stream.dont-remix = true node.passive = true "
             "node.dont-reconnect = true node.want-driver = true audio.position = [ %s ]",
             is_source ? "Input" : "Output", d->name, d->description, target, target, raw_pos);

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
    ctx->split_context = pw_context_new(
        pw_thread_loop_get_loop(ctx->loop),
        pw_properties_new(PW_KEY_CONFIG_NAME, realtime_config(), NULL), 0);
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

/* Console frames in the current cycle while the console leads. */
static uint32_t leading_frames(const struct dynacord_pw_ctx *ctx) {
    const struct spa_io_clock *c = &ctx->position->clock;
    return (uint32_t)(c->duration * ctx->sample_rate / SPA_MAX(c->rate.denom, 1u));
}

static void on_capture_process(void *userdata) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(ctx->capture_stream);
    if (!b) {
        if (ctx->position && console_leads(ctx)) {
            /* The applications have not finished the previous cycle and will hear silence. */
            ctx->capture_cb(ctx->userdata, NULL, leading_frames(ctx), ctx->channels,
                            DYNACORD_PW_CONSOLE);
        }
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

    /* The resampler's request. pw_buffer.requested carries the same number, but only from 0.3.50. */
    if (ctx->capture_rate && ctx->capture_rate->size > 0) {
        n_frames = ctx->capture_rate->size;
    }
    int clock = DYNACORD_PW_FOLLOW;
    if (ctx->position && console_leads(ctx)) {
        n_frames = SPA_MIN(leading_frames(ctx), max_frames);
        clock = ctx->first_cycle ? DYNACORD_PW_CONSOLE_START : DYNACORD_PW_CONSOLE;
    }
    if (n_frames == 0 || n_frames > max_frames) {
        n_frames = max_frames;
    }

    int32_t *dst = (int32_t *)buf->datas[0].data;
    double speed = ctx->capture_cb(ctx->userdata, dst, n_frames, ctx->channels, clock);
    if (clock == DYNACORD_PW_FOLLOW) {
        apply_rate(ctx->capture_rate, speed);
    } else {
        stop_resampling(ctx->capture_rate);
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
            if (n_frames > 0) {
                const uint8_t *base = (const uint8_t *)buf->datas[0].data + offset;
                int clock = console_leads(ctx) ? DYNACORD_PW_CONSOLE : DYNACORD_PW_FOLLOW;
                double speed = ctx->playback_cb(ctx->userdata, (const int32_t *)base, n_frames,
                                                ctx->channels, clock);
                if (clock == DYNACORD_PW_FOLLOW) {
                    apply_rate(ctx->playback_rate, speed);
                } else {
                    stop_resampling(ctx->playback_rate);
                }
            }
        }
    }

    pw_stream_queue_buffer(ctx->playback_stream, b);
}

/* WirePlumber restores volumes for stream nodes, and gives a node that has never been used two
 * volumes. pipewire-pulse then shows channels 3-4 at 0 %, and the first move of the volume slider
 * writes that 0 back: AUX 1-2 are muted, and WirePlumber remembers it. Always hold one volume per
 * channel. Done from a loop event: setting a control inside the control callback re-enters the
 * converter and crashes PipeWire 1.6. */
static void fix_volumes(struct dynacord_pw_ctx *ctx, struct pw_stream *stream) {
    const struct pw_stream_control *c =
        stream ? pw_stream_get_control(stream, SPA_PROP_channelVolumes) : NULL;
    if (!c || c->n_values == ctx->channels) {
        return;
    }
    float v[SPA_AUDIO_MAX_CHANNELS];
    for (uint32_t i = 0; i < ctx->channels; i++) {
        v[i] = i < c->n_values ? c->values[i] : c->n_values > 0 ? c->values[0] : 1.0f;
    }
    pw_stream_set_control(stream, SPA_PROP_channelVolumes, ctx->channels, v, 0);
}

static void on_volume_event(void *userdata, uint64_t count) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    (void)count;
    fix_volumes(ctx, ctx->capture_stream);
    fix_volumes(ctx, ctx->playback_stream);
}

static void on_control_info(void *userdata, uint32_t id, const struct pw_stream_control *control) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (id == SPA_PROP_channelVolumes && control->n_values != ctx->channels && ctx->volume_event) {
        pw_loop_signal_event(pw_thread_loop_get_loop(ctx->loop), ctx->volume_event);
    }
}

static const struct pw_stream_events capture_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_capture_state_changed,
    .control_info = on_control_info,
    .io_changed = on_capture_io_changed,
    .process = on_capture_process,
};

static const struct pw_stream_events playback_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_playback_state_changed,
    .control_info = on_control_info,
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

/* Looked up at run time: PipeWire 0.3.48, which releases are built with, has neither function,
 * and a direct call would stop the whole driver from loading there. */
static struct pw_loop *stream_data_loop(struct pw_stream *stream) {
    struct pw_loop *(*of_stream)(struct pw_stream *) =
        (struct pw_loop *(*)(struct pw_stream *))dlsym(RTLD_DEFAULT, "pw_stream_get_data_loop");
    if (of_stream) {
        return of_stream(stream);
    }
    struct pw_data_loop *(*of_context)(struct pw_context *) =
        (struct pw_data_loop * (*)(struct pw_context *))
            dlsym(RTLD_DEFAULT, "pw_context_get_data_loop");
    if (!of_context) {
        return NULL;
    }
    return pw_data_loop_get_loop(of_context(pw_core_get_context(pw_stream_get_core(stream))));
}

/* The list of event sources belongs to the realtime thread, so change it there. */
static int do_add_clock_sources(struct spa_loop *loop, bool async, uint32_t seq, const void *data,
                              size_t size, void *userdata) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    ctx->ready_event = pw_loop_add_event(ctx->data_loop, on_capture_ready, ctx);
    ctx->cycle_timer = pw_loop_add_timer(ctx->data_loop, on_capture_ready, ctx);
    return 0;
}

static int do_remove_clock_sources(struct spa_loop *loop, bool async, uint32_t seq,
                                 const void *data, size_t size, void *userdata) {
    struct dynacord_pw_ctx *ctx = (struct dynacord_pw_ctx *)userdata;
    if (ctx->ready_event) {
        pw_loop_destroy_source(ctx->data_loop, ctx->ready_event);
    }
    if (ctx->cycle_timer) {
        pw_loop_destroy_source(ctx->data_loop, ctx->cycle_timer);
    }
    ctx->ready_event = ctx->cycle_timer = NULL;
    return 0;
}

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
    ctx->available_cb = available_cb;
    ctx->latency_cb = latency_cb;
    ctx->userdata = userdata;
    if (console_clock && !runtime_can_lead()) {
        fprintf(stderr, "[dynacord-usb] Warning: the console clock needs PipeWire 1.0 or later, "
                        "this is %s; following the computer's clock instead\n",
                pw_get_library_version());
        console_clock = 0;
    }
    ctx->console_clock = console_clock;

    ctx->loop = pw_thread_loop_new("dynacord-pw", NULL);
    if (!ctx->loop) {
        set_err(err_buf, err_buf_len, "pw_thread_loop_new failed");
        free(ctx);
        return NULL;
    }

    char rate_str[32];
    char chan_str[16];
    char lat_str[32];
    snprintf(rate_str, sizeof(rate_str), "1/%u", sample_rate);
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
        "node.want-driver", "true",
        "node.physical", "true",
        "node.terminal", "true",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        SPA_KEY_AUDIO_POSITION, channels >= 4 ? "FL,FR,RL,RR" : "FL,FR",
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
        "node.want-driver", "true",
        "node.physical", "true",
        "node.terminal", "true",
        PW_KEY_NODE_VIRTUAL, "false",
        PW_KEY_DEVICE_ICON_NAME, "audio-card-usb",
        PW_KEY_AUDIO_CHANNELS, chan_str,
        SPA_KEY_AUDIO_POSITION, channels >= 4 ? "FL,FR,RL,RR" : "FL,FR",
        PW_KEY_PRIORITY_SESSION, "20",
        "node.channel-names", pb_names,
        PW_KEY_NODE_RATE, rate_str,
        PW_KEY_NODE_LATENCY, lat_str,
        NULL
    );

    pw_properties_set(cap_props, PW_KEY_CONFIG_NAME, realtime_config());
    pw_properties_set(pb_props, PW_KEY_CONFIG_NAME, realtime_config());

    if (console_clock) {
        /* Above every sound card (at most 2000 or so) and PipeWire's own dummy driver. */
        pw_properties_set(cap_props, "priority.driver", "35001");
        pw_properties_set(pb_props, "priority.driver", "35000");
        /* Any other rate or block size would bring the resampler back. */
        pw_properties_setf(cap_props, "node.force-rate", "%u", sample_rate);
        pw_properties_setf(cap_props, "node.force-quantum", "%u", ctx->quantum_frames);
    }

    struct pw_loop *raw_loop = pw_thread_loop_get_loop(ctx->loop);
    ctx->volume_event = pw_loop_add_event(raw_loop, on_volume_event, ctx);
    /* WirePlumber stores volumes under these names. Do not go back to v0.2.0's
     * "dynacord-usb-capture" and "dynacord-usb-playback": moving the volume slider there saved
     * channels 3-4 as muted. */
    ctx->capture_stream = pw_stream_new_simple(
        raw_loop,
        "Dynacord 4-channel input",
        cap_props,
        &capture_events,
        ctx
    );
    ctx->playback_stream = pw_stream_new_simple(
        raw_loop,
        "Dynacord 4-channel output",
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

    ctx->latency_timer = pw_loop_add_timer(raw_loop, on_latency_timer, ctx);
    if (ctx->latency_timer) {
        struct timespec second = { .tv_sec = 1 };
        pw_loop_update_timer(raw_loop, ctx->latency_timer, &second, &second, false);
    }

    /* Audio/Source produces audio OUT into PipeWire */
    int rc1 = pw_stream_connect(
        ctx->capture_stream,
        PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        console_clock ? flags | PW_STREAM_FLAG_DRIVER : flags,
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

    /* The realtime loop exists once the stream is connected. */
    if (console_clock) {
        ctx->data_loop = stream_data_loop(ctx->capture_stream);
        if (!ctx->data_loop) {
            set_err(err_buf, err_buf_len, "PipeWire gives no access to its realtime loop");
            dynacord_pw_stop(ctx);
            return NULL;
        }
        pw_loop_invoke(ctx->data_loop, do_add_clock_sources, 0, NULL, 0, true, ctx);
        if (!ctx->ready_event || !ctx->cycle_timer) {
            set_err(err_buf, err_buf_len, "could not create the clock event");
            dynacord_pw_stop(ctx);
            return NULL;
        }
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
    if (ctx->data_loop) {
        pw_loop_invoke(ctx->data_loop, do_remove_clock_sources, 0, NULL, 0, true, ctx);
    }
    if (ctx->split_context) {
        pw_context_destroy(ctx->split_context); /* unloads the loopback modules too */
        ctx->split_context = NULL;
    }
    if (ctx->latency_timer) {
        pw_loop_destroy_source(pw_thread_loop_get_loop(ctx->loop), ctx->latency_timer);
    }
    if (ctx->capture_stream) {
        pw_stream_destroy(ctx->capture_stream);
        ctx->capture_stream = NULL;
    }
    if (ctx->playback_stream) {
        pw_stream_destroy(ctx->playback_stream);
        ctx->playback_stream = NULL;
    }
    if (ctx->volume_event) {
        pw_loop_destroy_source(pw_thread_loop_get_loop(ctx->loop), ctx->volume_event);
    }
    if (ctx->loop) {
        pw_thread_loop_destroy(ctx->loop);
        ctx->loop = NULL;
    }
    free(ctx);
}
