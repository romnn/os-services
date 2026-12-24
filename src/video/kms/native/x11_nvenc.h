// The X11 pipeline of kms_nvenc.cpp, which includes this file at its end and
// shares the half after the source with it: NvencPipeline, submit and
// set_rate.
//
// NVIDIA's X server leaves every DRM plane empty, so the Rust side
// (video/x11.rs) has the server copy the screen into a pixmap on the GPU. EGL
// imports the pixmap once, and each picture is that texture drawn, scaled to
// the stream, into the texture that NVENC encodes.

#include <optional>

// A cursor on a copy of the X screen: premultiplied ARGB pixels, with their
// size and place in the pixels of the pixmap. The Rust side mirrors it
// (RawCursor in src/video/kms/x11_nvenc.rs).
struct X11Cursor {
  int32_t x;
  int32_t y;
  uint32_t width;
  uint32_t height;
  const uint32_t *pixels;
};

namespace {

// A pipeline that encodes what an X pixmap holds.
struct X11Nvenc : NvencPipeline {
  // The pixmap as a texture of the context; empty until the context is there.
  std::optional<CursorGL::Imported> pixmap;
  int pixmap_width = 0;
  int pixmap_height = 0;

  ~X11Nvenc() {
    // A pipeline that replaces this one has made its own context current.
    if (pixmap)
      gl.make_current();
  }

  // Draws what the pixmap holds into the target, scaled to the stream, with
  // `cursor` on top unless it is null. The X server has finished drawing
  // into the pixmap.
  bool draw(const X11Cursor *cursor) {
    drmtap_cursor_info shown = {};
    if (cursor) {
      shown.x = cursor->x;
      shown.y = cursor->y;
      shown.width = cursor->width;
      shown.height = cursor->height;
      // Drawing only reads the pixels.
      shown.pixels = const_cast<uint32_t *>(cursor->pixels);
      shown.visible = 1;
    }
    if (gl.draw_texture(pixmap->texture, pixmap_width, pixmap_height, target,
                        width, height, shown))
      return true;
    LOG_ERROR("drawing the X screen failed");
    return false;
  }
};

} // namespace

extern "C" {

// Builds the pipeline for the X pixmap `pixmap`, of pixmap_width x
// pixmap_height, whose picture it encodes at width x height. On failure
// returns nullptr and stores why in `failure` (a KmsOpenFailure).
void *x11_nvenc_new_encoder(uint32_t pixmap, int32_t pixmap_width,
                            int32_t pixmap_height, int32_t width,
                            int32_t height, const char *encoder_name,
                            int32_t framerate, int32_t kbs, int32_t gop,
                            int32_t *failure) {
  auto self = new X11Nvenc();
  self->width = width;
  self->height = height;
  self->pixmap_width = pixmap_width;
  self->pixmap_height = pixmap_height;
  self->kbs = kbs;
  self->fps = framerate;
  self->gop = gop;
  self->encoder_name = encoder_name;
  *failure = KMS_OPENED;
  if (!self->gl.init_x11() ||
      !self->pixmap.emplace(&self->gl).load_pixmap(pixmap) ||
      !make_target(self)) {
    LOG_ERROR("EGL on the X server failed");
    *failure = KMS_PIPELINE_FAILED;
  }
  if (*failure == KMS_OPENED)
    *failure = build_cuda(self);
  if (*failure == KMS_OPENED)
    *failure = build_encoder(self);
  if (*failure != KMS_OPENED) {
    delete self;
    return nullptr;
  }
  self->packet = av_packet_alloc();
  self->frame = av_frame_alloc();
  return self;
}

int32_t x11_nvenc_set_rate(void *handle, int32_t framerate, int32_t kbs) {
  return set_rate(static_cast<X11Nvenc *>(handle), framerate, kbs);
}

// Encodes what the pixmap holds, captured at `pts_us`, with `cursor` on top
// unless it is null.
int32_t x11_nvenc_next(void *handle, const X11Cursor *cursor, uint64_t pts_us,
                       KmsPacketCallback callback, const void *obj,
                       int32_t force_idr) {
  auto self = static_cast<X11Nvenc *>(handle);
  self->stages.begin_frame();
  if (!self->draw(cursor))
    return -6;
  self->stages.mark(StageTimer::DRAW);
  return submit(self, pts_us, force_idr != 0, callback, obj);
}

// Reads what the pixmap holds, scaled to the stream, into `out`, which holds
// the stream's width * height * 4 bytes, as XRGB8888, with `cursor` on top
// unless it is null.
int32_t x11_nvenc_snapshot(void *handle, const X11Cursor *cursor,
                           uint8_t *out) {
  auto self = static_cast<X11Nvenc *>(handle);
  if (!self->draw(cursor))
    return -1;
  if (self->gl.read_target(self->target, self->width, self->height, out))
    return 0;
  LOG_ERROR("reading the X screen failed");
  return -1;
}

void x11_nvenc_destroy(void *handle) {
  delete static_cast<X11Nvenc *>(handle);
}

} // extern "C"
