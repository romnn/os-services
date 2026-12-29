// The X11 pipeline of kms_vaapi.cpp, which includes this file at its end and
// shares its encoder: open_device, open_encoder and encode.
//
// The Rust side (video/x11.rs) has the X server copy the screen into a pixmap on
// the GPU, and shares its memory as dma-bufs. EGL alone reads them, with or
// without a cursor: it takes every plane with its modifier, or refuses the
// pixmap when the pipeline opens. FFmpeg's import into VAAPI leaves out a
// modifier that the driver does not take, and shows wrong pixels then.
//
// The server has given the copy to the GPU by then. As for every program that
// draws a pixmap through DRI3, the driver orders the read after it. The draw has
// ended when it returns, so the next copy finds the pixmap unused.

#include <xf86drm.h>

// The memory of an X pixmap. The Rust side mirrors it (RawBuffer in
// src/video/kms/x11_vaapi.rs) and keeps the file descriptors.
struct X11Buffer {
  int32_t device;
  uint32_t width;
  uint32_t height;
  // The bits of a pixel that count.
  uint32_t depth;
  uint32_t planes;
  // For each plane. Two can name one buffer.
  int32_t dma_bufs[4];
  uint32_t strides[4];
  uint32_t offsets[4];
  uint64_t modifier;
};

namespace {

// The format of a pixmap of this depth, or 0 for one that no screen of today has.
uint32_t pixmap_format(uint32_t depth) {
  switch (depth) {
  case 16:
    return DRM_FORMAT_RGB565;
  case 24:
    return DRM_FORMAT_XRGB8888;
  case 30:
    return DRM_FORMAT_XRGB2101010;
  default:
    return 0;
  }
}

// Draws what the pixmap holds, with `cursor` on top unless it is null, and
// converts it for the encoder. Returns 0 or an FFmpeg error.
int convert_pixmap(KmsEncoder *self, const X11Buffer &buffer,
                   const X11Cursor *cursor, uint64_t pts_us) {
  AVDRMFrameDescriptor memory = {};
  memory.nb_objects = int(buffer.planes);
  memory.nb_layers = 1;
  memory.layers[0].format = pixmap_format(buffer.depth);
  memory.layers[0].nb_planes = int(buffer.planes);
  for (uint32_t i = 0; i < buffer.planes; i++) {
    memory.objects[i].fd = buffer.dma_bufs[i];
    memory.objects[i].format_modifier = buffer.modifier;
    memory.layers[0].planes[i].object_index = int(i);
    memory.layers[0].planes[i].offset = buffer.offsets[i];
    memory.layers[0].planes[i].pitch = buffer.strides[i];
  }
  AVFrame *picture = self->prime_frame;
  picture->data[0] = reinterpret_cast<uint8_t *>(&memory);
  picture->format = AV_PIX_FMT_DRM_PRIME;
  picture->width = int(buffer.width);
  picture->height = int(buffer.height);
  picture->pts = int64_t(pts_us);
  int ret = self->cursor.compose(nullptr, picture, self->composited_frame,
                                 shown_cursor(cursor));
  av_frame_unref(picture);
  return ret;
}

// A virtual GPU can report success and leave both planes of the picture zero.
// Sample the NV12 picture that OpenH264 would get, including both chroma bytes.
bool zeroed(const AVFrame *frame) {
  for (int i = 1; i <= 3; ++i) {
    int x = frame->width * i / 4;
    int y = frame->height * i / 4;
    const uint8_t *uv = frame->data[1] + (y / 2) * frame->linesize[1] + (x & ~1);
    if (frame->data[0][y * frame->linesize[0] + x] || uv[0] || uv[1])
      return false;
  }
  return true;
}

int check_download(KmsEncoder *self) {
  self->download->format = AV_PIX_FMT_NV12;
  int ret = av_hwframe_transfer_data(self->download, self->composited_frame, 0);
  if (ret >= 0 && zeroed(self->download))
    ret = AVERROR_EXTERNAL;
  av_frame_unref(self->download);
  return ret;
}

// Builds the pipeline for `buffer` and converts what it holds once, so that a
// pixmap that this GPU cannot read or convert fails the open.
KmsOpenFailure build_for_pixmap(KmsEncoder *self, const X11Buffer &buffer) {
  allocate(self);
  if (!pixmap_format(buffer.depth)) {
    LOG_ERROR("no format for an X screen of depth " + std::to_string(buffer.depth));
    return KMS_FORMAT_UNSUPPORTED;
  }
  // The X server can still give us the pixels without access to the render node.
  if (open_device(self) != KMS_OPENED)
    return KMS_ENCODER_UNAVAILABLE;
  AVBufferRef *driver = nullptr;
  int ret = av_hwdevice_ctx_create_derived(&driver, AV_HWDEVICE_TYPE_VAAPI,
                                           self->device_ref, 0);
  if (ret < 0) {
    log_av_error("VAAPI driver open", ret);
    return KMS_ENCODER_UNAVAILABLE;
  }
  ret = self->cursor.init(driver, int(buffer.width), int(buffer.height),
                          self->output_width, self->output_height,
                          self->node.c_str());
  av_buffer_unref(&driver);
  if (ret < 0)
    return KMS_FORMAT_UNSUPPORTED;
  if (KmsOpenFailure failure = open_encoder(self); failure != KMS_OPENED)
    return failure;
  ret = convert_pixmap(self, buffer, nullptr, 0);
  if (ret >= 0)
    ret = self->software ? check_download(self) : self->cursor.finish(self->composited_frame);
  av_frame_unref(self->composited_frame);
  if (ret < 0) {
    log_av_error("converting the X screen", ret);
    return KMS_FORMAT_UNSUPPORTED;
  }
  return KMS_OPENED;
}

} // namespace

extern "C" {

// Builds the pipeline for a pixmap with the memory `buffer`, whose picture it
// encodes at width x height. On failure returns nullptr and stores why in
// `failure` (a KmsOpenFailure).
void *x11_vaapi_new_encoder(const X11Buffer *buffer, int32_t width,
                            int32_t height, const char *encoder_name,
                            int32_t framerate, int32_t kbs, int32_t gop,
                            int32_t *failure) {
  auto self = new KmsEncoder();
  self->output_width = width;
  self->output_height = height;
  self->kbs = kbs;
  self->fps = framerate;
  self->gop = gop;
  self->encoder_name = encoder_name;
  if (char *node = drmGetRenderDeviceNameFromFd(buffer->device)) {
    self->node = node;
    free(node);
  }
  *failure = build_for_pixmap(self, *buffer);
  if (*failure != KMS_OPENED) {
    destroy(self);
    return nullptr;
  }
  return self;
}

// Encodes what the pixmap holds, captured at `pts_us`, with `cursor` on top
// unless it is null.
int32_t x11_vaapi_next(void *handle, const X11Buffer *buffer,
                       const X11Cursor *cursor, uint64_t pts_us,
                       KmsPacketCallback callback, const void *obj,
                       int32_t force_idr) {
  auto self = static_cast<KmsEncoder *>(handle);
  if (self->rate_rejected)
    return KMS_PULL_RATE_REJECTED;
  // The server's copy, which came before this call, is this source's grab.
  self->stages.begin_frame(pts_us);
  self->stages.mark("grab");
  int ret = convert_pixmap(self, *buffer, cursor, pts_us);
  if (ret < 0) {
    log_av_error("converting the X screen", ret);
    return -6;
  }
  return encode(self, force_idr, pts_us, callback, obj);
}

} // extern "C"
