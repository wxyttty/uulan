// Video decoder for the Linux viewer: H.264 / HEVC access units from uulan (complete Annex-B
// access units, 4:2:0) decoded with libavcodec. Prefers VAAPI hardware decoding on the render
// node, downloads the decoded surface (NV12/P010) with av_hwframe_transfer_data and converts to
// BGRA for GtkPicture. Falls back to the software decoder automatically when VAAPI is
// unavailable or rejects the stream (e.g. 4:4:4 profiles). Low delay: one packet in, its picture
// out, no frame-threading lookahead.
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libswscale/swscale.h>
#include <limits.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <unistd.h>

typedef struct AvDec {
    AVCodecContext *ctx;
    AVBufferRef *hw_dev;
    enum AVCodecID codec_id;
    int want_hw;
    int hw_active;
    int decoded;
    AVPacket *pkt;
    AVFrame *frame;
    AVFrame *sw_frame;
    struct SwsContext *sws;
    int sws_w, sws_h, sws_fmt;
    uint8_t *out_buf;
    int out_cap;
} AvDec;

typedef void (*AvDecOut)(void *ud, const uint8_t *bgra, int w, int h, int stride, int64_t pts);
typedef void (*AvDecNv12Out)(void *ud, const uint8_t *y, const uint8_t *uv, int w, int h, int ys, int uvs, int64_t pts);
void avdec_free(AvDec *d);

/// One frame mapped as DRM PRIME for a zero-copy GdkDmabufTexture. Owned by the caller once
/// delivered to the dmabuf callback; `fds` are dup()ed and must be closed by the caller, and
/// `uulan_dmabuf_free()` releases the mapped AVFrame.
typedef struct UulanDmabuf {
    AVFrame *mapped;
    uint32_t fourcc;
    uint64_t modifier;
    int n_planes;
    int fds[4];
    uint32_t strides[4];
    uint32_t offsets[4];
    int width, height;
    int64_t pts;
} UulanDmabuf;
typedef void (*AvDecDmabufOut)(void *ud, UulanDmabuf *f);

static void set_err(char **err, const char *fmt, ...) {
    if (err) {
        char buf[512];
        va_list ap;
        va_start(ap, fmt);
        vsnprintf(buf, sizeof buf, fmt, ap);
        va_end(ap);
        *err = strdup(buf);
    }
}

static enum AVPixelFormat get_hw_format(AVCodecContext *ctx, const enum AVPixelFormat *pix_fmts) {
    (void)ctx;
    for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_VAAPI) return *p;
    }
    return AV_PIX_FMT_NONE;
}

static int open_codec(AvDec *d, int hevc, int use_hw, const char *device, char **err) {
    const AVCodec *codec = avcodec_find_decoder(d->codec_id);
    if (!codec) {
        set_err(err, "this FFmpeg has no %s decoder", hevc ? "HEVC" : "H.264");
        return -1;
    }
    if (d->ctx) avcodec_free_context(&d->ctx);
    d->ctx = avcodec_alloc_context3(codec);
    if (!d->ctx) {
        set_err(err, "out of memory");
        return -1;
    }
    d->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    d->ctx->thread_type = FF_THREAD_SLICE;
    d->ctx->thread_count = use_hw ? 1 : 4;
    if (use_hw) {
        if (!d->hw_dev) {
            int r = av_hwdevice_ctx_create(&d->hw_dev, AV_HWDEVICE_TYPE_VAAPI, device, NULL, 0);
            if (r < 0 && device) r = av_hwdevice_ctx_create(&d->hw_dev, AV_HWDEVICE_TYPE_VAAPI, NULL, NULL, 0);
            if (r < 0) {
                d->hw_dev = NULL;
                avcodec_free_context(&d->ctx);
                return -1;
            }
        }
        d->ctx->hw_device_ctx = av_buffer_ref(d->hw_dev);
        d->ctx->get_format = get_hw_format;
        d->ctx->extra_hw_frames = 2;
    }
    int r = avcodec_open2(d->ctx, codec, NULL);
    if (r < 0) {
        char b[128];
        av_strerror(r, b, sizeof b);
        set_err(err, "open %s decoder (%s): %s", hevc ? "HEVC" : "H.264", use_hw ? "VAAPI" : "software", b);
        avcodec_free_context(&d->ctx);
        if (use_hw) av_buffer_unref(&d->hw_dev);
        return -1;
    }
    d->hw_active = use_hw;
    return 0;
}

static void emit_frame(AvDec *d, AVFrame *f, AvDecOut out, void *ud, char **err) {
    int w = f->width, h = f->height;
    if (w <= 0 || h <= 0 || !f->data[0]) return;
    if (d->sws_w != w || d->sws_h != h || d->sws_fmt != f->format) {
        d->sws = sws_getCachedContext(d->sws, w, h, f->format, w, h, AV_PIX_FMT_BGRA, SWS_BILINEAR, NULL, NULL, NULL);
        if (!d->sws) {
            set_err(err, "sws_getCachedContext failed for %dx%d fmt %d", w, h, f->format);
            return;
        }
        d->sws_w = w; d->sws_h = h; d->sws_fmt = f->format;
    }
    int need = w * h * 4;
    if (d->out_cap < need) {
        uint8_t *p = realloc(d->out_buf, (size_t)need);
        if (!p) { set_err(err, "out of memory"); return; }
        d->out_buf = p;
        d->out_cap = need;
    }
    uint8_t *dst[4] = { d->out_buf, NULL, NULL, NULL };
    int dst_stride[4] = { w * 4, 0, 0, 0 };
    sws_scale(d->sws, (const uint8_t *const *)f->data, f->linesize, 0, h, dst, dst_stride);
    out(ud, d->out_buf, w, h, w * 4, f->pts);
}


/// Raw NV12 (studio range) output for region-update composition. Copies nothing when the
/// decoded frame already is NV12; planar YUV420P is interleaved in-place; other formats go
/// through swscale. Used only by the region compositor (atlas and full-size pictures).
static void emit_frame_nv12(AvDec *d, AVFrame *f, AvDecNv12Out out, void *ud, char **err) {
    int w = f->width, h = f->height;
    if (w <= 0 || h <= 0 || !f->data[0]) return;
    if (f->format == AV_PIX_FMT_NV12 && f->data[1]) {
        out(ud, f->data[0], f->data[1], w, h, f->linesize[0], f->linesize[1], f->pts);
        return;
    }
    if ((f->format == AV_PIX_FMT_YUV420P || f->format == AV_PIX_FMT_YUVJ420P) && f->data[1] && f->data[2]) {
        int need = w * h * 3 / 2;
        if (d->out_cap < need) {
            uint8_t *p = realloc(d->out_buf, (size_t)need);
            if (!p) { set_err(err, "out of memory"); return; }
            d->out_buf = p;
            d->out_cap = need;
        }
        uint8_t *y = d->out_buf, *uv = d->out_buf + (size_t)w * h;
        for (int r = 0; r < h; r++) memcpy(y + (size_t)r * w, f->data[0] + (size_t)r * f->linesize[0], (size_t)w);
        for (int r = 0; r < h / 2; r++) {
            const uint8_t *u = f->data[1] + (size_t)r * f->linesize[1];
            const uint8_t *v = f->data[2] + (size_t)r * f->linesize[2];
            uint8_t *dst = uv + (size_t)r * w;
            for (int x = 0; x < w / 2; x++) { dst[x * 2] = u[x]; dst[x * 2 + 1] = v[x]; }
        }
        out(ud, y, uv, w, h, w, w, f->pts);
        return;
    }
    if (d->sws_w != w || d->sws_h != h || d->sws_fmt != f->format) {
        d->sws = sws_getCachedContext(d->sws, w, h, f->format, w, h, AV_PIX_FMT_NV12, SWS_BILINEAR, NULL, NULL, NULL);
        if (!d->sws) {
            set_err(err, "sws_getCachedContext failed for %dx%d fmt %d", w, h, f->format);
            return;
        }
        d->sws_w = w; d->sws_h = h; d->sws_fmt = f->format;
    }
    int need = w * h * 3 / 2;
    if (d->out_cap < need) {
        uint8_t *p = realloc(d->out_buf, (size_t)need);
        if (!p) { set_err(err, "out of memory"); return; }
        d->out_buf = p;
        d->out_cap = need;
    }
    uint8_t *y = d->out_buf, *uv = d->out_buf + (size_t)w * h;
    uint8_t *dst[4] = { y, uv, NULL, NULL };
    int dst_stride[4] = { w, w, 0, 0 };
    sws_scale(d->sws, (const uint8_t *const *)f->data, f->linesize, 0, h, dst, dst_stride);
    out(ud, y, uv, w, h, w, w, f->pts);
}

static int emit_dmabuf(AvDec *d, AVFrame *hw, int64_t pts, AvDecDmabufOut out, void *ud) {
    (void)d;
    AVFrame *mapped = av_frame_alloc();
    if (!mapped) return 0;
    mapped->format = AV_PIX_FMT_DRM_PRIME;
    int r = av_hwframe_map(mapped, hw, AV_HWFRAME_MAP_READ);
    if (r < 0 || mapped->format != AV_PIX_FMT_DRM_PRIME || !mapped->data[0]) {
        av_frame_free(&mapped);
        return 0;
    }
    AVDRMFrameDescriptor *desc = (AVDRMFrameDescriptor *)mapped->data[0];
    if (desc->nb_layers < 1) {
        av_frame_free(&mapped);
        return 0;
    }
    // FFmpeg's VAAPI -> DRM mapping splits NV12 into an R8 (Y) layer and a GR88 (UV) layer;
    // combine them back into one NV12 layer with two planes for GDK (which expects NV12).
    const uint32_t FMT_R8 = 0x20203852u, FMT_GR88 = 0x38385247u, FMT_NV12 = 0x3231564eu;
    uint32_t fourcc;
    int np;
    struct {
        int obj;
        uint32_t offset;
        uint32_t pitch;
    } planes[4];
    AVDRMLayerDescriptor *L0 = &desc->layers[0];
    if (desc->nb_layers >= 2 && L0->nb_planes == 1 && desc->layers[1].nb_planes == 1 &&
        L0->format == FMT_R8 && desc->layers[1].format == FMT_GR88) {
        fourcc = FMT_NV12;
        np = 2;
        planes[0].obj = L0->planes[0].object_index;
        planes[0].offset = L0->planes[0].offset;
        planes[0].pitch = L0->planes[0].pitch;
        planes[1].obj = desc->layers[1].planes[0].object_index;
        planes[1].offset = desc->layers[1].planes[0].offset;
        planes[1].pitch = desc->layers[1].planes[0].pitch;
    } else {
        fourcc = L0->format;
        np = L0->nb_planes;
        if (np < 1 || np > 4) {
            av_frame_free(&mapped);
            return 0;
        }
        for (int i = 0; i < np; i++) {
            planes[i].obj = L0->planes[i].object_index;
            planes[i].offset = L0->planes[i].offset;
            planes[i].pitch = L0->planes[i].pitch;
        }
    }
    if (planes[0].obj < 0 || planes[0].obj >= desc->nb_objects) {
        av_frame_free(&mapped);
        return 0;
    }
    uint64_t modifier = desc->objects[planes[0].obj].format_modifier;
    UulanDmabuf *f = calloc(1, sizeof *f);
    if (!f) {
        av_frame_free(&mapped);
        return 0;
    }
    for (int i = 0; i < 4; i++) f->fds[i] = -1;
    f->mapped = mapped;
    f->fourcc = fourcc;
    f->modifier = modifier;
    f->n_planes = np;
    f->width = hw->width;
    f->height = hw->height;
    f->pts = pts;
    int duped = 0;
    for (int i = 0; i < np; i++) {
        int oi = planes[i].obj;
        if (oi < 0 || oi >= desc->nb_objects) goto fail;
        if (desc->objects[oi].format_modifier != modifier) goto fail;
        int fd = dup(desc->objects[oi].fd);
        if (fd < 0) goto fail;
        f->fds[i] = fd;
        f->strides[i] = planes[i].pitch;
        f->offsets[i] = planes[i].offset;
        duped++;
    }
    out(ud, f);
    return 1;
fail:
    for (int j = 0; j < duped; j++) close(f->fds[j]);
    av_frame_free(&f->mapped);
    free(f);
    return 0;
}

int uulan_dmabuf_read(UulanDmabuf *f, uint32_t *fourcc, uint64_t *modifier, int *n_planes,
                      int *fds, uint32_t *strides, uint32_t *offsets, int *width, int *height,
                      int64_t *pts) {
    if (!f) return -1;
    *fourcc = f->fourcc;
    *modifier = f->modifier;
    *n_planes = f->n_planes;
    for (int i = 0; i < 4; i++) {
        fds[i] = f->fds[i];
        strides[i] = f->strides[i];
        offsets[i] = f->offsets[i];
    }
    *width = f->width;
    *height = f->height;
    *pts = f->pts;
    return 0;
}

void uulan_dmabuf_free(UulanDmabuf *f) {
    if (!f) return;
    if (f->mapped) av_frame_free(&f->mapped);
    free(f);
}

static int drain(AvDec *d, int want_dmabuf, AvDecDmabufOut dout, AvDecOut out, AvDecNv12Out nout, void *ud, char **err) {
    for (;;) {
        int r = avcodec_receive_frame(d->ctx, d->frame);
        if (r == AVERROR(EAGAIN) || r == AVERROR_EOF) return 0;
        if (r < 0) {
            char b[128];
            av_strerror(r, b, sizeof b);
            set_err(err, "receive frame: %s", b);
            return -1;
        }
        d->decoded++;
        if (d->frame->format == AV_PIX_FMT_VAAPI && want_dmabuf && dout) {
            if (emit_dmabuf(d, d->frame, d->frame->pts, dout, ud) == 1) {
                av_frame_unref(d->frame);
                continue;
            }
        }
        if (d->frame->format == AV_PIX_FMT_VAAPI) {
            av_frame_unref(d->sw_frame);
            int t = av_hwframe_transfer_data(d->sw_frame, d->frame, 0);
            if (t < 0) {
                char b[128];
                av_strerror(t, b, sizeof b);
                set_err(err, "VAAPI download: %s", b);
                return -2;
            }
            d->sw_frame->pts = d->frame->pts;
            if (nout) emit_frame_nv12(d, d->sw_frame, nout, ud, err);
            else emit_frame(d, d->sw_frame, out, ud, err);
        } else {
            if (nout) emit_frame_nv12(d, d->frame, nout, ud, err);
            else emit_frame(d, d->frame, out, ud, err);
        }
        av_frame_unref(d->frame);
        if (err && *err) return -1;
    }
}

AvDec *avdec_new(int hevc, char **err) {
    av_log_set_level(AV_LOG_ERROR);
    AvDec *d = calloc(1, sizeof *d);
    if (!d) { set_err(err, "out of memory"); return NULL; }
    d->codec_id = hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264;
    d->pkt = av_packet_alloc();
    d->frame = av_frame_alloc();
    d->sw_frame = av_frame_alloc();
    if (!d->pkt || !d->frame || !d->sw_frame) {
        set_err(err, "out of memory");
        avdec_free(d);
        return NULL;
    }
    // Try every DRM render node for VAAPI; unsupported devices/profiles transparently use
    // libavcodec's CPU decoder. (Hybrid systems may put Intel at renderD129.)
    DIR *dir = opendir("/dev/dri");
    if (dir) {
        char paths[16][300];
        int n = 0;
        struct dirent *ent;
        while ((ent = readdir(dir)) != NULL && n < 16) {
            if (strncmp(ent->d_name, "renderD", 7) == 0) {
                snprintf(paths[n], sizeof paths[n], "/dev/dri/%s", ent->d_name);
                n++;
            }
        }
        closedir(dir);
        // Stable order.
        for (int i = 0; i < n; i++) {
            for (int j = i + 1; j < n; j++) {
                if (strcmp(paths[j], paths[i]) < 0) {
                    char tmp[300];
                    strcpy(tmp, paths[i]);
                    strcpy(paths[i], paths[j]);
                    strcpy(paths[j], tmp);
                }
            }
        }
        for (int i = 0; i < n; i++) {
            if (open_codec(d, hevc, 1, paths[i], NULL) == 0) break;
            av_buffer_unref(&d->hw_dev);
        }
    }
    if (!d->ctx) {
        if (open_codec(d, hevc, 0, NULL, err) < 0) {
            avdec_free(d);
            return NULL;
        }
    }
    return d;
}

int avdec_is_hw(AvDec *d) {
    return d ? d->hw_active : 0;
}

void avdec_free(AvDec *d) {
    if (!d) return;
    if (d->sws) sws_freeContext(d->sws);
    if (d->ctx) avcodec_free_context(&d->ctx);
    if (d->hw_dev) av_buffer_unref(&d->hw_dev);
    if (d->pkt) av_packet_free(&d->pkt);
    if (d->frame) av_frame_free(&d->frame);
    if (d->sw_frame) av_frame_free(&d->sw_frame);
    free(d->out_buf);
    free(d);
}

void avdec_flush(AvDec *d) {
    if (d && d->ctx) avcodec_flush_buffers(d->ctx);
}

static int feed_once(AvDec *d, int want_dmabuf, AvDecDmabufOut dout, AvDecOut out, AvDecNv12Out nout, void *ud, char **err) {
    int r = avcodec_send_packet(d->ctx, d->pkt);
    if (r == AVERROR(EAGAIN)) {
        if (drain(d, want_dmabuf, dout, out, nout, ud, err) < 0) return -1;
        r = avcodec_send_packet(d->ctx, d->pkt);
    }
    if (r < 0 && r != AVERROR_EOF) {
        char b[128];
        av_strerror(r, b, sizeof b);
        set_err(err, "decode: %s", b);
        return -1;
    }
    int dr = drain(d, want_dmabuf, dout, out, nout, ud, err);
    if (dr == -2) {
        set_err(err, "VAAPI download failed");
        return -1;
    }
    return dr;
}

int avdec_feed(AvDec *d, const uint8_t *pkt, int len, int64_t pts, int want_dmabuf, AvDecDmabufOut dout, AvDecOut out, void *ud, char **err) {
    if (!d || !d->ctx) return -1;
    av_packet_unref(d->pkt);
    int r = av_new_packet(d->pkt, len);
    if (r < 0) {
        char b[128]; av_strerror(r, b, sizeof b);
        set_err(err, "alloc packet: %s", b);
        return -1;
    }
    memcpy(d->pkt->data, pkt, (size_t)len);
    d->pkt->pts = pts;
    d->pkt->dts = pts;
    if (feed_once(d, want_dmabuf, dout, out, NULL, ud, err) == 0) return 0;
    // A VAAPI decoder can reject a stream mid-session (4:4:4 profile, unsupported level, size
    // change). Rebuild as the software decoder and replay this access unit; the host sends an IDR
    // on every resize, so the replay is decodable.
    if (d->hw_active) {
        if (err && *err) { free(*err); *err = NULL; }
        int had = d->decoded;
        int hevc = d->codec_id == AV_CODEC_ID_HEVC;
        if (open_codec(d, hevc, 0, NULL, err) < 0) return -1;
        if (had == 0) {
            // Still at startup: replaying the initial keyframe is safe.
            if (feed_once(d, want_dmabuf, dout, out, NULL, ud, err) == 0) return 0;
        }
        set_err(err, "VAAPI decode failed; continued with software decode");
        return -3;
    }
    return -1;
}

int avdec_feed_nv12(AvDec *d, const uint8_t *pkt, int len, int64_t pts, AvDecNv12Out nout, void *ud, char **err) {
    if (!d || !d->ctx) return -1;
    av_packet_unref(d->pkt);
    int r = av_new_packet(d->pkt, len);
    if (r < 0) {
        char b[128]; av_strerror(r, b, sizeof b);
        set_err(err, "alloc packet: %s", b);
        return -1;
    }
    memcpy(d->pkt->data, pkt, (size_t)len);
    d->pkt->pts = pts;
    d->pkt->dts = pts;
    if (feed_once(d, 0, NULL, NULL, nout, ud, err) == 0) return 0;
    if (d->hw_active) {
        if (err && *err) { free(*err); *err = NULL; }
        int had = d->decoded;
        int hevc = d->codec_id == AV_CODEC_ID_HEVC;
        if (open_codec(d, hevc, 0, NULL, err) < 0) return -1;
        if (had == 0) {
            if (feed_once(d, 0, NULL, NULL, nout, ud, err) == 0) return 0;
        }
        set_err(err, "VAAPI decode failed; continued with software decode");
        return -3;
    }
    return -1;
}

/* NV12 (or packed 4:4:4 atlas layout) -> BGRA via libswscale. Contexts are reused from a
   process-wide pool: region conversions run on scoped worker threads, and keeping the
   swscale contexts in the pool avoids both per-frame allocations and leaked thread-locals.
   Each acquired context is used by one thread at a time; sws_scale is safe on distinct
   contexts concurrently. */
#define CONV_CACHE 8
struct ConvSlot {
    int w, h, packed, busy;
    struct SwsContext *ctx;
    unsigned long used;
};
static pthread_mutex_t g_conv_mu = PTHREAD_MUTEX_INITIALIZER;
static struct ConvSlot g_conv[CONV_CACHE];
static unsigned long g_conv_clock;

static struct SwsContext *conv_create(int w, int h, int packed) {
    enum AVPixelFormat sf = packed ? AV_PIX_FMT_YUV444P : AV_PIX_FMT_NV12;
    struct SwsContext *ctx = sws_getContext(w, h, sf, w, h, AV_PIX_FMT_BGRA,
                                            SWS_POINT, NULL, NULL, NULL);
    if (!ctx) return NULL;
    sws_setColorspaceDetails(ctx,
                             sws_getCoefficients(SWS_CS_ITU709), 0,
                             sws_getCoefficients(SWS_CS_ITU709), 1,
                             0, 1 << 16, 1 << 16);
    return ctx;
}

static struct SwsContext *conv_acquire(int w, int h, int packed, int *slot_out) {
    struct SwsContext *old = NULL;
    int idx = -1;
    *slot_out = -1;
    pthread_mutex_lock(&g_conv_mu);
    for (int i = 0; i < CONV_CACHE; i++) {
        if (g_conv[i].ctx && !g_conv[i].busy && g_conv[i].w == w && g_conv[i].h == h &&
            g_conv[i].packed == packed) {
            g_conv[i].busy = 1;
            g_conv[i].used = ++g_conv_clock;
            struct SwsContext *ctx = g_conv[i].ctx;
            pthread_mutex_unlock(&g_conv_mu);
            *slot_out = i;
            return ctx;
        }
    }
    for (int i = 0; i < CONV_CACHE; i++) {
        if (!g_conv[i].ctx && !g_conv[i].busy) {
            idx = i;
            break;
        }
    }
    if (idx < 0) {
        unsigned long oldest = ~0UL;
        for (int i = 0; i < CONV_CACHE; i++) {
            if (g_conv[i].ctx && !g_conv[i].busy && g_conv[i].used < oldest) {
                oldest = g_conv[i].used;
                idx = i;
            }
        }
        if (idx >= 0) {
            old = g_conv[idx].ctx;
            g_conv[idx].ctx = NULL;
        }
    }
    if (idx >= 0) {
        g_conv[idx].busy = 1;
        g_conv[idx].w = w;
        g_conv[idx].h = h;
        g_conv[idx].packed = packed;
        g_conv[idx].used = ++g_conv_clock;
    }
    pthread_mutex_unlock(&g_conv_mu);
    if (old) sws_freeContext(old);
    struct SwsContext *ctx = conv_create(w, h, packed);
    if (!ctx) {
        if (idx >= 0) {
            pthread_mutex_lock(&g_conv_mu);
            g_conv[idx].busy = 0;
            g_conv[idx].ctx = NULL;
            pthread_mutex_unlock(&g_conv_mu);
        }
        return NULL;
    }
    if (idx < 0) return ctx; /* pool exhausted: ephemeral context, freed on release */
    pthread_mutex_lock(&g_conv_mu);
    g_conv[idx].ctx = ctx;
    pthread_mutex_unlock(&g_conv_mu);
    *slot_out = idx;
    return ctx;
}

static void conv_release(struct SwsContext *ctx, int slot) {
    if (!ctx) return;
    if (slot < 0) {
        sws_freeContext(ctx);
        return;
    }
    pthread_mutex_lock(&g_conv_mu);
    g_conv[slot].ctx = ctx;
    g_conv[slot].busy = 0;
    pthread_mutex_unlock(&g_conv_mu);
}

int uulan_nv12_to_bgra(const uint8_t *y, int ys, const uint8_t *uv, int uvs,
                       int w, int h, int packed, uint8_t *dst, int dst_stride) {
    if (!y || !uv || !dst || w <= 0 || h <= 0 || w > INT_MAX / 4 || dst_stride < w * 4) return -1;
    if ((h & 1) || ys < w || uvs < w) return -1;
    int room = packed ? h / 2 : h;
    if (room <= 0) return -1;
    int slot = -1;
    struct SwsContext *ctx = conv_acquire(w, room, packed, &slot);
    if (!ctx) return -2;
    const uint8_t *src[4] = { y, uv, NULL, NULL };
    int slines[4] = { ys, uvs, 0, 0 };
    if (packed) {
        src[2] = y + (size_t)room * (size_t)ys;
        slines[2] = ys;
    }
    uint8_t *dstp[4] = { dst, NULL, NULL, NULL };
    int dlines[4] = { dst_stride, 0, 0, 0 };
    int r = sws_scale(ctx, src, slines, 0, room, dstp, dlines);
    conv_release(ctx, slot);
    return r == room ? 0 : -3;
}
