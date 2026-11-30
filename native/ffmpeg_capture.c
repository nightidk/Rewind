#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <d3d11.h>
#include <dwmapi.h>
#include <mmsystem.h>
#include <errno.h>
#include <process.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavdevice/avdevice.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/opt.h>
#include <libavutil/time.h>
#include <libswscale/swscale.h>

#define MAX_TRACKS 10
#define EXPORT __declspec(dllexport)
#define TRY(expression) do { result = (expression); if (result < 0) { error_stage = #expression; goto done; } } while (0)

static __declspec(thread) const char *error_stage;

EXPORT void rewind_init(void)
{
    avdevice_register_all();
}

EXPORT int rewind_wgc_repeats(void)
{
    const AVFilter *filter = avfilter_get_by_name("gfxcapture");
    const AVClass *options = filter ? filter->priv_class : NULL;
    return options && av_opt_find(&options, "dup_frames", NULL, 0, AV_OPT_SEARCH_FAKE_OBJ) != NULL;
}

typedef struct {
    void *context;
    int (*read)(void *, uint8_t *, int);
    int (*write)(void *, const uint8_t *, int);
    int (*stopped)(void *);
    void (*progress)(void *, int64_t, int);
    void (*source_changed)(int);
} RewindIO;

typedef struct {
    AVCodecContext *codec;
    AVStream *stream;
    AVFilterContext *sink;
} Track;

static int open_track(Track *track, AVFormatContext *output, AVDictionary **options)
{
    int result = avcodec_open2(track->codec, NULL, options);
    if (result < 0)
        return result;
    track->stream = avformat_new_stream(output, NULL);
    if (!track->stream)
        return AVERROR(ENOMEM);
    track->stream->time_base = track->codec->time_base;
    return avcodec_parameters_from_context(track->stream->codecpar, track->codec);
}

static int encode(Track *track, AVFrame *frame, AVPacket *packet, AVFormatContext *output)
{
    int result = avcodec_send_frame(track->codec, frame);
    if (result < 0)
        return result;
    for (;;) {
        result = avcodec_receive_packet(track->codec, packet);
        if (result == AVERROR(EAGAIN) || result == AVERROR_EOF)
            return 0;
        if (result < 0)
            return result;
        packet->stream_index = track->stream->index;
        av_packet_rescale_ts(packet, track->codec->time_base, track->stream->time_base);
        result = av_interleaved_write_frame(output, packet);
        av_packet_unref(packet);
        if (result < 0)
            return result;
    }
}

static int write_audio(void *opaque, const uint8_t *bytes, int length)
{
    const RewindIO *io = opaque;
    return io->write(io->context, bytes, length);
}

EXPORT int rewind_aac(const char *layout, int track_count, int bitrate, const char *filters, const RewindIO *io)
{
    error_stage = NULL;
    const AVCodec *codec = avcodec_find_encoder_by_name("aac");
    AVFilterGraph *graph = avfilter_graph_alloc();
    AVFilterContext *source = NULL;
    AVFilterInOut *inputs = NULL, *outputs = NULL;
    AVFormatContext *output = NULL;
    AVIOContext *writer = NULL;
    AVFrame *raw = av_frame_alloc(), *mixed = av_frame_alloc();
    AVPacket *packet = av_packet_alloc();
    Track tracks[MAX_TRACKS] = { 0 };
    AVDictionary *options = NULL;
    int result = AVERROR(ENOMEM);
    int64_t position = 0;
    char arguments[128];

    if (!codec || !graph || !raw || !mixed || !packet || track_count < 1 || track_count > MAX_TRACKS)
        goto done;
    graph->nb_threads = 2;
    snprintf(arguments, sizeof(arguments), "sample_rate=48000:sample_fmt=s16:time_base=1/48000:channel_layout=%s", layout);
    TRY(avfilter_graph_create_filter(&source, avfilter_get_by_name("abuffer"), "input", arguments, NULL, graph));
    outputs = avfilter_inout_alloc();
    if (!outputs)
        goto done;
    outputs->name = av_strdup("0:a:0");
    outputs->filter_ctx = source;
    for (int i = track_count - 1; i >= 0; --i) {
        char label[20];
        snprintf(label, sizeof(label), "a%d", i);
        TRY(avfilter_graph_create_filter(&tracks[i].sink, avfilter_get_by_name("abuffersink"), label, NULL, NULL, graph));
        AVFilterInOut *endpoint = avfilter_inout_alloc();
        if (!endpoint) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        endpoint->name = av_strdup(label);
        endpoint->filter_ctx = tracks[i].sink;
        endpoint->next = inputs;
        inputs = endpoint;
    }
    TRY(avfilter_graph_parse_ptr(graph, filters, &inputs, &outputs, NULL));
    TRY(avfilter_graph_config(graph, NULL));
    TRY(avformat_alloc_output_context2(&output, NULL, "mp4", NULL));
    uint8_t *buffer = av_malloc(32768);
    if (buffer)
        writer = avio_alloc_context(buffer, 32768, 1, (void *)io, NULL, write_audio, NULL);
    if (!writer) {
        av_free(buffer);
        result = AVERROR(ENOMEM);
        goto done;
    }
    output->pb = writer;
    output->flags |= AVFMT_FLAG_CUSTOM_IO | AVFMT_FLAG_FLUSH_PACKETS;
    for (int i = 0; i < track_count; ++i) {
        Track *track = &tracks[i];
        track->codec = avcodec_alloc_context3(codec);
        if (!track->codec) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        track->codec->sample_rate = 48000;
        track->codec->sample_fmt = AV_SAMPLE_FMT_FLTP;
        track->codec->time_base = (AVRational){1, 48000};
        track->codec->bit_rate = bitrate;
        track->codec->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
        av_channel_layout_default(&track->codec->ch_layout, 2);
        TRY(open_track(track, output, NULL));
        av_buffersink_set_frame_size(track->sink, track->codec->frame_size);
    }
    av_dict_set(&options, "movflags", "+empty_moov+default_base_moof+skip_trailer", 0);
    av_dict_set(&options, "frag_duration", "500000", 0);
    TRY(avformat_write_header(output, &options));

    raw->nb_samples = 480;
    raw->sample_rate = 48000;
    raw->format = AV_SAMPLE_FMT_S16;
    TRY(av_channel_layout_from_string(&raw->ch_layout, layout));
    TRY(av_frame_get_buffer(raw, 0));
    for (;;) {
        TRY(av_frame_make_writable(raw));
        int size = raw->nb_samples * raw->ch_layout.nb_channels * 2;
        int captured = io->read(io->context, raw->data[0], size);
        if (captured < 0) {
            result = captured;
            goto done;
        }
        int ended = captured < size;
        if (captured == size) {
            raw->pts = position;
            position += raw->nb_samples;
            TRY(av_buffersrc_add_frame_flags(source, raw, AV_BUFFERSRC_FLAG_KEEP_REF));
        } else {
            TRY(av_buffersrc_add_frame_flags(source, NULL, 0));
        }
        for (int i = 0; i < track_count; ++i) {
            Track *track = &tracks[i];
            while ((result = av_buffersink_get_frame(track->sink, mixed)) >= 0) {
                int encoded = encode(track, mixed, packet, output);
                av_frame_unref(mixed);
                TRY(encoded);
            }
            if (result != AVERROR(EAGAIN) && result != AVERROR_EOF)
                goto done;
        }
        if (ended)
            break;
    }
    for (int i = 0; i < track_count; ++i)
        TRY(encode(&tracks[i], NULL, packet, output));
    result = av_write_trailer(output);

done:
    av_dict_free(&options);
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    avfilter_graph_free(&graph);
    for (int i = 0; i < MAX_TRACKS; ++i)
        avcodec_free_context(&tracks[i].codec);
    av_frame_free(&raw);
    av_frame_free(&mixed);
    av_packet_free(&packet);
    avformat_free_context(output);
    if (writer)
        av_freep(&writer->buffer);
    avio_context_free(&writer);
    return result;
}

typedef struct {
    int active;
    int restore_power_state;
    PROCESS_POWER_THROTTLING_STATE power_state;
} CaptureTimer;

static CaptureTimer start_capture_timer(void)
{
    CaptureTimer timer = { 0 };
    timer.active = timeBeginPeriod(1) == TIMERR_NOERROR;
    if (!timer.active)
        return timer;
    // Capture timers must stay accurate with the Rewind window behind a game.
    HANDLE process = GetCurrentProcess();
    timer.power_state.Version = PROCESS_POWER_THROTTLING_CURRENT_VERSION;
    if (GetProcessInformation(process, ProcessPowerThrottling, &timer.power_state, sizeof(timer.power_state))) {
        PROCESS_POWER_THROTTLING_STATE precise = {
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, 0
        };
        timer.restore_power_state = SetProcessInformation(process, ProcessPowerThrottling, &precise, sizeof(precise));
    }
    return timer;
}

static void stop_capture_timer(CaptureTimer *timer)
{
    if (timer->restore_power_state)
        SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &timer->power_state, sizeof(timer->power_state));
    if (timer->active)
        timeEndPeriod(1);
}

static int open_capture_graph(const char *filter, AVBufferRef *device,
                              AVFilterGraph **graph, AVFilterContext **sink)
{
    *graph = avfilter_graph_alloc();
    AVFilterInOut *inputs = avfilter_inout_alloc(), *outputs = NULL;
    int result = AVERROR(ENOMEM);
    if (!*graph || !inputs)
        goto done;
    (*graph)->nb_threads = 2;
    TRY(avfilter_graph_create_filter(sink, avfilter_get_by_name("buffersink"), "capture", NULL, NULL, *graph));
    inputs->name = av_strdup("v");
    if (!inputs->name) {
        result = AVERROR(ENOMEM);
        goto done;
    }
    inputs->filter_ctx = *sink;
    TRY(avfilter_graph_parse_ptr(*graph, filter, &inputs, &outputs, NULL));
    if (device) {
        for (unsigned i = 0; i < (*graph)->nb_filters; ++i) {
            AVFilterContext *node = (*graph)->filters[i];
            if (node->filter->flags & AVFILTER_FLAG_HWDEVICE) {
                node->hw_device_ctx = av_buffer_ref(device);
                if (!node->hw_device_ctx) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
            }
        }
    }
    TRY(avfilter_graph_config(*graph, NULL));
done:
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    if (result < 0)
        avfilter_graph_free(graph);
    return result;
}

static HWND foreground_fullscreen(HMONITOR monitor)
{
    HWND window = GetForegroundWindow();
    if (!window || window == GetDesktopWindow() || window == GetShellWindow() ||
        !IsWindowVisible(window) || IsIconic(window) ||
        MonitorFromWindow(window, MONITOR_DEFAULTTONULL) != monitor)
        return NULL;

    DWORD pid = 0;
    GetWindowThreadProcessId(window, &pid);
    if (!pid || pid == GetCurrentProcessId() ||
        (IsZoomed(window) && (GetWindowLongPtrW(window, GWL_STYLE) & WS_CAPTION)))
        return NULL;

    MONITORINFO info = { .cbSize = sizeof(info) };
    RECT bounds;
    if (!GetMonitorInfoW(monitor, &info) ||
        (FAILED(DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, &bounds, sizeof(bounds))) &&
         !GetWindowRect(window, &bounds)))
        return NULL;

    RECT screen = info.rcMonitor;
    if (abs(bounds.left - screen.left) <= 2 && abs(bounds.top - screen.top) <= 2 &&
        abs(bounds.right - screen.right) <= 2 && abs(bounds.bottom - screen.bottom) <= 2)
        return window;
    return NULL;
}

typedef struct {
    HANDLE worker;
    HWND target;
    AVBufferRef *device;
    AVFilterGraph *graph;
    AVFilterContext *sink;
    char filter[1024];
} CaptureSwitch;

static unsigned __stdcall prepare_capture_source(void *opaque)
{
    CaptureSwitch *pending = opaque;
    open_capture_graph(pending->filter, pending->device, &pending->graph, &pending->sink);
    return 0;
}

static void start_capture_switch(CaptureSwitch *pending, HWND target, const char *monitor_filter)
{
    // Keep the frame format, canvas and session clock identical for both sources.
    int count = target
        ? snprintf(pending->filter, sizeof(pending->filter), "gfxcapture=hwnd=%llu%s",
                   (unsigned long long)(uintptr_t)target, strchr(monitor_filter, ':'))
        : snprintf(pending->filter, sizeof(pending->filter), "%s", monitor_filter);
    if (count < 0 || (size_t)count >= sizeof(pending->filter))
        return;
    pending->target = target;
    pending->worker = (HANDLE)_beginthreadex(NULL, 0, prepare_capture_source, pending, 0, NULL);
}

static int capture_format_matches(const Track *track, const AVFilterContext *sink)
{
    return track->codec->width == av_buffersink_get_w(sink) &&
        track->codec->height == av_buffersink_get_h(sink) &&
        track->codec->pix_fmt == av_buffersink_get_format(sink);
}

static int copy_to_encoder_surface(AVCodecContext *codec, AVFrame *surface, const AVFrame *frame)
{
    int result = av_hwframe_get_buffer(codec->hw_frames_ctx, surface, 0);
    if (result < 0)
        return result;
    result = av_frame_copy_props(surface, frame);
    if (result < 0)
        return result;
    const AVHWFramesContext *frames = (const AVHWFramesContext *)codec->hw_frames_ctx->data;
    AVD3D11VADeviceContext *device = frames->device_ctx->hwctx;
    D3D11_BOX area = { 0, 0, 0, (UINT)frame->width, (UINT)frame->height, 1 };
    device->lock(device->lock_ctx);
    ID3D11DeviceContext_CopySubresourceRegion(device->device_context,
        (ID3D11Resource *)surface->data[0], (UINT)(uintptr_t)surface->data[1], 0, 0, 0,
        (ID3D11Resource *)frame->data[0], (UINT)(uintptr_t)frame->data[1], &area);
    device->unlock(device->lock_ctx);
    return 0;
}

EXPORT int rewind_video_capture(const char *filter, const char *encoder, const char *adapter,
                                const char *pattern, const char *index, int fps, int bitrate,
                                int list_size, unsigned segment_seconds, uintptr_t automatic_monitor,
                                const RewindIO *io)
{
    error_stage = NULL;
    const AVCodec *codec = avcodec_find_encoder_by_name(encoder);
    AVFilterGraph *graph = NULL;
    AVFormatContext *output = NULL;
    AVBufferRef *device = NULL;
    AVBufferRef *previous_texture = NULL;
    uint8_t *previous_slice = NULL;
    AVFrame *frame = av_frame_alloc();
    AVFrame *last_picture = automatic_monitor ? av_frame_alloc() : NULL;
    AVFrame *surface = NULL;
    AVPacket *packet = av_packet_alloc();
    Track track = { 0 };
    AVDictionary *options = NULL;
    int result = AVERROR(ENOMEM);
    int64_t last_pts = AV_NOPTS_VALUE, next_keyframe = AV_NOPTS_VALUE;
    int recovery_attempts = 0;
    CaptureSwitch pending = { 0 };
    HWND fullscreen = NULL, candidate = NULL, wanted = NULL;
    int64_t next_poll = 0, next_switch = 0, lost_since = 0;
    int source_error = 0;
    CaptureTimer timer = { 0 };
    const int uses_dxgi = !strncmp(filter, "ddagrab=", 8);
    char value[40];

    if (!codec || !frame || !packet || (automatic_monitor && !last_picture))
        goto done;
    if (fps >= 30 && (uses_dxgi || !strncmp(filter, "gfxcapture=", 11)))
        timer = start_capture_timer();
    if (adapter && *adapter)
        TRY(av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_D3D11VA, adapter, NULL, 0));
    pending.device = device;
    result = open_capture_graph(filter, device, &graph, &track.sink);
    if (result < 0)
        goto done;
    TRY(avformat_alloc_output_context2(&output, NULL, "segment", pattern));
    track.codec = avcodec_alloc_context3(codec);
    if (!track.codec) {
        result = AVERROR(ENOMEM);
        goto done;
    }
    track.codec->width = av_buffersink_get_w(track.sink);
    track.codec->height = av_buffersink_get_h(track.sink);
    track.codec->sample_aspect_ratio = (AVRational){1, 1};
    track.codec->pix_fmt = av_buffersink_get_format(track.sink);
    track.codec->framerate = (AVRational){fps, 1};
    track.codec->time_base = (AVRational){1, 90000};
    track.codec->bit_rate = bitrate;
    track.codec->rc_min_rate = bitrate;
    track.codec->rc_max_rate = bitrate;
    track.codec->rc_buffer_size = bitrate;
    track.codec->gop_size = fps * segment_seconds;
    track.codec->max_b_frames = 0;
    AVBufferRef *hardware_frames = av_buffersink_get_hw_frames_ctx(track.sink);
    if (automatic_monitor && hardware_frames && track.codec->pix_fmt == AV_PIX_FMT_D3D11) {
        // Keep NVENC's registered textures alive when WGC replaces its capture pool.
        const AVHWFramesContext *capture_frames = (const AVHWFramesContext *)hardware_frames->data;
        track.codec->hw_frames_ctx = av_hwframe_ctx_alloc(capture_frames->device_ref);
        surface = av_frame_alloc();
        if (!track.codec->hw_frames_ctx || !surface)
            goto done;
        AVHWFramesContext *encoder_frames = (AVHWFramesContext *)track.codec->hw_frames_ctx->data;
        encoder_frames->format = capture_frames->format;
        encoder_frames->sw_format = capture_frames->sw_format;
        encoder_frames->width = track.codec->width;
        encoder_frames->height = track.codec->height;
        TRY(av_hwframe_ctx_init(track.codec->hw_frames_ctx));
    } else if (hardware_frames) {
        track.codec->hw_frames_ctx = av_buffer_ref(hardware_frames);
        if (!track.codec->hw_frames_ctx)
            goto done;
    }
    if (!strcmp(encoder, "h264_nvenc")) {
        av_dict_set(&options, "preset", "p4", 0);
        av_dict_set(&options, "tune", "ll", 0);
        av_dict_set(&options, "zerolatency", "1", 0);
        // Submit several frames before waiting for the first bitstream from the GPU.
        av_dict_set(&options, "delay", "4", 0);
        av_dict_set(&options, "forced-idr", "1", 0);
        av_dict_set(&options, "rc", "cbr", 0);
        av_dict_set(&options, "cbr_padding", "1", 0);
    } else if (!strcmp(encoder, "libx264")) {
        av_dict_set(&options, "preset", "ultrafast", 0);
        av_dict_set(&options, "tune", "zerolatency", 0);
        av_dict_set(&options, "forced-idr", "1", 0);
        av_dict_set(&options, "x264-params", "filler=1:force-cfr=0:scenecut=0", 0);
    } else if (!strcmp(encoder, "h264_amf")) {
        av_dict_set(&options, "quality", "speed", 0);
        av_dict_set(&options, "rc", "cbr", 0);
        av_dict_set(&options, "enforce_hrd", "1", 0);
        av_dict_set(&options, "filler_data", "1", 0);
    } else if (!strcmp(encoder, "h264_qsv")) {
        av_dict_set(&options, "preset", "veryfast", 0);
        av_dict_set(&options, "forced_idr", "1", 0);
        av_dict_set(&options, "look_ahead", "0", 0);
    }
    TRY(open_track(&track, output, &options));
    av_dict_free(&options);
    av_dict_set(&options, "segment_list", index, 0);
    av_dict_set(&options, "segment_list_type", "csv", 0);
    av_dict_set(&options, "segment_format_options", "mpegts_copyts=1:mpegts_flags=+initial_discontinuity", 0);
    snprintf(value, sizeof(value), "%u", segment_seconds);
    av_dict_set(&options, "segment_time", value, 0);
    snprintf(value, sizeof(value), "%.6f", 0.5 / fps);
    av_dict_set(&options, "segment_time_delta", value, 0);
    snprintf(value, sizeof(value), "%d", list_size);
    av_dict_set(&options, "segment_list_size", value, 0);
    TRY(avformat_write_header(output, &options));

    AVRational input_clock = av_buffersink_get_time_base(track.sink);
    int64_t frame_duration = av_rescale_q(1, av_inv_q(track.codec->framerate), track.codec->time_base);
    const int recover_dxgi = device && uses_dxgi;
    if (automatic_monitor)
        io->source_changed(0);
    while (!io->stopped(io->context)) {
        if (automatic_monitor) {
            int64_t now = av_gettime_relative();
            if (now >= next_poll) {
                HWND observed = foreground_fullscreen((HMONITOR)automatic_monitor);
                if (observed == candidate && wanted != observed) {
                    wanted = observed;
                    next_switch = 0;
                }
                candidate = observed;
                next_poll = now + 100000;
            }
            if (pending.worker && WaitForSingleObject(pending.worker, 0) == WAIT_OBJECT_0) {
                CloseHandle(pending.worker);
                pending.worker = NULL;
                if (pending.graph && pending.target == (lost_since ? NULL : wanted) &&
                    capture_format_matches(&track, pending.sink)) {
                    avfilter_graph_free(&graph);
                    graph = pending.graph;
                    pending.graph = NULL;
                    track.sink = pending.sink;
                    input_clock = av_buffersink_get_time_base(track.sink);
                    fullscreen = pending.target;
                    lost_since = 0;
                    io->source_changed(fullscreen != NULL);
                }
                avfilter_graph_free(&pending.graph);
            }
            if (!pending.worker && now >= next_switch && (lost_since || wanted != fullscreen)) {
                // If a window closes or becomes unavailable, recover the display first.
                start_capture_switch(&pending, lost_since ? NULL : wanted, filter);
                next_switch = now + (lost_since ? 250000 : 1000000);
            }
            if (lost_since && now - lost_since >= 5 * AV_TIME_BASE) {
                result = source_error;
                error_stage = "could not restore WGC display capture";
                goto done;
            }
        }
        result = lost_since ? source_error : av_buffersink_get_frame(track.sink, frame);
        if (result == AVERROR(EAGAIN)) {
            av_usleep(1000);
            continue;
        }
        if (result == AVERROR_EOF && !automatic_monitor)
            break;
        if (result == AVERROR_EXTERNAL && recover_dxgi && last_pts != AV_NOPTS_VALUE) {
            // Reopen the duplication source after a desktop/fullscreen switch. The encoder,
            // segment index and independent audio timeline stay open.
            avfilter_graph_free(&graph);
            while (recovery_attempts < 12 && !io->stopped(io->context)) {
                ++recovery_attempts;
                av_usleep(250000);
                result = open_capture_graph(filter, device, &graph, &track.sink);
                if (result >= 0)
                    break;
            }
            if (io->stopped(io->context))
                break;
            if (result < 0)
                goto done;
            if (!capture_format_matches(&track, track.sink)) {
                result = AVERROR_OUTPUT_CHANGED;
                error_stage = "capture format changed after DXGI reconnect";
                goto done;
            }
            input_clock = av_buffersink_get_time_base(track.sink);
            next_keyframe = last_pts;
            continue;
        }
        int repeated = 0;
        if (result < 0 && automatic_monitor) {
            if (!lost_since) {
                source_error = result;
                lost_since = av_gettime_relative();
                next_switch = 0;
            }
            av_usleep(AV_TIME_BASE / fps);
            if (last_pts == AV_NOPTS_VALUE)
                continue;
            TRY(av_frame_ref(frame, last_picture));
            frame->pts = last_pts + frame_duration;
            repeated = 1;
        } else if (result < 0) {
            goto done;
        } else {
            frame->pts = av_rescale_q(frame->pts, input_clock, track.codec->time_base);
        }
        recovery_attempts = 0;
        frame->duration = frame_duration;
        if (frame->pts > last_pts) {
            int fresh = !repeated;
            if (fresh && frame->format == AV_PIX_FMT_D3D11 && frame->buf[0]) {
                // The capture source and FPS filter repeat frames by referencing the same texture.
                fresh = !previous_texture || previous_texture->buffer != frame->buf[0]->buffer ||
                    previous_slice != frame->data[1];
                if (fresh) {
                    TRY(av_buffer_replace(&previous_texture, frame->buf[0]));
                    previous_slice = frame->data[1];
                }
            }
            if (last_picture && !repeated)
                TRY(av_frame_replace(last_picture, frame));
            last_pts = frame->pts;
            frame->pict_type = AV_PICTURE_TYPE_NONE;
            if (next_keyframe == AV_NOPTS_VALUE)
                next_keyframe = frame->pts;
            if (frame->pts >= next_keyframe) {
                frame->pict_type = AV_PICTURE_TYPE_I;
                int64_t period = (int64_t)segment_seconds * 90000;
                next_keyframe += ((frame->pts - next_keyframe) / period + 1) * period;
            }
            if (surface) {
                TRY(copy_to_encoder_surface(track.codec, surface, frame));
                TRY(encode(&track, surface, packet, output));
                av_frame_unref(surface);
            } else {
                TRY(encode(&track, frame, packet, output));
            }
            io->progress(io->context, av_rescale_q(last_pts, track.codec->time_base, AV_TIME_BASE_Q), fresh);
        }
        av_frame_unref(frame);
    }
    TRY(encode(&track, NULL, packet, output));
    result = av_write_trailer(output);

done:
    if (pending.worker) {
        WaitForSingleObject(pending.worker, INFINITE);
        CloseHandle(pending.worker);
    }
    avfilter_graph_free(&pending.graph);
    stop_capture_timer(&timer);
    av_dict_free(&options);
    avfilter_graph_free(&graph);
    av_buffer_unref(&device);
    av_buffer_unref(&previous_texture);
    avcodec_free_context(&track.codec);
    av_frame_free(&frame);
    av_frame_free(&last_picture);
    av_frame_free(&surface);
    av_packet_free(&packet);
    avformat_free_context(output);
    return result;
}

EXPORT void rewind_av_error(int error, char *text, int length)
{
    char message[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(error, message, sizeof(message));
    if (error_stage)
        snprintf(text, length, "%s: %s", error_stage, message);
    else
        snprintf(text, length, "%s", message);
}

static int read_stream_packet(AVFormatContext *input, AVPacket *packet, int video,
                              int64_t start_us, int64_t end_us)
{
    int result;
    while ((result = av_read_frame(input, packet)) >= 0) {
        AVStream *stream = input->streams[packet->stream_index];
        if (video >= 0 ? packet->stream_index == video
                       : stream->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            if (packet->dts == AV_NOPTS_VALUE || packet->pts == AV_NOPTS_VALUE)
                return AVERROR_INVALIDDATA;
            int64_t time = av_rescale_q(packet->dts, stream->time_base, AV_TIME_BASE_Q);
            if (time >= start_us && time < end_us)
                return 0;
        }
        av_packet_unref(packet);
    }
    return result;
}

typedef struct {
    const char *const *encoders;
    const char *const *titles;
    int64_t audio_offset_us;
    int64_t duration_us;
    int video_bitrate;
    int audio_bitrate;
    int track_count;
} ReplayOptions;

static int open_video_encoder(Track *track, AVFormatContext *output, AVStream *source,
                              const ReplayOptions *config)
{
    int result = AVERROR_ENCODER_NOT_FOUND;
    for (const char *const *candidate = config->encoders; *candidate; ++candidate) {
        const char *name = *candidate;
        const AVCodec *codec = avcodec_find_encoder_by_name(name);
        if (!codec)
            continue;
        AVCodecContext *ctx = track->codec = avcodec_alloc_context3(codec);
        if (!ctx)
            return AVERROR(ENOMEM);
        ctx->width = source->codecpar->width;
        ctx->height = source->codecpar->height;
        ctx->sample_aspect_ratio = source->sample_aspect_ratio;
        ctx->framerate = source->avg_frame_rate.num ? source->avg_frame_rate : (AVRational){60, 1};
        ctx->time_base = source->time_base;
        ctx->pix_fmt = strstr(name, "_qsv") ? AV_PIX_FMT_NV12 : AV_PIX_FMT_YUV420P;
        ctx->bit_rate = config->video_bitrate;
        if (strcmp(name, "libsvtav1")) {
            ctx->rc_max_rate = config->video_bitrate;
            ctx->rc_buffer_size = config->video_bitrate;
        }
        ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
        ctx->color_range = source->codecpar->color_range;
        ctx->color_primaries = source->codecpar->color_primaries;
        ctx->color_trc = source->codecpar->color_trc;
        ctx->colorspace = source->codecpar->color_space;
        AVDictionary *options = NULL;
        if (strstr(name, "_nvenc"))
            av_dict_set(&options, "preset", "p4", 0);
        if (strstr(name, "_qsv"))
            av_dict_set(&options, "preset", "veryfast", 0);
        if (!strcmp(name, "libx265")) {
            av_dict_set(&options, "preset", "ultrafast", 0);
            av_dict_set(&options, "x265-params", "pools=2:frame-threads=2:log-level=error", 0);
        }
        if (!strcmp(name, "libsvtav1")) {
            av_dict_set(&options, "preset", "10", 0);
            av_dict_set(&options, "svtav1-params", "lp=4", 0);
        }
        if (!strcmp(name, "libaom-av1")) {
            ctx->thread_count = 4;
            av_dict_set(&options, "cpu-used", "8", 0);
            av_dict_set(&options, "row-mt", "1", 0);
        }
        result = avcodec_open2(ctx, NULL, &options);
        av_dict_free(&options);
        if (result >= 0) {
            track->stream = avformat_new_stream(output, NULL);
            if (!track->stream)
                return AVERROR(ENOMEM);
            track->stream->time_base = ctx->time_base;
            track->stream->avg_frame_rate = ctx->framerate;
            result = avcodec_parameters_from_context(track->stream->codecpar, ctx);
            if (result >= 0 && ctx->codec_id == AV_CODEC_ID_HEVC)
                track->stream->codecpar->codec_tag = MKTAG('h', 'v', 'c', '1');
            return result;
        }
        avcodec_free_context(&track->codec);
    }
    return result;
}

typedef struct {
    AVCodecContext *decoder;
    AVFrame *frame;
    AVFrame *converted;
    AVPacket *packet;
    struct SwsContext *scale;
    Track encoder;
} VideoExport;

static int transcode(VideoExport *video, AVPacket *input, AVFormatContext *output)
{
    int result = avcodec_send_packet(video->decoder, input);
    if (result < 0)
        return result;
    while ((result = avcodec_receive_frame(video->decoder, video->frame)) >= 0) {
        AVFrame *frame = video->frame;
        frame->pts = frame->best_effort_timestamp;
        frame->pict_type = AV_PICTURE_TYPE_NONE;
        if (frame->format != video->encoder.codec->pix_fmt) {
            av_frame_unref(video->converted);
            video->converted->format = video->encoder.codec->pix_fmt;
            video->converted->width = frame->width;
            video->converted->height = frame->height;
            result = sws_scale_frame(video->scale, video->converted, frame);
            if (result < 0)
                return result;
            result = av_frame_copy_props(video->converted, frame);
            if (result < 0)
                return result;
            frame = video->converted;
        }
        result = encode(&video->encoder, frame, video->packet, output);
        av_frame_unref(video->frame);
        if (result < 0)
            return result;
    }
    return result == AVERROR(EAGAIN) || result == AVERROR_EOF ? 0 : result;
}

static AVCodecContext *new_aac(int bitrate)
{
    const AVCodec *codec = avcodec_find_encoder_by_name("aac");
    AVCodecContext *ctx = codec ? avcodec_alloc_context3(codec) : NULL;
    if (ctx) {
        ctx->sample_rate = 48000;
        ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
        ctx->time_base = (AVRational){1, 48000};
        ctx->bit_rate = bitrate;
        ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
        av_channel_layout_default(&ctx->ch_layout, 2);
    }
    return ctx;
}

static int make_silence(AVCodecContext *codec, AVPacket *packet)
{
    AVFrame *frame = av_frame_alloc();
    int result = AVERROR(ENOMEM);
    if (!frame)
        return result;
    frame->format = codec->sample_fmt;
    frame->sample_rate = codec->sample_rate;
    frame->nb_samples = codec->frame_size;
    TRY(av_channel_layout_copy(&frame->ch_layout, &codec->ch_layout));
    TRY(av_frame_get_buffer(frame, 0));
    TRY(av_samples_set_silence(frame->extended_data, 0, frame->nb_samples,
                               frame->ch_layout.nb_channels, frame->format));
    frame->pts = 0;
    TRY(avcodec_send_frame(codec, frame));
    TRY(avcodec_send_frame(codec, NULL));
    TRY(avcodec_receive_packet(codec, packet));
    av_packet_free_side_data(packet);
done:
    av_frame_free(&frame);
    return result;
}

EXPORT int rewind_export(const char *video_path, const char *audio_path, const char *destination,
                         const ReplayOptions *config)
{
    error_stage = NULL;
    AVFormatContext *video = NULL, *audio = NULL, *output = NULL;
    AVPacket *picture = av_packet_alloc(), *sound = av_packet_alloc();
    AVPacket *silence = NULL, *padding = NULL;
    AVCodecContext *silent_codec = NULL;
    VideoExport conversion = { 0 };
    AVDictionary *options = NULL;
    AVStream *audio_out[MAX_TRACKS] = { 0 };
    int64_t next_audio[MAX_TRACKS] = { 0 };
    AVRational audio_clock = {1, 48000};
    int result = AVERROR(ENOMEM), picture_result, sound_result = AVERROR_EOF;
    int64_t video_start, audio_start = 0;
    int track_count = config->track_count;
    int64_t duration_samples = av_rescale_q(config->duration_us, AV_TIME_BASE_Q, audio_clock);
    if (!picture || !sound)
        goto done;
    if (track_count < 0 || track_count > MAX_TRACKS) {
        result = AVERROR(EINVAL);
        goto done;
    }
    av_dict_set(&options, "protocol_whitelist", "file,concat", 0);
    TRY(avformat_open_input(&video, video_path, NULL, &options));
    av_dict_free(&options);
    TRY(avformat_find_stream_info(video, NULL));
    int video_index;
    TRY(video_index = av_find_best_stream(video, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0));
    AVStream *video_source = video->streams[video_index];
    TRY(read_stream_packet(video, picture, video_index, INT64_MIN, INT64_MAX));
    video_start = picture->dts;
    if (audio_path) {
        TRY(avformat_open_input(&audio, audio_path, NULL, NULL));
        TRY(avformat_find_stream_info(audio, NULL));
        if (audio->nb_streams != (unsigned)track_count ||
            audio->start_time == AV_NOPTS_VALUE) {
            result = AVERROR_INVALIDDATA;
            goto done;
        }
        audio_start = audio->start_time - config->audio_offset_us;
        sound_result = read_stream_packet(audio, sound, -1, audio_start, audio_start + config->duration_us);
        if (sound_result != AVERROR_EOF)
            TRY(sound_result);
    }
    TRY(avformat_alloc_output_context2(&output, NULL, "mp4", destination));
    AVStream *video_out;
    if (*config->encoders) {
        const AVCodec *decoder = avcodec_find_decoder(video_source->codecpar->codec_id);
        conversion.decoder = decoder ? avcodec_alloc_context3(decoder) : NULL;
        conversion.frame = av_frame_alloc();
        conversion.converted = av_frame_alloc();
        conversion.packet = av_packet_alloc();
        conversion.scale = sws_alloc_context();
        if (!conversion.decoder || !conversion.frame || !conversion.converted ||
            !conversion.packet || !conversion.scale) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        TRY(avcodec_parameters_to_context(conversion.decoder, video_source->codecpar));
        conversion.decoder->pkt_timebase = video_source->time_base;
        conversion.decoder->thread_count = 2;
        TRY(avcodec_open2(conversion.decoder, decoder, NULL));
        TRY(open_video_encoder(&conversion.encoder, output, video_source, config));
        video_out = conversion.encoder.stream;
    } else {
        video_out = avformat_new_stream(output, NULL);
        if (!video_out) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        TRY(avcodec_parameters_copy(video_out->codecpar, video_source->codecpar));
        video_out->codecpar->codec_tag = 0;
        video_out->time_base = video_source->time_base;
        video_out->avg_frame_rate = video_source->avg_frame_rate;
    }
    if (track_count) {
        silent_codec = new_aac(config->audio_bitrate);
        silence = av_packet_alloc();
        padding = av_packet_alloc();
        if (!silent_codec || !silence || !padding) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        TRY(avcodec_open2(silent_codec, NULL, NULL));
    }
    for (int i = 0; i < track_count; ++i) {
        AVStream *out = audio_out[i] = avformat_new_stream(output, NULL);
        if (!out) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        if (audio) {
            const AVCodecParameters *params = audio->streams[i]->codecpar;
            if (params->codec_id != AV_CODEC_ID_AAC || params->sample_rate != 48000 ||
                av_channel_layout_compare(&params->ch_layout, &silent_codec->ch_layout)) {
                result = AVERROR_INVALIDDATA;
                goto done;
            }
            TRY(avcodec_parameters_copy(out->codecpar, params));
        } else {
            TRY(avcodec_parameters_from_context(out->codecpar, silent_codec));
            out->codecpar->initial_padding = 0;
        }
        out->codecpar->codec_tag = 0;
        out->time_base = audio_clock;
        out->disposition = i == 0 ? AV_DISPOSITION_DEFAULT : 0;
        TRY(av_dict_set(&out->metadata, "handler_name", config->titles[i], 0));
        TRY(av_dict_set(&out->metadata, "title", config->titles[i], 0));
    }
    TRY(avio_open(&output->pb, destination, AVIO_FLAG_WRITE));
    TRY(avformat_write_header(output, NULL));
    picture_result = 0;
    for (;;) {
        AVStream *audio_source = sound_result >= 0 ? audio->streams[sound->stream_index] : NULL;
        int64_t audio_sample = audio_source
            ? av_rescale_q(sound->dts, audio_source->time_base, audio_clock)
                - av_rescale_q(audio_start, AV_TIME_BASE_Q, audio_clock)
            : duration_samples;
        int pad_track = -1;
        int64_t pad_until = 0;
        for (int i = 0; i < track_count; ++i) {
            // Fragmented MP4 can return one track ahead of another in file order.
            if (audio_source && sound->stream_index != i)
                continue;
            int64_t gap = audio_sample - next_audio[i];
            if (gap > 0) {
                if (pad_track < 0 || next_audio[i] < next_audio[pad_track]) {
                    pad_track = i;
                    pad_until = gap < silent_codec->frame_size ? gap : silent_codec->frame_size;
                }
            }
        }
        int64_t sound_time = pad_track >= 0 ? next_audio[pad_track] : audio_sample;
        if (picture_result >= 0 && ((!audio_source && pad_track < 0) ||
            av_compare_ts(picture->dts - video_start, video_source->time_base, sound_time, audio_clock) <= 0)) {
            picture->pts -= video_start;
            picture->dts -= video_start;
            if (conversion.decoder) {
                TRY(transcode(&conversion, picture, output));
                av_packet_unref(picture);
            } else {
                picture->stream_index = video_out->index;
                av_packet_rescale_ts(picture, video_source->time_base, video_out->time_base);
                TRY(av_interleaved_write_frame(output, picture));
            }
            picture_result = read_stream_packet(video, picture, video_index, INT64_MIN, INT64_MAX);
            if (picture_result != AVERROR_EOF)
                TRY(picture_result);
        } else if (pad_track >= 0) {
            if (!silence->buf)
                TRY(make_silence(silent_codec, silence));
            TRY(av_packet_ref(padding, silence));
            padding->pts = padding->dts = next_audio[pad_track];
            padding->duration = pad_until;
            padding->stream_index = audio_out[pad_track]->index;
            next_audio[pad_track] += pad_until;
            av_packet_rescale_ts(padding, audio_clock, audio_out[pad_track]->time_base);
            TRY(av_interleaved_write_frame(output, padding));
        } else if (audio_source) {
            int i = sound->stream_index;
            if (audio_sample >= next_audio[i] && audio_sample < duration_samples) {
                int64_t duration = av_rescale_q(sound->duration, audio_source->time_base, audio_clock);
                if (duration <= 0)
                    duration = silent_codec->frame_size;
                if (duration > duration_samples - audio_sample)
                    duration = duration_samples - audio_sample;
                sound->pts = sound->dts = audio_sample;
                sound->duration = duration;
                sound->stream_index = audio_out[i]->index;
                next_audio[i] = audio_sample + duration;
                av_packet_rescale_ts(sound, audio_clock, audio_out[i]->time_base);
                TRY(av_interleaved_write_frame(output, sound));
            }
            av_packet_unref(sound);
            sound_result = read_stream_packet(audio, sound, -1, audio_start, audio_start + config->duration_us);
            if (sound_result != AVERROR_EOF)
                TRY(sound_result);
        } else {
            break;
        }
    }
    if (conversion.decoder) {
        TRY(transcode(&conversion, NULL, output));
        TRY(encode(&conversion.encoder, NULL, conversion.packet, output));
    }
    TRY(av_write_trailer(output));
    TRY(avio_closep(&output->pb));
done:
    av_dict_free(&options);
    av_packet_free(&picture);
    av_packet_free(&sound);
    av_packet_free(&silence);
    av_packet_free(&padding);
    av_packet_free(&conversion.packet);
    av_frame_free(&conversion.frame);
    av_frame_free(&conversion.converted);
    avcodec_free_context(&conversion.decoder);
    avcodec_free_context(&conversion.encoder.codec);
    avcodec_free_context(&silent_codec);
    sws_free_context(&conversion.scale);
    avformat_close_input(&video);
    avformat_close_input(&audio);
    if (output)
        avio_closep(&output->pb);
    avformat_free_context(output);
    return result;
}
