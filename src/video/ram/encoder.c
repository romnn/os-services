// The hardware encoders of Windows and macOS through FFmpeg, for encoder.rs:
// NV12 frames in, H.264 or H.265 packets out. Windows supplies D3D11 textures or
// rows in memory, macOS a CMSampleBuffer. Each vendor's encoder gets the
// options that keep it low-latency. The bitrate changes in place, and the
// next frame can be forced to an IDR. The encoders schedule no IDR.

#ifdef __APPLE__
#include <CoreMedia/CoreMedia.h>
#endif
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#ifdef _WIN32
#include <libavutil/hwcontext_d3d11va.h>
#endif
#include <libavutil/opt.h>
#include <libavutil/time.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../bit_rate.h"

typedef void (*ipkvm_packet_fn)(void *context, const uint8_t *data, int size, int64_t pts);

typedef struct ipkvm_encoder {
  AVCodecContext *codec;
  // The caller's frame. One in memory has the layout that open returns.
  AVFrame *frame;
  AVPacket *packet;
  int qsv;
  int videotoolbox_fast;
  // AMF: encode waits for the packet of each frame (see ipkvm_encoder_encode).
  int amf;
  int force_idr;
} ipkvm_encoder;

static int named(const char *name, const char *part) {
  return strstr(name, part) != NULL;
}

static int set(void *options, const char *key, const char *value) {
  int ret = av_opt_set(options, key, value, 0);
  if (ret < 0)
    fprintf(stderr, "encoder option %s=%s refused: %s\n", key, value, av_err2str(ret));
  return ret;
}

// The options of each vendor's encoder: rate control that follows the
// content, no frame held back for lookahead or pipelining, and an IDR for a
// frame of picture type I. NVENC first encodes a frame at a quarter of its
// size, which tells it how many bits the frame needs; without that, its small
// buffer hardly limits a burst. low_power is for Quick Sync (see
// ipkvm_encoder_open).
static int set_vendor_options(AVCodecContext *c, const char *name, int low_power,
                              int videotoolbox_fast) {
  void *options = c->priv_data;
  if (named(name, "nvenc"))
    return set(options, "delay", "0") < 0 || set(options, "zerolatency", "1") < 0 ||
                   set(options, "preset", "p1") < 0 || set(options, "tune", "ull") < 0 ||
                   set(options, "rc", "vbr") < 0 || set(options, "multipass", "qres") < 0 ||
                   set(options, "forced-idr", "1") < 0
               ? -1
               : 0;
  if (named(name, "amf"))
    return set(options, "usage", "ultralowlatency") < 0 || set(options, "rc", "vbr_latency") < 0 ||
                   set(options, "forced_idr", "1") < 0
               ? -1
               : 0;
  if (named(name, "qsv")) {
    c->strict_std_compliance = FF_COMPLIANCE_UNOFFICIAL;
    return set(options, "async_depth", "1") < 0 || set(options, "preset", "veryfast") < 0 ||
                   set(options, "low_power", low_power ? "1" : "0") < 0 ||
                   set(options, "forced_idr", "1") < 0
               ? -1
               : 0;
  }
  // VideoToolbox refers to the picture before alone, but in H.265 names four where the
  // picture number starts again, every 2048 pictures, and a decoder has only the one.
  if (named(name, "videotoolbox"))
    return set(options, "realtime", "1") < 0 || set(options, "prio_speed", "1") < 0 ||
                   set(options, "allow_sw", "0") < 0 ||
                   (c->codec_id == AV_CODEC_ID_HEVC && set(options, "max_ref_frames", "1") < 0) ||
                   (videotoolbox_fast && set(options, "low_latency_rate_control", "0") < 0)
               ? -1
               : 0;
  return 0;
}

// The encoders of FFmpeg's port in vendor/vcpkg apply a new bitrate to the
// running session. The buffer follows it on NVENC, AMF's H.264 encoder and
// VideoToolbox with data rate limits.
void ipkvm_encoder_set_bitrate(ipkvm_encoder *e, int kbps) {
  AVCodecContext *c = e->codec;
  if (e->videotoolbox_fast || e->amf || named(c->codec->name, "nvenc"))
    set_bit_rate(c, kbps, c->framerate.num);
  else
    c->bit_rate = (int64_t)kbps * 1000;
  // VideoToolbox drops every second picture of a busy screen in H.265 when it
  // has to keep to a small one at a low bitrate.
  if ((e->amf || e->videotoolbox_fast) && c->codec_id == AV_CODEC_ID_HEVC)
    c->rc_buffer_size = 0;
  // Quick Sync takes a maximum just above the target as variable rate.
  if (e->qsv) {
    c->rc_max_rate = c->bit_rate;
    c->bit_rate--;
  }
}

#ifdef _WIN32
AVFrame *ipkvm_texture(AVBufferRef *pool, ID3D11Texture2D **texture) {
  AVFrame *frame = av_frame_alloc();
  if (!frame || av_hwframe_get_buffer(pool, frame, 0) < 0) {
    av_frame_free(&frame);
    return NULL;
  }
  if (texture)
    *texture = (ID3D11Texture2D *)frame->data[0];
  return frame;
}

// Capture and transfers share the device and its context lock.
// The pool hands out individual textures so a frame held by the encoder or
// kept for a repeat cannot be overwritten by the next conversion.
static int open_textures(ipkvm_encoder *e, UINT bind_flags) {
  AVDictionary *options = NULL;
  av_dict_set(&options, "vendor_id", e->amf ? "0x1002" : "0x10de", 0);
  AVBufferRef *hw_device = NULL;
  int ret = av_hwdevice_ctx_create(&hw_device, AV_HWDEVICE_TYPE_D3D11VA, NULL, options, 0);
  av_dict_free(&options);
  if (ret < 0)
    return ret;
  AVBufferRef *frames = av_hwframe_ctx_alloc(hw_device);
  av_buffer_unref(&hw_device);
  if (!frames)
    return AVERROR(ENOMEM);
  AVHWFramesContext *context = (AVHWFramesContext *)frames->data;
  context->format = AV_PIX_FMT_D3D11;
  context->sw_format = AV_PIX_FMT_NV12;
  context->width = e->codec->width;
  context->height = e->codec->height;
  AVD3D11VAFramesContext *d3d = context->hwctx;
  d3d->BindFlags = bind_flags;
  if ((ret = av_hwframe_ctx_init(frames)) < 0) {
    av_buffer_unref(&frames);
    return ret;
  }
  // A dynamic pool creates its first texture only when asked. Find out now
  // whether the driver accepts the binding, before choosing the codec input.
  AVFrame *probe = ipkvm_texture(frames, NULL);
  if (!probe) {
    av_buffer_unref(&frames);
    return AVERROR(ENOMEM);
  }
  av_frame_free(&probe);
  e->codec->hw_frames_ctx = frames;
  e->codec->pix_fmt = AV_PIX_FMT_D3D11;
  return 0;
}

static AVD3D11VADeviceContext *pool_device(AVBufferRef *pool) {
  AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
  return frames->device_ctx->hwctx;
}

AVBufferRef *ipkvm_encoder_pool(ipkvm_encoder *e, ID3D11Device **device) {
  AVBufferRef *frames = e->codec->hw_frames_ctx;
  if (!frames)
    return NULL;
  AVHWFramesContext *context = (AVHWFramesContext *)frames->data;
  AVD3D11VAFramesContext *d3d = context->hwctx;
  if (!(d3d->BindFlags & D3D11_BIND_RENDER_TARGET))
    return NULL;
  *device = pool_device(frames)->device;
  return av_buffer_ref(frames);
}

void ipkvm_lock_device(AVBufferRef *pool) {
  AVD3D11VADeviceContext *device = pool_device(pool);
  device->lock(device->lock_ctx);
}

void ipkvm_unlock_device(AVBufferRef *pool) {
  AVD3D11VADeviceContext *device = pool_device(pool);
  device->unlock(device->lock_ctx);
}

static void borrowed_pixels(void *opaque, uint8_t *pixels) {
  (void)opaque;
  (void)pixels;
}

// The snapshot borrows packed NV12 rows for the duration of the transfer.
int ipkvm_read_texture(const AVFrame *frame, uint8_t *pixels, size_t size) {
  int stride = frame->width, height = frame->height;
  if (size != (size_t)stride * height * 3 / 2)
    return AVERROR(EINVAL);
  AVFrame *out = av_frame_alloc();
  if (!out)
    return AVERROR(ENOMEM);
  out->format = AV_PIX_FMT_NV12;
  out->width = stride;
  out->height = height;
  out->data[0] = pixels;
  out->data[1] = pixels + stride * height;
  out->linesize[0] = out->linesize[1] = stride;
  // FFmpeg allocates a different destination unless it sees a buffer.
  out->buf[0] = av_buffer_create(pixels, size, borrowed_pixels, NULL, 0);
  int ret = out->buf[0] ? av_hwframe_transfer_data(out, frame, 0) : AVERROR(ENOMEM);
  av_frame_free(&out);
  return ret;
}
#endif

#ifdef __APPLE__
static void release_sample(void *sample, uint8_t *pixels) {
  (void)pixels;
  CFRelease(sample);
}

// VideoToolbox reads the pixels of the CMSampleBuffer `picture` where they are.
// The capture writes there again once nobody holds the sample buffer, so FFmpeg
// does until the encoder is done.
static int set_picture(AVFrame *frame, const void *picture) {
  CMSampleBufferRef sample = (CMSampleBufferRef)CFRetain(picture);
  frame->data[3] = (uint8_t *)CMSampleBufferGetImageBuffer(sample);
  frame->buf[0] = av_buffer_create(frame->data[3], 1, release_sample, sample, 0);
  if (frame->buf[0])
    return 0;
  CFRelease(sample);
  return AVERROR(ENOMEM);
}
#else
// The NV12 at `picture` has the layout of the frame.
static int set_picture(AVFrame *frame, const void *picture) {
  frame->data[0] = (uint8_t *)picture;
  frame->data[1] = frame->data[0] + frame->linesize[0] * frame->height;
  return 0;
}
#endif

void ipkvm_encoder_close(ipkvm_encoder *e) {
  if (!e)
    return;
  av_packet_free(&e->packet);
  av_frame_free(&e->frame);
  avcodec_free_context(&e->codec);
  av_free(e);
}

static ipkvm_encoder *open_encoder(const char *name, int width, int height, int fps, int kbps,
                                   int preferred, int videotoolbox_fast) {
  const AVCodec *codec = avcodec_find_encoder_by_name(name);
  ipkvm_encoder *e = av_mallocz(sizeof *e);
  if (!codec || !e || width % 2 || height % 2)
    goto fail;
  if (!(e->codec = avcodec_alloc_context3(codec)))
    goto fail;
  AVCodecContext *c = e->codec;
  e->qsv = named(name, "qsv");
  e->amf = named(name, "amf");
  e->videotoolbox_fast = videotoolbox_fast;
  c->width = width;
  c->height = height;
  c->pix_fmt = AV_PIX_FMT_NV12;
  c->sw_pix_fmt = AV_PIX_FMT_NV12;
#ifdef _WIN32
  if (preferred && (named(name, "nvenc") || e->amf)) {
    if (open_textures(e, D3D11_BIND_RENDER_TARGET) < 0)
      goto fail;
  } else if (named(name, "nvenc") && open_textures(e, 0) < 0) {
    goto fail;
  }
#endif
  c->max_b_frames = 0;
  // Quick Sync counts its IDR interval in 16 bits.
  c->gop_size = e->qsv ? UINT16_MAX : INT_MAX;
  c->keyint_min = INT_MAX;
  c->time_base = av_make_q(1, 1000);
  c->framerate = av_make_q(fps, 1);
  ipkvm_encoder_set_bitrate(e, kbps);
  c->flags |= AV_CODEC_FLAG_LOW_DELAY;
  c->slices = 1;
  c->thread_type = FF_THREAD_SLICE;
  c->thread_count = 1;
  // BT.601 limited range, as the captures convert.
  c->color_range = AVCOL_RANGE_MPEG;
  c->colorspace = AVCOL_SPC_SMPTE170M;
#ifdef __APPLE__
  // ScreenCaptureKit applies that matrix to sRGB, which shares its primaries
  // with BT.709.
  c->color_primaries = AVCOL_PRI_BT709;
  c->color_trc = AVCOL_TRC_IEC61966_2_1;
  c->pix_fmt = AV_PIX_FMT_VIDEOTOOLBOX;
#else
  c->color_primaries = AVCOL_PRI_SMPTE170M;
  c->color_trc = AVCOL_TRC_SMPTE170M;
#endif
  c->profile = named(name, "h264") ? AV_PROFILE_H264_HIGH : AV_PROFILE_HEVC_MAIN;
  if (set_vendor_options(c, name, preferred, videotoolbox_fast) < 0)
    goto fail;
  int ret = avcodec_open2(c, codec, NULL);
  if (ret < 0) {
    fprintf(stderr, "%s did not open: %s\n", name, av_err2str(ret));
    goto fail;
  }
  if (!(e->frame = av_frame_alloc()) || !(e->packet = av_packet_alloc()))
    goto fail;
  e->frame->width = width;
  e->frame->height = height;
#ifdef __APPLE__
  e->frame->format = AV_PIX_FMT_VIDEOTOOLBOX;
#else
  e->frame->format = AV_PIX_FMT_NV12;
  if (c->hw_frames_ctx)
    e->frame->linesize[0] = e->frame->linesize[1] = width;
  else if (av_frame_get_buffer(e->frame, 0) < 0)
    goto fail;
#endif
  return e;
fail:
  ipkvm_encoder_close(e);
  return NULL;
}

// Opens the encoder `name` for width x height NV12 frames and writes the NV12
// layout of a frame in memory. Returns NULL when the encoder does not open.
//
// Quick Sync has two encoders. The one it calls low power is all fixed
// function; the other one also runs on the shader units and waits there for a
// game: on an N100 with a game that fills the GPU, a 1080p frame takes 27 ms
// in H.264 and 45 ms in H.265, against 13.5 ms and 6.7 ms. Older GPUs lack
// the first one for some codecs.
ipkvm_encoder *ipkvm_encoder_open(const char *name, int width, int height, int fps, int kbps,
                                  int videotoolbox_fast, int *y_stride, int *uv_offset,
                                  int *uv_stride) {
  av_log_set_level(AV_LOG_ERROR);
  ipkvm_encoder *e = open_encoder(name, width, height, fps, kbps, 1, videotoolbox_fast);
  // Without render targets NVENC can still upload to plain textures and
  // AMF accepts NV12 in memory.
  if (!e && (named(name, "qsv") || named(name, "nvenc") || named(name, "amf")))
    e = open_encoder(name, width, height, fps, kbps, 0, videotoolbox_fast);
  if (!e)
    return NULL;
  *y_stride = e->frame->linesize[0];
  *uv_stride = e->frame->linesize[1];
  *uv_offset = e->frame->linesize[0] * height;
  return e;
}

// Encodes one frame and hands each packet the encoder has ready to
// `packet`; on AMF, up to and including the packet of this frame. Returns 0
// or a negative AVERROR.
int ipkvm_encoder_encode(ipkvm_encoder *e, const void *picture, const AVFrame *texture,
                         int64_t pts, ipkvm_packet_fn packet, void *context) {
  AVFrame *frame = e->frame;
  int ret;
  if (texture) {
    // A repeat has its own timestamp and picture type.
    frame = av_frame_clone(texture);
    if (!frame)
      return AVERROR(ENOMEM);
  } else {
    if ((ret = set_picture(frame, picture)) < 0)
      return ret;
#ifdef _WIN32
    // A picture in memory needs an upload to the encoder device.
    if (e->codec->hw_frames_ctx) {
      frame = ipkvm_texture(e->codec->hw_frames_ctx, NULL);
      if (!frame)
        return AVERROR(ENOMEM);
      if ((ret = av_hwframe_transfer_data(frame, e->frame, 0)) < 0) {
        av_frame_free(&frame);
        return ret;
      }
    }
#endif
  }
  frame->pict_type = e->force_idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
  frame->pts = pts;
  e->force_idr = 0;
  ret = avcodec_send_frame(e->codec, frame);
  // The codec holds its own reference until it finishes with the picture.
  if (frame != e->frame)
    av_frame_free(&frame);
  else if (frame->format == AV_PIX_FMT_VIDEOTOOLBOX)
    av_buffer_unref(&frame->buf[0]);
  if (ret < 0)
    return ret;
  // On AMF, the frame's packet is waited for, for up to a second. AMF has
  // the packet only some time after the frame, and FFmpeg asks it again only
  // when called again; a frame that left with a later one would add a frame
  // of latency for as long as the encoder runs. FFmpeg's query waits up to
  // 1 ms in a driver that supports AMF_VIDEO_ENCODER_QUERY_TIMEOUT; after a
  // query that returned at once, the loop sleeps 1 ms instead. The other
  // encoders hand out each packet at once, and VideoToolbox drops frames
  // under load, which a wait would stall on.
  int64_t deadline = av_gettime_relative() + 1000000;
  int done = !e->amf;
  for (;;) {
    int64_t asked = av_gettime_relative();
    ret = avcodec_receive_packet(e->codec, e->packet);
    if (ret == AVERROR(EAGAIN)) {
      int64_t now = av_gettime_relative();
      if (done || now >= deadline)
        return 0;
      if (now - asked < 500)
        av_usleep(1000);
      continue;
    }
    if (ret < 0)
      return ret;
    done |= e->packet->pts == pts;
    packet(context, e->packet->data, e->packet->size, e->packet->pts);
    av_packet_unref(e->packet);
  }
}

void ipkvm_encoder_request_keyframe(ipkvm_encoder *e) { e->force_idr = 1; }
