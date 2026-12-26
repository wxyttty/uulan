// VAAPI encode for the Linux host: BGRA (XRGB8888) frames in, H.264 / HEVC Annex-B access units
// out, through FFmpeg's libavcodec VAAPI encoders and libswscale (BGRA -> NV12, scaled).
//
// One encoder is one resolution and codec. The bitrate/fps can be changed at runtime: the
// encoder is reopened on the next picture with an IDR. Size changes recreate the encoder from
// Rust. No B-frames, one picture in flight (low latency).

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

typedef struct VaEnc {
    int hevc;
    int src_w, src_h;   // capture size
    int out_w, out_h;   // encoded size
    int fps, kbps;
    char kind;          // 'h' or 'v' (codec actually open), 'n' = not opened yet
    char *device;
    AVBufferRef *hw_device;
    AVBufferRef *hw_frames;
    AVCodecContext *ctx;
    struct SwsContext *sws;
    AVFrame *sw_frame;
    int pending_rate;
    int pending_fps, pending_kbps;
    char **err;
} VaEnc;

void vaenc_free(VaEnc *e);
typedef void (*VaEncOut)(void *ud, const uint8_t *data, size_t len, int key);

static void set_err(char **err, const char *fmt, ...) {
    if (!err || *err) return;
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    *err = strdup(buf);
}

static const char *av_err(int e) {
    static char b[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(e, b, sizeof(b));
    return b;
}

static void close_codec(VaEnc *e) {
    if (e->ctx) { avcodec_free_context(&e->ctx); }
    if (e->hw_frames) { av_buffer_unref(&e->hw_frames); }
}

static int open_codec(VaEnc *e, int fps, int kbps, char **err) {
    close_codec(e);
    const char *name = e->hevc ? "hevc_vaapi" : "h264_vaapi";
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec) {
        set_err(err, "FFmpeg has no %s encoder", name);
        return -1;
    }
    if (!e->hw_device) {
        int r = av_hwdevice_ctx_create(&e->hw_device, AV_HWDEVICE_TYPE_VAAPI, e->device, NULL, 0);
        if (r < 0) {
            set_err(err, "opening VAAPI device %s failed: %s", e->device, av_err(r));
            return -1;
        }
    }
    AVCodecContext *c = avcodec_alloc_context3(codec);
    if (!c) { set_err(err, "out of memory"); return -1; }
    c->width = e->out_w;
    c->height = e->out_h;
    c->time_base = (AVRational){1, fps > 0 ? fps : 60};
    c->framerate = (AVRational){fps > 0 ? fps : 60, 1};
    long rate = (long)kbps * 1000;
    if (rate < 500000) rate = 500000;
    c->bit_rate = rate;
    c->rc_max_rate = rate;
    c->rc_min_rate = 0;
    // A couple of frames of VBV instead of half a second: lower queueing delay for CBR.
    {
        long fpb = rate / (fps > 0 ? fps : 60);
        if (fpb < 1) fpb = 1;
        c->rc_buffer_size = (int)(fpb * 2);
    }
    c->gop_size = (fps > 0 ? fps : 60) * 2;
    c->max_b_frames = 0;
    c->flags |= AV_CODEC_FLAG_LOW_DELAY;
    c->thread_count = 1;
    c->pix_fmt = AV_PIX_FMT_VAAPI;
    if (!e->hevc) {
        c->profile = AV_PROFILE_H264_HIGH;
    } else {
        c->profile = AV_PROFILE_HEVC_MAIN;
    }
    av_opt_set(c->priv_data, "rc_mode", "CBR", 0);
    av_opt_set_int(c->priv_data, "async_depth", 1, 0);
    av_opt_set_int(c->priv_data, "b_depth", 1, 0);
    av_opt_set_int(c->priv_data, "idr_interval", 0, 0);

    AVBufferRef *frames = av_hwframe_ctx_alloc(e->hw_device);
    if (!frames) { avcodec_free_context(&c); set_err(err, "out of memory"); return -1; }
    AVHWFramesContext *fc = (AVHWFramesContext *)frames->data;
    fc->format = AV_PIX_FMT_VAAPI;
    fc->sw_format = AV_PIX_FMT_NV12;
    fc->width = e->out_w;
    fc->height = e->out_h;
    int r = av_hwframe_ctx_init(frames);
    if (r < 0) {
        av_buffer_unref(&frames);
        avcodec_free_context(&c);
        set_err(err, "VAAPI frame pool %dx%d failed: %s", e->out_w, e->out_h, av_err(r));
        return -1;
    }
    c->hw_frames_ctx = av_buffer_ref(frames);
    r = avcodec_open2(c, codec, NULL);
    if (r < 0) {
        av_buffer_unref(&frames);
        avcodec_free_context(&c);
        set_err(err, "%s failed at %dx%d: %s", name, e->out_w, e->out_h, av_err(r));
        return -1;
    }
    e->ctx = c;
    e->hw_frames = frames;
    e->fps = fps > 0 ? fps : 60;
    e->kbps = kbps;
    e->kind = e->hevc ? 'v' : 'h';
    return 0;
}

VaEnc *vaenc_new(int hevc, const char *device, int src_w, int src_h, int out_w, int out_h, int fps, int kbps, char **err) {
    if (err) *err = NULL;
    if (src_w <= 0 || src_h <= 0 || out_w <= 0 || out_h <= 0) {
        set_err(err, "bad frame size");
        return NULL;
    }
    VaEnc *e = calloc(1, sizeof(*e));
    if (!e) { set_err(err, "out of memory"); return NULL; }
    e->hevc = hevc;
    e->kind = 'n';
    e->src_w = src_w; e->src_h = src_h;
    e->out_w = out_w; e->out_h = out_h;
    e->device = strdup(device ? device : "/dev/dri/renderD128");
    int flags = (src_w == out_w && src_h == out_h) ? SWS_POINT : SWS_FAST_BILINEAR;
    e->sws = sws_getContext(src_w, src_h, AV_PIX_FMT_BGR0, out_w, out_h, AV_PIX_FMT_NV12,
                            flags, NULL, NULL, NULL);
    if (!e->sws) { set_err(err, "sws context"); vaenc_free(e); return NULL; }
    e->sw_frame = av_frame_alloc();
    if (!e->sw_frame) { set_err(err, "out of memory"); vaenc_free(e); return NULL; }
    e->sw_frame->format = AV_PIX_FMT_NV12;
    e->sw_frame->width = out_w;
    e->sw_frame->height = out_h;
    int r = av_frame_get_buffer(e->sw_frame, 32);
    if (r < 0) { set_err(err, "frame buffer: %s", av_err(r)); vaenc_free(e); return NULL; }
    if (open_codec(e, fps, kbps, err) < 0) { vaenc_free(e); return NULL; }
    return e;
}

void vaenc_free(VaEnc *e) {
    if (!e) return;
    close_codec(e);
    if (e->hw_device) av_buffer_unref(&e->hw_device);
    if (e->sws) sws_freeContext(e->sws);
    if (e->sw_frame) av_frame_free(&e->sw_frame);
    free(e->device);
    free(e);
}

void vaenc_set_rate(VaEnc *e, int fps, int kbps) {
    if (!e) return;
    if (fps < 1) fps = 1;
    if (kbps < 500) kbps = 500;
    if (fps == e->fps && kbps == e->kbps && !e->pending_rate) return;
    e->pending_rate = 1;
    e->pending_fps = fps;
    e->pending_kbps = kbps;
}

// Returns 1 if the encoder was reopened (a keyframe follows), 0 if nothing changed, <0 on error.
int vaenc_reconfigure(VaEnc *e, char **err) {
    if (err) *err = NULL;
    if (!e || !e->pending_rate) return 0;
    int fps = e->pending_fps, kbps = e->pending_kbps;
    e->pending_rate = 0;
    if (fps == e->fps && kbps == e->kbps) return 0;
    if (open_codec(e, fps, kbps, err) < 0) return -1;
    return 1;
}

int vaenc_encode(VaEnc *e, const uint8_t *src, size_t src_len, int stride, int force_key, int64_t pts, VaEncOut out, void *ud, char **err) {
    if (err) *err = NULL;
    if (!e || !e->ctx || !src) {
        set_err(err, "missing encoder or frame");
        return -1;
    }
    if (e->src_w <= 0 || e->src_h <= 0 || stride <= 0) {
        set_err(err, "bad frame geometry %dx%d stride %d", e->src_w, e->src_h, stride);
        return -1;
    }
    size_t min_stride = (size_t)e->src_w * 4u;
    if ((size_t)stride < min_stride) {
        set_err(err, "frame stride %d is smaller than width %d x 4", stride, e->src_w);
        return -1;
    }
    if ((size_t)e->src_h > SIZE_MAX / (size_t)stride) {
        set_err(err, "frame size overflow");
        return -1;
    }
    size_t need = (size_t)stride * (size_t)e->src_h;
    if (src_len < need) {
        set_err(err, "frame buffer too small: %zu bytes, need %zu for %dx%d", src_len, need, e->src_w, e->src_h);
        return -1;
    }
    if (e->pending_rate) {
        int r = vaenc_reconfigure(e, err);
        if (r < 0) return -1;
        if (r > 0) force_key = 1;
    }
    const uint8_t *srcs[1] = {src};
    int srcstride[1] = {stride};
    int r = av_frame_make_writable(e->sw_frame);
    if (r < 0) { set_err(err, "frame writable: %s", av_err(r)); return -1; }
    sws_scale(e->sws, srcs, srcstride, 0, e->src_h, e->sw_frame->data, e->sw_frame->linesize);

    AVFrame *hw = av_frame_alloc();
    if (!hw) { set_err(err, "out of memory"); return -1; }
    hw->format = AV_PIX_FMT_VAAPI;
    hw->width = e->out_w;
    hw->height = e->out_h;
    r = av_hwframe_get_buffer(e->hw_frames, hw, 0);
    if (r < 0) { av_frame_free(&hw); set_err(err, "hw frame: %s", av_err(r)); return -1; }
    r = av_hwframe_transfer_data(hw, e->sw_frame, 0);
    if (r < 0) { av_frame_free(&hw); set_err(err, "upload: %s", av_err(r)); return -1; }
    hw->pts = pts;
    if (force_key) hw->pict_type = AV_PICTURE_TYPE_I;
    else hw->pict_type = AV_PICTURE_TYPE_NONE;
    r = avcodec_send_frame(e->ctx, hw);
    av_frame_free(&hw);
    if (r < 0) { set_err(err, "encode: %s", av_err(r)); return -1; }
    for (;;) {
        AVPacket *pkt = av_packet_alloc();
        if (!pkt) { set_err(err, "out of memory"); return -1; }
        r = avcodec_receive_packet(e->ctx, pkt);
        if (r == AVERROR(EAGAIN) || r == AVERROR_EOF) {
            av_packet_free(&pkt);
            break;
        }
        if (r < 0) { av_packet_free(&pkt); set_err(err, "receive: %s", av_err(r)); return -1; }
        int key = (pkt->flags & AV_PKT_FLAG_KEY) != 0;
        if (out) out(ud, pkt->data, (size_t)pkt->size, key);
        av_packet_free(&pkt);
    }
    return 0;
}

// Whether this device can open a VAAPI encoder for the codec (probe).
int vaenc_probe(const char *device, int hevc) {
    char *err = NULL;
    VaEnc *e = vaenc_new(hevc, device, 64, 64, 64, 64, 30, 2000, &err);
    if (!e) { free(err); return 0; }
    vaenc_free(e);
    return 1;
}
