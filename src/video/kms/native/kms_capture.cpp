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

// How often a wait looks at the display's planes. One look costs about 10 us.
constexpr std::chrono::microseconds PLANE_POLL{400};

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

bool packed_rgb(uint32_t format) {
  switch (format) {
  case DRM_FORMAT_XRGB8888:
  case DRM_FORMAT_ARGB8888:
  case DRM_FORMAT_XBGR8888:
  case DRM_FORMAT_ABGR8888:
  case DRM_FORMAT_XRGB2101010:
  case DRM_FORMAT_ARGB2101010:
  case DRM_FORMAT_XBGR2101010:
  case DRM_FORMAT_ABGR2101010:
    return true;
  default:
    return false;
  }
}

// Opening a card that has no DRM master makes this program the master, and then
// no compositor can start. libdrmtap stays master to read the scanout without
// its helper. This capture uses the helper, so it gives the master up at once.
// The kernel refuses that when a compositor is the master. A card that this
// program is still the master of closes again: no picture is worth a computer
// without a desktop.
drmtap_ctx *open_card(const Drmtap *lib, const drmtap_config &config) {
  drmtap_ctx *ctx = lib->open(&config);
  if (!ctx)
    return nullptr;
  const int card = lib->drm_fd(ctx);
  if (drmDropMaster(card) == 0) {
    LOG_ERROR("gave a card back that no desktop had");
  } else if (drmIsMaster(card)) {
    LOG_ERROR("the kernel does not take the card back");
    lib->close(ctx);
    return nullptr;
  }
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

// Draws `cursor`, unless it is null, over the memory of an X11 capture.
extern "C" void x11_draw_cursor(uint8_t *pixels, int32_t width, int32_t height,
                                const X11Cursor *cursor) {
  draw_cursor(pixels, width, height, shown_cursor(cursor));
}

const Drmtap *drmtap() {
  static Drmtap lib = load_drmtap();
  return lib.handle ? &lib : nullptr;
}

void log_drmtap_error(const Drmtap *lib, drmtap_ctx *ctx, const char *what) {
  const char *why = lib->error(ctx);
  LOG_ERROR(std::string(what) + ": " + (why ? why : "unknown"));
}

KmsOpenFailure check_first_grab(int ret, const drmtap_frame_info &frame) {
  if (ret < 0)
    return ret == -ENODEV    ? KMS_NO_SCANOUT
           : ret == -EACCES  ? KMS_HELPER_UNAVAILABLE
           : ret == -ENOTSUP ? KMS_FORMAT_UNSUPPORTED
                             : KMS_PIPELINE_FAILED;
  if (std::min(frame.width, frame.height) >= MIN_SCANOUT_SIDE)
    return KMS_OPENED;
  LOG_ERROR("the scanout is " + std::to_string(frame.width) + "x" +
            std::to_string(frame.height) + ", not a desktop yet");
  return KMS_NO_SCANOUT;
}

// The absence of this immutable property means an upright panel. An
// incomplete list cannot tell us that, so leave the mouse unmapped.
static uint32_t panel_orientation(int fd, uint32_t connector) {
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, connector, DRM_MODE_OBJECT_CONNECTOR);
  if (!props)
    return UINT32_MAX;
  uint32_t orientation = 0;
  for (uint32_t p = 0; p < props->count_props; ++p) {
    drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[p]);
    if (!prop) {
      orientation = UINT32_MAX;
      continue;
    }
    const bool found = !strcmp(prop->name, "panel orientation");
    drmModeFreeProperty(prop);
    if (found) {
      orientation = props->prop_values[p];
      break;
    }
  }
  drmModeFreeObjectProperties(props);
  return orientation;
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

  if (connector_id) {
    drmtap_display displays[64] = {};
    const int count = lib->list_displays(ctx, displays, 64);
    for (int i = 0; i < count && i < 64; ++i) {
      if (displays[i].connector_id == connector_id && displays[i].active) {
        config.crtc_id = displays[i].crtc_id;
        break;
      }
    }
    if (!config.crtc_id)
      return KMS_NO_SCANOUT;
    display.id = config.crtc_id;
    lib->close(ctx);
    ctx = open_card(lib, config);
    if (!ctx) {
      log_drmtap_error(lib, nullptr, "selected CRTC open failed");
      return KMS_DEVICE_UNAVAILABLE;
    }
    display.panel_orientation = panel_orientation(lib->drm_fd(ctx), connector_id);
  }

  // Establish the display configuration before publishing any captured frame.
  lib->displays_changed(ctx);
  return KMS_OPENED;
}

// The property IDs stay with the CRTC. A driver without all three cannot
// tell us a fixed rate, so there is nothing to watch.
struct RefreshProperties {
  uint32_t active, vrr, mode;
};

extern "C" bool kms_refresh_properties(int fd, uint32_t crtc,
                                       RefreshProperties *ids) {
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, crtc, DRM_MODE_OBJECT_CRTC);
  if (!props)
    return false;
  for (uint32_t p = 0; p < props->count_props; ++p) {
    drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[p]);
    if (!prop)
      continue;
    if (!strcmp(prop->name, "ACTIVE"))
      ids->active = prop->prop_id;
    else if (!strcmp(prop->name, "VRR_ENABLED"))
      ids->vrr = prop->prop_id;
    else if (!strcmp(prop->name, "MODE_ID"))
      ids->mode = prop->prop_id;
    drmModeFreeProperty(prop);
    if (ids->active && ids->vrr && ids->mode)
      break;
  }
  drmModeFreeObjectProperties(props);
  return ids->active && ids->vrr && ids->mode;
}

// The mode blob can leave vrefresh at zero. Its pixel clock is in kHz.
static constexpr uint32_t refresh_hz(const drmModeModeInfo &mode) {
  uint64_t clock = uint64_t{mode.clock} * 1000;
  uint64_t pixels = uint64_t{mode.htotal} * mode.vtotal;
  if (mode.flags & DRM_MODE_FLAG_INTERLACE)
    clock *= 2;
  if (mode.flags & DRM_MODE_FLAG_DBLSCAN)
    pixels *= 2;
  if (mode.vscan > 1)
    pixels *= mode.vscan;
  return pixels ? (clock + pixels / 2) / pixels : 0;
}

// A 59.94 Hz mode with only the timings set.
static_assert([] {
  drmModeModeInfo mode = {148352, 1920, 2008, 2052, 2200, 0,
                          1080, 1084, 1089, 1125, 0, 0, 0, 0, "1920x1080"};
  if (refresh_hz(mode) != 60)
    return false;
  mode.flags = DRM_MODE_FLAG_INTERLACE;
  if (refresh_hz(mode) != 120)
    return false;
  mode.flags = DRM_MODE_FLAG_DBLSCAN;
  mode.vscan = 3;
  return refresh_hz(mode) == 10;
}());

// Take MODE_ID with ACTIVE and VRR_ENABLED. A later read of the CRTC could
// give the rate of another mode after the display switched to VRR.
extern "C" uint32_t kms_refresh_hz(int fd, uint32_t crtc,
                                   const RefreshProperties *ids) {
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, crtc, DRM_MODE_OBJECT_CRTC);
  if (!props)
    return 0;
  bool active = false, fixed = false;
  uint32_t mode = 0;
  for (uint32_t p = 0; p < props->count_props; ++p) {
    if (props->props[p] == ids->active)
      active = props->prop_values[p] != 0;
    else if (props->props[p] == ids->vrr)
      fixed = props->prop_values[p] == 0;
    else if (props->props[p] == ids->mode)
      mode = props->prop_values[p];
  }
  drmModeFreeObjectProperties(props);
  if (!active || !fixed || !mode)
    return 0;
  drmModePropertyBlobRes *blob = drmModeGetPropertyBlob(fd, mode);
  if (!blob)
    return 0;
  drmModeModeInfo info = {};
  if (blob->length == sizeof(info))
    memcpy(&info, blob->data, sizeof(info));
  drmModeFreePropertyBlob(blob);
  return refresh_hz(info);
}

KmsOpenFailure KmsCapture::open(const char *device, uint32_t connector_id,
                                KmsFrame &first) {
  const KmsOpenFailure opened = open_display(device, connector_id);
  if (opened != KMS_OPENED)
    return opened;

  int ret = lib->grab_desc(ctx, &first.desc, &first.info);
  // Without a scanout the display is off, which says all there is to say.
  if (ret < 0 && ret != -ENODEV)
    log_drmtap_error(lib, ctx, "drmtap grab failed");
  const KmsOpenFailure grabbed = check_first_grab(ret, first.info);
  if (ret >= 0 && grabbed != KMS_OPENED)
    release(first);
  return grabbed;
}

void KmsCapture::close() {
  if (ctx)
    lib->close(ctx);
  ctx = nullptr;
}

void KmsCapture::adopt(const drmtap_dmabuf_desc &desc) {
  width = int(desc.width);
  height = int(desc.height);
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

void KmsCapture::set_slot(uint32_t delay_us, uint32_t window_us) {
  slot = Slot{std::chrono::steady_clock::now() + std::chrono::microseconds(delay_us),
              std::chrono::microseconds(window_us)};
}

// A display that flips shows each change as a new framebuffer, so a still
// picture is grabbed rarely: a grab just before a flip would hold that flip
// back for a whole encode. Without a recent flip, the desktop may draw into
// the framebuffer it shows, and only grabs see that.
std::chrono::microseconds
KmsCapture::unchanged_wait(std::chrono::steady_clock::time_point now) const {
  using namespace std::chrono;
  return now - last_flip < seconds(1) ? milliseconds(100) : milliseconds(16);
}

bool KmsCapture::wait_for_slot(KmsCursor *cursor) {
  using namespace std::chrono;
  const Slot wanted = *slot;
  slot.reset();
  // The KVM can ask for more pictures than the encoder was opened for. It also
  // moves its slots a little, so one may come early.
  if (wanted.at + period / 4 < next_frame)
    return false;
  std::this_thread::sleep_until(wanted.at);
  auto now = steady_clock::now();
  if (cursor && last_fb) {
    const bool flipped = cursor->flipped();
    bool changed = flipped;
    while (!changed && !(changed = !cursor->same_planes(last_fb)) &&
           now < wanted.at + wanted.window) {
      std::this_thread::sleep_until(
          std::min<steady_clock::time_point>(wanted.at + wanted.window, now + PLANE_POLL));
      now = steady_clock::now();
    }
    if (!changed && now - slot_grab < unchanged_wait(now)) {
      cursor->watch(last_fb);
      return false;
    }
    if (flipped || (changed && !cursor->same_desktop(last_fb)))
      last_flip = now;
  }
  slot_grab = now;
  next_frame = std::max(next_frame + period, wanted.at);
  return true;
}

// When a grab that waits for no change comes, after one that was due at `due` and
// came at `now`.
static constexpr std::chrono::steady_clock::time_point
next_grab(std::chrono::steady_clock::time_point due,
          std::chrono::steady_clock::time_point now,
          std::chrono::microseconds period) {
  return std::max<std::chrono::steady_clock::time_point>(due + period, now);
}

static_assert([] {
  using namespace std::chrono;
  constexpr microseconds period(16'667);
  constexpr steady_clock::time_point due(seconds(1));
  // On time and 4 ms late, the schedule stays. After a whole period, it starts anew.
  return next_grab(due, due, period) == due + period &&
         next_grab(due, due + milliseconds(4), period) == due + period &&
         next_grab(due, due + milliseconds(20), period) == due + milliseconds(20);
}());

bool KmsCapture::wait_for_frame(KmsCursor *cursor,
                                std::chrono::microseconds longest) {
  using namespace std::chrono;
  if (slot)
    return wait_for_slot(cursor);
  // The shortest time between grabs is a little under the frame period. With
  // the full period, a display at the capture's own rate would drift through
  // the schedule, and frames would wait up to a period for their grab.
  const steady_clock::duration spacing = period * 19 / 20;
  const auto started = steady_clock::now();
  std::this_thread::sleep_until(next_frame);
  auto now = steady_clock::now();
  if (!cursor) {
    next_frame = next_grab(next_frame, now, period);
    return true;
  }
  if (last_fb) {
    const auto idle = std::max(period, unchanged_wait(now));
    const auto due = next_frame - spacing + idle;
    const auto until = std::min(due, started + longest);
    const bool flipped = cursor->flipped();
    bool changed = flipped;
    while (!changed && !(changed = !cursor->same_planes(last_fb)) && now < until) {
      std::this_thread::sleep_until(std::min(until, now + PLANE_POLL));
      now = steady_clock::now();
    }
    now = steady_clock::now();
    if (!changed && now < due) {
      cursor->watch(last_fb);
      return false;
    }
    // A move of only the cursor is not a flip.
    if (flipped || (changed && !cursor->same_desktop(last_fb)))
      last_flip = now;
  }
  // The grabs keep a schedule, so after a late flip the next one can come
  // sooner. Its step is two refreshes at 225 Hz, the fastest display that the
  // KVM presents: a shorter step would now and then take two flips in a row
  // of a picture that changes on each.
  next_frame = std::clamp(next_frame + period * 16 / 15, now, now + spacing);
  return true;
}

int32_t KmsCapture::grab(KmsFrame &frame, Formats formats) {
  // A compositor can reassign a CRTC without changing the scanout size. The
  // caller rebuilds the capture, and the open resolves the connector's CRTC
  // again.
  if (lib->displays_changed(ctx) != 0)
    return KMS_PULL_SCANOUT_CHANGED;

  int ret = lib->grab_desc(ctx, &frame.desc, &frame.info);
  if (ret == -ENODEV)
    return KMS_PULL_SCANOUT_CHANGED;
  if (ret < 0) {
    log_drmtap_error(lib, ctx, "drmtap grab failed");
    return KMS_PULL_GRAB_FAILED;
  }
  // Full-screen applications can switch between 8-bit and 10-bit RGB
  // on the same display. A caller that samples the DMA-BUF directly can
  // keep its encoder and use each buffer's own format and modifier.
  const bool compatible = frame.desc.format == fourcc ||
                          (formats == Formats::PackedRgb && packed_rgb(fourcc) &&
                           packed_rgb(frame.desc.format));
  if (!compatible || int(frame.desc.width) != width ||
      int(frame.desc.height) != height) {
    release(frame);
    return KMS_PULL_SCANOUT_CHANGED;
  }
  // The format and tiling modifier can change independently, and each frame
  // carries its own into the encoder's import. An import that fails while the
  // modifier is not the one the pipeline was built with rebuilds the pipeline.
  modifier = frame.desc.modifier;
  last_fb = frame.desc.fb_id;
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

KmsCursor::~KmsCursor() {
  {
    std::lock_guard<std::mutex> lock(watch_mutex);
    closing = true;
  }
  watch_changed.notify_one();
  if (watcher.joinable())
    watcher.join();
}

void KmsCursor::open(KmsCapture &capture) {
  crtc = capture.display.id;
  // libdrmtap has asked the kernel for all planes, their atomic properties and
  // the cursor's hotspot, without which virtual GPUs hide the cursor's plane.
  fd = capture.lib->drm_fd(capture.ctx);
  cursor_readable = load_planes(capture.display);
  if (!cursor_readable) {
    LOG_ERROR("cursor plane properties unreadable; the cursor comes through "
             "libdrmtap on every frame");
  }
}

bool KmsCursor::bound(uint64_t plane_crtc) const {
  return crtc ? plane_crtc == crtc : plane_crtc != 0;
}

// The same plane can turn without a change of mode or framebuffer. Zero
// means that its orientation is unknown or it has left this CRTC.
extern "C" uint32_t kms_plane_rotation(int fd, const Crtc *display) {
  if (!display->primary)
    return 0;
  bool active = false;
  // Drivers without atomic properties give the CRTC on the plane itself.
  if (!display->prop_crtc) {
    drmModePlane *plane = drmModeGetPlane(fd, display->primary);
    if (!plane)
      return 0;
    active = plane->crtc_id == display->id && plane->fb_id;
    drmModeFreePlane(plane);
  }
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, display->primary, DRM_MODE_OBJECT_PLANE);
  if (!props)
    return 0;
  uint32_t rotation = display->prop_rotation ? 0 : DRM_MODE_ROTATE_0;
  for (uint32_t p = 0; p < props->count_props; ++p) {
    if (props->props[p] == display->prop_crtc)
      active = props->prop_values[p] == display->id;
    if (props->props[p] == display->prop_rotation)
      rotation = props->prop_values[p];
  }
  drmModeFreeObjectProperties(props);
  return active ? rotation : 0;
}

bool KmsCursor::load_planes(Crtc &display) {
  drmModePlaneRes *resources = drmModeGetPlaneResources(fd);
  if (!resources)
    return false;
  for (uint32_t i = 0; i < resources->count_planes; ++i) {
    uint32_t id = resources->planes[i];
    drmModeObjectProperties *props =
        drmModeObjectGetProperties(fd, id, DRM_MODE_OBJECT_PLANE);
    if (!props)
      continue;
    bool cursor = false, primary = false, complete = true;
    uint32_t rotation = 0, controller = 0;
    for (uint32_t p = 0; p < props->count_props; ++p) {
      drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[p]);
      if (!prop) {
        complete = false;
        continue;
      }
      std::string name = prop->name;
      if (name == "type") {
        cursor = props->prop_values[p] == DRM_PLANE_TYPE_CURSOR;
        primary = props->prop_values[p] == DRM_PLANE_TYPE_PRIMARY;
      } else if (name == "rotation")
        rotation = prop->prop_id;
      else if (name == "FB_ID")
        prop_fb = prop->prop_id;
      else if (name == "CRTC_ID")
        controller = prop_crtc = prop->prop_id;
      else if (name == "CRTC_X")
        prop_x = prop->prop_id;
      else if (name == "CRTC_Y")
        prop_y = prop->prop_id;
      drmModeFreeProperty(prop);
    }
    drmModeFreeObjectProperties(props);
    if (cursor)
      planes.push_back(id);
    // Only a complete list can tell us that a plane has no rotation.
    if (primary && complete) {
      Crtc candidate = {crtc, display.panel_orientation, id, controller, rotation};
      if (kms_plane_rotation(fd, &candidate))
        display = candidate;
    }
  }
  drmModeFreePlaneResources(resources);
  return !planes.empty() && prop_fb && prop_crtc && prop_x && prop_y;
}

bool KmsCursor::plane_state(uint32_t plane, uint64_t &fb, uint64_t &plane_crtc,
                            int32_t &x, int32_t &y) {
  drmModeObjectProperties *props =
      drmModeObjectGetProperties(fd, plane, DRM_MODE_OBJECT_PLANE);
  if (!props)
    return false;
  fb = plane_crtc = 0;
  x = y = 0;
  for (uint32_t p = 0; p < props->count_props; ++p) {
    const uint64_t value = props->prop_values[p];
    if (props->props[p] == prop_fb)
      fb = value;
    else if (props->props[p] == prop_crtc)
      plane_crtc = value;
    else if (props->props[p] == prop_x)
      x = int32_t(value);
    else if (props->props[p] == prop_y)
      y = int32_t(value);
  }
  drmModeFreeObjectProperties(props);
  return true;
}

// The cursor plane gives its rectangle in CRTC coordinates. Both the
// rectangle and each pixel in it must undo the primary plane's turn and
// then its reflections before we draw on the captured framebuffer.
struct CursorRect {
  int x, y, width, height;

  constexpr CursorRect in_framebuffer(int w, int h, uint32_t rotation) const {
    CursorRect rect = *this;
    switch (rotation & DRM_MODE_ROTATE_MASK) {
    case DRM_MODE_ROTATE_90:
      rect = {w - y - height, x, height, width};
      break;
    case DRM_MODE_ROTATE_180:
      rect = {w - x - width, h - y - height, width, height};
      break;
    case DRM_MODE_ROTATE_270:
      rect = {y, h - x - width, height, width};
      break;
    }
    if (rotation & DRM_MODE_REFLECT_X)
      rect.x = w - rect.x - rect.width;
    if (rotation & DRM_MODE_REFLECT_Y)
      rect.y = h - rect.y - rect.height;
    return rect;
  }
};

static_assert([] {
  // A cursor partly off the top left extends past the bottom right after
  // a half turn. Its first pixel becomes its last.
  constexpr CursorRect cursor{-2, -1, 8, 6}, pixel{0, 0, 1, 1};
  auto rect = cursor.in_framebuffer(100, 50, DRM_MODE_ROTATE_180);
  auto corner = pixel.in_framebuffer(rect.width, rect.height, DRM_MODE_ROTATE_180);
  if (rect.x != 94 || rect.y != 45 || corner.x != 7 || corner.y != 5)
    return false;
  rect = cursor.in_framebuffer(100, 50, DRM_MODE_ROTATE_90 | DRM_MODE_REFLECT_X);
  return rect.x == -1 && rect.y == -2 && rect.width == 6 && rect.height == 8;
}());

int KmsCursor::fetch_image(const KmsCapture &capture, uint32_t rotation) {
  drmtap_cursor_info fetched = {};
  int ret = capture.lib->get_cursor(capture.ctx, &fetched);
  if (ret >= 0) {
    image = fetched;
    image.pixels = nullptr;
    image_rotation = rotation;
    if (fetched.visible && fetched.pixels) {
      const int width = int(fetched.width), height = int(fetched.height);
      const auto size = CursorRect{0, 0, width, height}.in_framebuffer(
          capture.width, capture.height, rotation);
      pixels.resize(size_t(width) * height);
      for (int y = 0; y < height; ++y) {
        for (int x = 0; x < width; ++x) {
          const auto pixel = CursorRect{x, y, 1, 1}.in_framebuffer(
              size.width, size.height, rotation);
          pixels[size_t(pixel.y) * size.width + pixel.x] =
              fetched.pixels[size_t(y) * width + x];
        }
      }
    } else {
      image.visible = 0;
    }
  }
  capture.lib->cursor_release(capture.ctx, &fetched);
  return ret;
}

bool KmsCursor::same_planes(uint32_t desktop_fb) {
  return same_desktop(desktop_fb) && same_cursor();
}

bool KmsCursor::same_desktop(uint32_t desktop_fb) {
  return shown_desktop() == desktop_fb;
}

std::optional<uint32_t> KmsCursor::shown_desktop() {
  drmModeCrtc *screen = fd < 0 || !crtc ? nullptr : drmModeGetCrtc(fd, crtc);
  if (!screen)
    return std::nullopt;
  const uint32_t shown = screen->buffer_id;
  drmModeFreeCrtc(screen);
  return shown;
}

void KmsCursor::watch(uint32_t desktop_fb) {
  if (!watcher.joinable())
    watcher = std::thread(&KmsCursor::run_watch, this);
  {
    std::lock_guard<std::mutex> lock(watch_mutex);
    watched_fb = desktop_fb;
    flip_seen = false;
    flip_us = 0;
  }
  watch_changed.notify_one();
}

bool KmsCursor::flipped() {
  std::lock_guard<std::mutex> lock(watch_mutex);
  watched_fb = 0;
  return flip_seen;
}

uint64_t KmsCursor::flipped_us() {
  std::lock_guard<std::mutex> lock(watch_mutex);
  return flip_us;
}

bool KmsCursor::differs(const drmtap_cursor_info &next) {
  const bool same = next.visible == pictured.visible && next.x == pictured.x &&
                    next.y == pictured.y && image_fb == pictured_fb;
  pictured = next;
  pictured_fb = image_fb;
  return !same;
}

void KmsCursor::run_watch() {
  std::unique_lock<std::mutex> lock(watch_mutex);
  while (!closing) {
    if (!watched_fb || flip_seen) {
      watch_changed.wait(lock);
      continue;
    }
    const auto shown = shown_desktop();
    flip_seen = shown != watched_fb;
    // Without an answer, the next grab comes early, but nobody saw a flip.
    if (flip_seen && shown)
      flip_us = micros(std::chrono::steady_clock::now());
    if (!flip_seen)
      watch_changed.wait_for(lock, PLANE_POLL);
  }
}

bool KmsCursor::same_cursor() {
  uint64_t fb;
  int32_t x, y;
  return cursor_readable && cursor_state(fb, x, y) && fb == image_fb &&
         (!fb || (x == image.x && y == image.y));
}

bool KmsCursor::cursor_state(uint64_t &fb, int32_t &x, int32_t &y) {
  // Look at the last active plane first. A cursor can move to another
  // plane or disappear altogether.
  for (size_t i = 0; i < planes.size(); ++i) {
    uint64_t plane_crtc;
    if (!plane_state(planes[i], fb, plane_crtc, x, y))
      return false;
    if (fb && bound(plane_crtc)) {
      if (i)
        std::swap(planes[0], planes[i]);
      return true;
    }
  }
  fb = 0;
  return true;
}

int KmsCursor::read(const KmsCapture &capture, drmtap_cursor_info &out) {
  out = {};
  uint64_t fb = 0;
  int32_t x, y;
  const bool tracked = cursor_readable && cursor_state(fb, x, y);
  // A hidden cursor drops the kept image, so the next one shown is read
  // again even under the same framebuffer.
  if (tracked && !fb) {
    image_fb = 0;
    return 0;
  }
  const uint32_t rotation = capture.display.prop_rotation
      ? kms_plane_rotation(capture.lib->drm_fd(capture.ctx), &capture.display)
      : DRM_MODE_ROTATE_0;
  if (!rotation)
    return 0;
  const auto now = std::chrono::steady_clock::now();
  if (!tracked || fb != image_fb || rotation != image_rotation ||
      now - image_at >= CURSOR_REFRESH) {
    image_fb = 0;
    int ret = fetch_image(capture, rotation);
    if (ret < 0 || !image.visible)
      return ret;
    image_fb = tracked ? fb : 0;
    image_at = now;
  }
  if (tracked) {
    image.x = x;
    image.y = y;
  }
  const CursorRect cursor{image.x, image.y, int(image.width), int(image.height)};
  const auto rect = cursor.in_framebuffer(capture.width, capture.height, rotation);
  out.visible = 1;
  out.x = rect.x;
  out.y = rect.y;
  out.width = rect.width;
  out.height = rect.height;
  out.pixels = pixels.data();
  return 0;
}

extern "C" int kms_list_displays(const char *device, drmtap_display *out,
                                 int count) {
  const Drmtap *lib = drmtap();
  if (!lib)
    return -KMS_LIBRARY_UNAVAILABLE;
  drmtap_config config = {};
  config.device_path = device;
  drmtap_ctx *ctx = open_card(lib, config);
  if (!ctx)
    return -KMS_DEVICE_UNAVAILABLE;
  const int result = lib->list_displays(ctx, out, count);
  lib->close(ctx);
  return result < 0 ? -KMS_DEVICE_UNAVAILABLE : result;
}
