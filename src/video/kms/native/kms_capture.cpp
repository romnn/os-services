#include "kms_capture.h"

#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <string>
#include <thread>
#include <utility>

extern "C" {
#include <drm_fourcc.h>
#include <libavutil/error.h>
#include <xf86drm.h>
#include <xf86drmMode.h>
}

#define LOG_MODULE "KMS"
#include "log.h"

void log_av_error(const char *operation, int error) {
  char message[AV_ERROR_MAX_STRING_SIZE] = {};
  av_make_error_string(message, sizeof(message), error);
  LOG_ERROR(std::string(operation) + " failed: " + message + " (" +
            std::to_string(error) + ")");
}

namespace {

Drmtap load_drmtap() {
  Drmtap lib;
  // A packaged sender carries its own copy and names it in the environment;
  // otherwise the loader's search path finds a system install.
  const char *bundled = getenv("OS_SERVICES_DRMTAP_LIB");
  if (bundled && bundled[0])
    lib.handle = dlopen(bundled, RTLD_NOW | RTLD_LOCAL);
  if (!lib.handle)
    lib.handle = dlopen("libdrmtap.so.0", RTLD_NOW | RTLD_LOCAL);
  if (!lib.handle) {
    LOG_ERROR(std::string("libdrmtap.so.0 not loadable: ") + dlerror());
    return lib;
  }
  bool complete = true;
  auto resolve = [&](const char *name) {
    void *symbol = dlsym(lib.handle, name);
    if (!symbol) {
      LOG_ERROR(std::string("libdrmtap.so.0 lacks ") + name);
      complete = false;
    }
    return symbol;
  };
  auto version = (int (*)())resolve("drmtap_version");
  lib.open = (decltype(lib.open))resolve("drmtap_open");
  lib.close = (decltype(lib.close))resolve("drmtap_close");
  lib.list_displays = (decltype(lib.list_displays))resolve("drmtap_list_displays");
  lib.displays_changed = (decltype(lib.displays_changed))resolve("drmtap_displays_changed");
  lib.grab_desc = (decltype(lib.grab_desc))resolve("drmtap_grab_desc");
  lib.grab_mapped = (decltype(lib.grab_mapped))resolve("drmtap_grab_mapped");
  lib.frame_release =
      (decltype(lib.frame_release))resolve("drmtap_frame_release");
  lib.get_cursor = (decltype(lib.get_cursor))resolve("drmtap_get_cursor");
  lib.cursor_release = (decltype(lib.cursor_release))resolve("drmtap_cursor_release");
  lib.error = (decltype(lib.error))resolve("drmtap_error");
  lib.drm_fd = (decltype(lib.drm_fd))resolve("drmtap_drm_fd");
  lib.render_node = (decltype(lib.render_node))resolve("drmtap_render_node");
  // The struct layouts come from the vendored header, so a library built
  // from another minor version would be read with the wrong offsets.
  if (complete) {
    int found = version();
    int wanted = (DRMTAP_VERSION_MAJOR << 16) | (DRMTAP_VERSION_MINOR << 8);
    if ((found & ~0xFF) != wanted) {
      LOG_ERROR("libdrmtap " + std::to_string((found >> 16) & 0xFF) + "." +
                std::to_string((found >> 8) & 0xFF) + " does not match the " +
                std::to_string(DRMTAP_VERSION_MAJOR) + "." +
                std::to_string(DRMTAP_VERSION_MINOR) + " this was built for");
      complete = false;
    }
  }
  if (!complete) {
    dlclose(lib.handle);
    lib.handle = nullptr;
  }
  return lib;
}

// Opening a card that has no DRM master makes this program the master, and then
// no compositor can start. libdrmtap stays master to read the scanout without
// its helper. This capture uses the helper, so it gives the master up at once.
// The kernel refuses that when a compositor is the master.
drmtap_ctx *open_card(const Drmtap *lib, const drmtap_config &config) {
  drmtap_ctx *ctx = lib->open(&config);
  if (ctx)
    drmDropMaster(lib->drm_fd(ctx));
  return ctx;
}

// Copies the rows of a mapped grab of RGB565 into `out` as XRGB8888. The
// high bits of each channel fill its low bits, so white stays white.
void copy_rgb565_rows(const drmtap_frame_info &frame, uint8_t *out) {
  for (uint32_t y = 0; y < frame.height; ++y) {
    const auto *from =
        static_cast<const uint8_t *>(frame.data) + size_t(y) * frame.stride;
    uint8_t *to = out + size_t(y) * frame.width * 4;
    for (uint32_t x = 0; x < frame.width; ++x, from += 2, to += 4) {
      const uint32_t pixel = from[0] | uint32_t(from[1]) << 8;
      const uint32_t red = pixel >> 11, green = (pixel >> 5) & 0x3F,
                     blue = pixel & 0x1F;
      to[0] = uint8_t(blue << 3 | blue >> 2);
      to[1] = uint8_t(green << 2 | green >> 4);
      to[2] = uint8_t(red << 3 | red >> 2);
      to[3] = 0xFF;
    }
  }
}

} // namespace

bool copy_xrgb_rows(const drmtap_frame_info &frame, uint8_t *out) {
  if (frame.format == DRM_FORMAT_RGB565) {
    copy_rgb565_rows(frame, out);
    return true;
  }
  const bool bgr = frame.format == DRM_FORMAT_XBGR8888 ||
                   frame.format == DRM_FORMAT_ABGR8888;
  if (!bgr && frame.format != DRM_FORMAT_XRGB8888 &&
      frame.format != DRM_FORMAT_ARGB8888)
    return false;
  const size_t row = size_t(frame.width) * 4;
  for (uint32_t y = 0; y < frame.height; ++y) {
    const auto *from =
        static_cast<const uint8_t *>(frame.data) + size_t(y) * frame.stride;
    uint8_t *to = out + y * row;
    memcpy(to, from, row);
    if (bgr) {
      for (size_t x = 0; x < row; x += 4)
        std::swap(to[x], to[x + 2]);
    }
  }
  return true;
}

void draw_cursor(uint8_t *out, int width, int height,
                 const drmtap_cursor_info &cursor) {
  if (!cursor.visible || !cursor.pixels)
    return;
  const int left = std::max(cursor.x, 0);
  const int right = std::min(cursor.x + int(cursor.width), width);
  const int top = std::max(cursor.y, 0);
  const int bottom = std::min(cursor.y + int(cursor.height), height);
  for (int y = top; y < bottom; ++y) {
    for (int x = left; x < right; ++x) {
      const uint32_t source = cursor.pixels[size_t(y - cursor.y) * cursor.width +
                                            size_t(x - cursor.x)];
      const uint32_t keep = 255 - (source >> 24);
      uint8_t *pixel = out + (size_t(y) * width + size_t(x)) * 4;
      for (int channel = 0; channel < 3; ++channel) {
        const uint32_t value = ((source >> (8 * channel)) & 0xFF) +
                               (pixel[channel] * keep + 127) / 255;
        pixel[channel] = uint8_t(std::min(value, 255u));
      }
    }
  }
}

const Drmtap *drmtap() {
  static Drmtap lib = load_drmtap();
  return lib.handle ? &lib : nullptr;
}

void log_drmtap_error(const Drmtap *lib, drmtap_ctx *ctx, const char *what) {
  const char *why = lib->error(ctx);
  LOG_ERROR(std::string(what) + ": " + (why ? why : "unknown"));
}

void PlaneStates::open(int device) {
  fd = device;
  drmModePlaneRes *listed = drmModeGetPlaneResources(fd);
  if (!listed)
    return;
  all.assign(listed->planes, listed->planes + listed->count_planes);
  drmModeFreePlaneResources(listed);
  if (all.empty())
    return;
  static const char *const names[PROPERTY_COUNT] = {
      "type", "CRTC_ID", "FB_ID", "CRTC_X", "CRTC_Y", "SRC_X", "SRC_Y", "SRC_W", "SRC_H"};
  // Every plane has them under the same ids.
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, all[0], DRM_MODE_OBJECT_PLANE);
  for (uint32_t p = 0; props && p < props->count_props; ++p) {
    drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[p]);
    for (int i = 0; prop && i < PROPERTY_COUNT; ++i) {
      if (strcmp(prop->name, names[i]) == 0)
        ids[i] = prop->prop_id;
    }
    drmModeFreeProperty(prop);
  }
  drmModeFreeObjectProperties(props);
}

std::optional<PlaneState> PlaneStates::read(uint32_t plane) const {
  PlaneState state = {};
  int found = 0;
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, plane, DRM_MODE_OBJECT_PLANE);
  for (uint32_t p = 0; props && p < props->count_props; ++p) {
    for (int i = 0; i < PROPERTY_COUNT; ++i) {
      if (props->props[p] == ids[i]) {
        state[i] = props->prop_values[p];
        ++found;
      }
    }
  }
  drmModeFreeObjectProperties(props);
  return found == PROPERTY_COUNT ? std::optional(state) : std::nullopt;
}

KmsOpenFailure check_first_grab(int ret, uint32_t width, uint32_t height) {
  if (ret < 0)
    return ret == -ENODEV    ? KMS_NO_SCANOUT
           : ret == -EACCES  ? KMS_HELPER_UNAVAILABLE
           : ret == -ENOTSUP ? KMS_FORMAT_UNSUPPORTED
                             : KMS_PIPELINE_FAILED;
  if (std::min(width, height) >= MIN_SCANOUT_SIDE)
    return KMS_OPENED;
  LOG_ERROR("the scanout is " + std::to_string(width) + "x" +
            std::to_string(height) + ", not a desktop yet");
  return KMS_NO_SCANOUT;
}

KmsOpenFailure KmsCapture::open_display(const char *device,
                                        uint32_t connector_id) {
  lib = drmtap();
  if (!lib)
    return KMS_LIBRARY_UNAVAILABLE;

  drmtap_config config = {};
  config.device_path = (device && device[0]) ? device : nullptr;
  // Name the helper rather than relying on the library's search order, which
  // looks beside the executable and in /usr/libexec before the privileged
  // copy the packages install. Anything else found there would lack the
  // capability, and capture would fail after a successful install.
  const char *helper = getenv("OS_SERVICES_DRMTAP_HELPER");
  if (helper && helper[0])
    config.helper_path = helper;
  ctx = open_card(lib, config);
  if (!ctx) {
    log_drmtap_error(lib, nullptr, "drmtap open failed");
    return KMS_DEVICE_UNAVAILABLE;
  }

  drmtap_display displays[64] = {};
  const int count = lib->list_displays(ctx, displays, 64);
  for (int i = 0; i < count && i < 64; ++i) {
    if (displays[i].active &&
        (!connector_id || displays[i].connector_id == connector_id)) {
      config.crtc_id = displays[i].crtc_id;
      break;
    }
  }
  if (!config.crtc_id)
    return KMS_NO_SCANOUT;
  crtc_id = config.crtc_id;
  lib->close(ctx);
  ctx = open_card(lib, config);
  if (!ctx) {
    log_drmtap_error(lib, nullptr, "selected CRTC open failed");
    return KMS_DEVICE_UNAVAILABLE;
  }
  planes.open(lib->drm_fd(ctx));
  for (const uint32_t candidate : planes.all) {
    const auto state = planes.read(candidate);
    if (state && (*state)[TYPE] == DRM_PLANE_TYPE_PRIMARY &&
        (*state)[CRTC_ID] == crtc_id)
      plane = candidate;
  }

  // Establish the display configuration before publishing any captured frame.
  lib->displays_changed(ctx);
  return KMS_OPENED;
}

KmsOpenFailure KmsCapture::open(const char *device, uint32_t connector_id,
                                KmsFrame &first) {
  const KmsOpenFailure opened = open_display(device, connector_id);
  if (opened != KMS_OPENED)
    return opened;

  int ret = lib->grab_desc(ctx, &first.desc, &first.info);
  if (ret < 0)
    log_drmtap_error(lib, ctx, "drmtap grab failed");
  else
    first.shown = shown_part(first.desc.width, first.desc.height);
  const KmsOpenFailure grabbed =
      check_first_grab(ret, first.shown.width, first.shown.height);
  if (ret >= 0 && grabbed != KMS_OPENED)
    release(first);
  return grabbed;
}

void KmsCapture::close() {
  if (ctx)
    lib->close(ctx);
  ctx = nullptr;
}

KmsPart KmsCapture::shown_part(uint32_t fb_width, uint32_t fb_height) const {
  KmsPart part = {};
  if (const auto state = planes.read(plane)) {
    // In 16.16 fixed point.
    const auto pixels = [&](PlaneProperty property) {
      return uint32_t((*state)[property] >> 16);
    };
    part = {pixels(SRC_X), pixels(SRC_Y), pixels(SRC_W), pixels(SRC_H)};
  } else if (drmModeCrtc *crtc = drmModeGetCrtc(lib->drm_fd(ctx), crtc_id)) {
    // Such a driver does not scale the plane.
    part = {crtc->x, crtc->y, crtc->width, crtc->height};
    drmModeFreeCrtc(crtc);
  }
  const bool inside = uint64_t(part.x) + part.width <= fb_width &&
                      uint64_t(part.y) + part.height <= fb_height;
  return inside ? part : KmsPart{};
}

void KmsCapture::cut(drmtap_frame_info &frame) const {
  const KmsPart part = shown_part(frame.width, frame.height);
  const size_t pixel = frame.format == DRM_FORMAT_RGB565 ? 2 : 4;
  frame.data = static_cast<uint8_t *>(frame.data) +
               size_t(part.y) * frame.stride + part.x * pixel;
  frame.width = part.width;
  frame.height = part.height;
}

void KmsCapture::adopt(const KmsFrame &frame) {
  const drmtap_dmabuf_desc &desc = frame.desc;
  width = int(frame.shown.width);
  height = int(frame.shown.height);
  buffer_width = int(desc.width);
  buffer_height = int(desc.height);
  fourcc = desc.format;
  modifier = desc.modifier;
  opened_modifier = desc.modifier;
}

void KmsCapture::start_pacing(int fps) {
  period = std::chrono::microseconds(1000000 / fps);
  next_frame = std::chrono::steady_clock::now();
}

void KmsCapture::set_pacing(int fps) {
  period = std::chrono::microseconds(1000000 / fps);
  next_frame =
      std::min(next_frame, std::chrono::steady_clock::now() + period);
}

void KmsCapture::wait_for_frame() {
  // A grab returns the current scanout at once, so this paces the capture at
  // the configured rate.
  std::this_thread::sleep_until(next_frame);
  auto now = std::chrono::steady_clock::now();
  next_frame += period;
  if (next_frame < now)
    next_frame = now;
}

int32_t KmsCapture::grab(KmsFrame &frame) {
  // A compositor can reassign a CRTC without changing the scanout size. The
  // caller rebuilds the capture, and the open resolves the connector's CRTC
  // again.
  if (lib->displays_changed(ctx) != 0)
    return KMS_PULL_SCANOUT_CHANGED;

  int ret = lib->grab_desc(ctx, &frame.desc, &frame.info);
  if (ret < 0) {
    log_drmtap_error(lib, ctx, "drmtap grab failed");
    return KMS_PULL_GRAB_FAILED;
  }
  frame.shown = shown_part(frame.desc.width, frame.desc.height);
  // A scanout of another size or format is another display configuration;
  // the caller rebuilds the pipeline for it.
  if (int(frame.shown.width) != width || int(frame.shown.height) != height ||
      int(frame.desc.width) != buffer_width ||
      int(frame.desc.height) != buffer_height || frame.desc.format != fourcc) {
    release(frame);
    return KMS_PULL_SCANOUT_CHANGED;
  }
  // An X server flips between its screen pixmap and a flip buffer of the
  // same size and format with another tiling modifier, for example when a
  // window goes full screen or a flip fails. Each frame carries its own
  // modifier into the encoder's import, so the stream goes on. An import that
  // fails while the modifier is not the one the pipeline was built with
  // rebuilds the pipeline.
  modifier = frame.desc.modifier;
  return KMS_PULL_ENCODED;
}

void KmsCapture::release(KmsFrame &frame) {
  lib->frame_release(ctx, &frame.info);
}

int32_t KmsCapture::snapshot(uint8_t *out, size_t len,
                             const drmtap_cursor_info &cursor) {
  if (len < size_t(width) * height * 4) {
    LOG_ERROR("snapshot buffer too small");
    return -1;
  }
  drmtap_frame_info frame = {};
  if (lib->grab_mapped(ctx, &frame) < 0) {
    log_drmtap_error(lib, ctx, "drmtap mapped grab failed");
    return -1;
  }
  cut(frame);
  // A scanout of another size is a new display configuration, which the
  // next pull finds.
  const bool fits = int(frame.width) == width && int(frame.height) == height;
  const bool copied = fits && copy_xrgb_rows(frame, out);
  if (!fits)
    LOG_ERROR("the mapped scanout is " + std::to_string(frame.width) + "x" +
              std::to_string(frame.height) + ", not the capture's " +
              std::to_string(width) + "x" + std::to_string(height));
  else if (!copied)
    LOG_ERROR("scanout format " + std::to_string(frame.format) +
              " is not one a snapshot reads");
  lib->frame_release(ctx, &frame);
  if (!copied)
    return -1;
  draw_cursor(out, width, height, cursor);
  return 0;
}

void KmsCursor::open(const KmsCapture &capture) {
  // libdrmtap has asked the kernel for all planes, their atomic properties and
  // the cursor's hotspot, without which virtual GPUs hide the cursor's plane.
  for (const uint32_t plane : capture.planes.all) {
    const auto state = capture.planes.read(plane);
    if (state && (*state)[TYPE] == DRM_PLANE_TYPE_CURSOR)
      planes.push_back(plane);
  }
  if (planes.empty())
    LOG_ERROR("cursor plane properties unreadable; the cursor comes through "
             "libdrmtap on every frame");
}

int KmsCursor::fetch_image(const KmsCapture &capture) {
  drmtap_cursor_info fetched = {};
  int ret = capture.lib->get_cursor(capture.ctx, &fetched);
  if (ret >= 0) {
    image = fetched;
    image.pixels = nullptr;
    if (fetched.visible && fetched.pixels)
      pixels.assign(fetched.pixels,
                    fetched.pixels + size_t(fetched.width) * fetched.height);
    else
      image.visible = 0;
  }
  capture.lib->cursor_release(capture.ctx, &fetched);
  return ret;
}

int KmsCursor::read(const KmsCapture &capture, drmtap_cursor_info &out) {
  out = {};
  if (planes.empty()) {
    int ret = fetch_image(capture);
    if (ret < 0 || !image.visible)
      return ret;
    out = image;
    out.pixels = pixels.data();
    return 0;
  }
  // The plane bound last is checked first; another plane is looked for only
  // when that one has left the CRTC, as when the cursor hides.
  std::optional<PlaneState> state;
  bool found = false;
  for (size_t i = 0; i < planes.size() && !found; ++i) {
    state = capture.planes.read(planes[i]);
    found = state && (*state)[FB_ID] && (*state)[CRTC_ID] == capture.crtc_id;
    if (found && i > 0)
      std::swap(planes[0], planes[i]);
  }
  // A hidden cursor drops the kept image, so the next one shown is read
  // again even under the same framebuffer.
  if (!found) {
    image_fb = 0;
    return 0;
  }
  const uint64_t fb = (*state)[FB_ID];
  const auto now = std::chrono::steady_clock::now();
  if (fb != image_fb || now - image_at >= CURSOR_REFRESH) {
    image_fb = 0;
    int ret = fetch_image(capture);
    if (ret < 0)
      return ret;
    if (!image.visible)
      return 0;
    image_fb = fb;
    image_at = now;
  }
  out = image;
  out.visible = 1;
  out.x = int32_t((*state)[CRTC_X]);
  out.y = int32_t((*state)[CRTC_Y]);
  out.pixels = pixels.data();
  return 0;
}

extern "C" int kms_list_displays(const char *device, drmtap_display *out,
                                 int count) {
  const Drmtap *lib = drmtap();
  if (!lib)
    return -1;
  drmtap_config config = {};
  config.device_path = device;
  drmtap_ctx *ctx = open_card(lib, config);
  if (!ctx)
    return -1;
  const int result = lib->list_displays(ctx, out, count);
  lib->close(ctx);
  return result;
}
