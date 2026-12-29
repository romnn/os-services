#pragma once

#include <algorithm>
#include <cstring>
#include <vector>
extern "C" {
#include <libavutil/hwcontext_vaapi.h>
#include <va/va_vpp.h>
}

#include "cursor_gl.h"

// Blend the hardware cursor before converting the desktop to encoder NV12.
// Desktop pixels stay on the GPU, including on drivers without VA blending.
// A compressed scanout takes the same EGL step also without a cursor.
class CursorVpp {
 public:
  AVBufferRef *frames = nullptr;

  ~CursorVpp() {
    if (context != VA_INVALID_ID)
      vaDestroyContext(display, context);
    if (config != VA_INVALID_ID)
      vaDestroyConfig(display, config);
    av_frame_free(&rgb);
    av_buffer_unref(&rgb_frames);
    av_buffer_unref(&frames);
  }

  // `device` is the VAAPI device of the GPU with this render node, and the
  // pictures to convert are width x height.
  int init(AVBufferRef *device, int width, int height, int output_width,
           int output_height, const char *render_node) {
    auto context_of = reinterpret_cast<AVHWDeviceContext *>(device->data);
    auto va = static_cast<AVVAAPIDeviceContext *>(context_of->hwctx);
    display = va->display;
    frames = make_frames(device, AV_PIX_FMT_NV12, output_width, output_height);
    if (!frames)
      return AVERROR(ENOMEM);
    if (!ok(vaCreateConfig(display, VAProfileNone, VAEntrypointVideoProc,
                           nullptr, 0, &config), "create cursor VPP config") ||
        !ok(vaCreateContext(display, config, width, height, VA_PROGRESSIVE,
                            nullptr, 0, &context), "create cursor VPP context"))
      return AVERROR(EIO);
    rgb_frames = make_frames(device, AV_PIX_FMT_BGRA, width, height);
    rgb = av_frame_alloc();
    if (!rgb_frames || !rgb || !gl.init(render_node)) {
      LOG_ERROR("cursor EGL initialization failed");
      return AVERROR(EIO);
    }
    return 0;
  }

  // `input` is the scanout as a VA surface, or nullptr when only EGL may read
  // it: a format that the filter graph was not built for, and an X pixmap.
  int compose(AVFrame *input, AVFrame *prime, AVFrame *output,
              const drmtap_cursor_info &cursor) {
    const AVFrame *picture = input ? input : prime;
    av_frame_unref(output);
    int ret = av_hwframe_get_buffer(frames, output, 0);
    if (ret < 0)
      return ret;
    if ((ret = av_frame_copy_props(output, picture)) < 0)
      return ret;

    VASurfaceID desktop_surface = input ? surface(input) : VA_INVALID_SURFACE;
    av_frame_unref(rgb);
    auto scanout = reinterpret_cast<AVDRMFrameDescriptor *>(prime->data[0]);
    const bool shown = cursor.visible && cursor.pixels && cursor.width && cursor.height;
    if (shown && (cursor.width > 1024 || cursor.height > 1024))
      return AVERROR(EINVAL);
    if (!input || shown || has_auxiliary_planes(scanout)) {
      if ((ret = av_hwframe_get_buffer(rgb_frames, rgb, 0)) < 0)
        return ret;
      if (!gl.compose(display, scanout, surface(rgb), picture->width, picture->height, cursor)) {
        LOG_ERROR("scanout EGL composition failed");
        return AVERROR(EIO);
      }
      desktop_surface = surface(rgb);
    }
    VARectangle desktop = {0, 0, uint16_t(picture->width), uint16_t(picture->height)};
    VAProcPipelineParameterBuffer params = {};
    params.surface = desktop_surface;
    params.surface_region = &desktop;
    VARectangle encoded = {0, 0, uint16_t(output->width), uint16_t(output->height)};
    params.output_region = &encoded;
    params.output_background_color = 0xff000000;
    params.surface_color_standard = VAProcColorStandardNone;
    params.output_color_standard = VAProcColorStandardBT601;
    params.filter_flags = VA_FRAME_PICTURE;
    VABufferID buffer = VA_INVALID_ID;
    if (!ok(vaCreateBuffer(display, context, VAProcPipelineParameterBufferType,
                           sizeof(params), 1, &params, &buffer),
            "create cursor VPP parameters"))
      return AVERROR(EIO);
    bool submitted = ok(vaBeginPicture(display, context, surface(output)),
                         "begin cursor VPP picture");
    if (submitted) {
      submitted = ok(vaRenderPicture(display, context, &buffer, 1),
                     "render cursor VPP picture");
      submitted = ok(vaEndPicture(display, context), "end cursor VPP picture") && submitted;
    }
    vaDestroyBuffer(display, buffer);
    return submitted ? 0 : AVERROR(EIO);
  }

  // vaEndPicture submits the conversion. Only the probe waits for it here.
  int finish(const AVFrame *output) {
    return ok(vaSyncSurface(display, surface(output)), "finish cursor VPP picture")
               ? 0 : AVERROR(EIO);
  }

 private:
  VADisplay display = nullptr;
  VAConfigID config = VA_INVALID_ID;
  VAContextID context = VA_INVALID_ID;
  AVBufferRef *rgb_frames = nullptr;
  AVFrame *rgb = nullptr;
  CursorGL gl;

  // The scanout has more planes than its pixel format: the others hold the
  // compression state of the pixels, as with Intel's CCS modifiers. `input`
  // is then not the picture. When the VAAPI driver refuses the modifier,
  // FFmpeg imports the buffer again without it, and the driver reads the
  // compressed pixels as plain ones. EGL imports all planes with the
  // modifier, so the picture comes through the EGL composition.
  static bool has_auxiliary_planes(const AVDRMFrameDescriptor *scanout) {
    const int pixel_planes = scanout->layers[0].format == DRM_FORMAT_NV12 ? 2 : 1;
    return scanout->layers[0].nb_planes > pixel_planes;
  }

  static VASurfaceID surface(const AVFrame *frame) {
    return VASurfaceID(uintptr_t(frame->data[3]));
  }

  static bool ok(VAStatus status, const char *operation) {
    if (status == VA_STATUS_SUCCESS)
      return true;
    LOG_ERROR(std::string(operation) + ": " + vaErrorStr(status));
    return false;
  }

  static AVBufferRef *make_frames(AVBufferRef *device, AVPixelFormat format,
                                   int width, int height) {
    AVBufferRef *ref = av_hwframe_ctx_alloc(device);
    if (!ref)
      return nullptr;
    auto ctx = reinterpret_cast<AVHWFramesContext *>(ref->data);
    ctx->format = AV_PIX_FMT_VAAPI;
    ctx->sw_format = format;
    ctx->width = width;
    ctx->height = height;
    if (av_hwframe_ctx_init(ref) < 0)
      av_buffer_unref(&ref);
    return ref;
  }
};
