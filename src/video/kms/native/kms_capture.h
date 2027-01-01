// The scanout capture that both KMS encoders share: libdrmtap loading, the
// open and first grab of a display, the pacing of grabs, and the detection
// of a changed display configuration or tiling modifier.
//
// The privilege lives outside this process: libdrmtap spawns its
// drmtap-helper, which carries CAP_SYS_ADMIN, reads the framebuffer handle
// and hands the dma-buf over SCM_RIGHTS. This process needs only a render
// node, so the sender runs as an ordinary user. libdrmtap is loaded at run
// time so the sender starts, and says what is missing, on a machine without
// it.

#pragma once

#include <stddef.h>
#include <stdint.h>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <optional>
#include <thread>
#include <vector>

#include "drmtap.h"

// Why an open failed, reported through the encoders' new_encoder functions
// so the caller can act on the cause rather than guess it: only a missing
// scanout is worth waiting for, only a missing encoder is worth a codec
// fallback, and only a missing helper is something an install fixes. The
// Rust side mirrors these values (KmsFailure in src/video/kms/capture.rs).
enum KmsOpenFailure : int32_t {
  KMS_OPENED = 0,
  // libdrmtap is not loadable, or not the version this was built against.
  KMS_LIBRARY_UNAVAILABLE = 1,
  // The DRM device would not open.
  KMS_DEVICE_UNAVAILABLE = 2,
  // drmtap-helper is missing, or this account may not run it.
  KMS_HELPER_UNAVAILABLE = 3,
  // No live framebuffer of a desktop: the display is off, re-plugging, or
  // between two modes.
  KMS_NO_SCANOUT = 4,
  // The encoder cannot take the scanout: its format, its size, or that the
  // driver hands it to nobody.
  KMS_FORMAT_UNSUPPORTED = 5,
  // The GPU has no such encoder, or it would not open.
  KMS_ENCODER_UNAVAILABLE = 6,
  // The grab, hardware context or filter graph failed.
  KMS_PIPELINE_FAILED = 7,
  // This account may not open the GPU's render node.
  KMS_RENDER_NODE_DENIED = 8,
};

// What one pull of a pipeline did, as the encoders' next functions report
// it. Negative values are failures.
enum KmsPull : int32_t {
  KMS_PULL_ENCODED = 0,
  KMS_PULL_IDLE = 1,
  // The scanout has another size or layout, or is gone; rebuild the pipeline
  // for the next one.
  KMS_PULL_SCANOUT_CHANGED = 2,
  // The driver refused a new rate for the running encoder; build a new
  // encoder at that rate.
  KMS_PULL_RATE_REJECTED = 3,
  KMS_PULL_GRAB_FAILED = -1,
};

typedef void (*KmsPacketCallback)(const uint8_t *data, int32_t len,
                                  int32_t key, uint64_t pts_us,
                                  const void *obj);

// The clock of the captures, CLOCK_MONOTONIC, in microseconds.
inline uint64_t micros(std::chrono::steady_clock::time_point at) {
  return std::chrono::duration_cast<std::chrono::microseconds>(at.time_since_epoch()).count();
}

// When the changes were noticed that a picture shows, or 0 without one: of the
// desktop, and of the cursor alone.
// The Rust side mirrors it (Changes in capture.rs).
struct KmsChanges {
  uint64_t desktop_us = 0;
  uint64_t cursor_us = 0;
};

// Tells of each picture before it is encoded, and lets the direct capture omit its
// cursor plane.
// An empty sample leaves ownership with the picture, where the compositor may draw
// it.
struct KmsCursorFilter {
  bool (*omit)(void *, uint64_t, KmsChanges, int32_t, int32_t, const uint32_t *);
  void *context;

  drmtap_cursor_info for_picture(uint64_t pts, KmsChanges changes,
                                 drmtap_cursor_info cursor) const {
    if (!omit)
      return cursor;
    const bool readable = cursor.visible && cursor.pixels && cursor.width &&
                          cursor.height && cursor.width <= 1024 && cursor.height <= 1024;
    const bool omitted = omit(context, pts, changes, cursor.width, cursor.height,
                              readable ? cursor.pixels : nullptr);
    return omitted ? drmtap_cursor_info{} : cursor;
  }
};

void log_av_error(const char *operation, int error);

// libdrmtap entry points, resolved once from libdrmtap.so.0.
struct Drmtap {
  void *handle = nullptr;
  drmtap_ctx *(*open)(const drmtap_config *) = nullptr;
  void (*close)(drmtap_ctx *) = nullptr;
  int (*list_displays)(drmtap_ctx *, drmtap_display *, int) = nullptr;
  int (*displays_changed)(drmtap_ctx *) = nullptr;
  int (*grab_desc)(drmtap_ctx *, drmtap_dmabuf_desc *, drmtap_frame_info *) =
      nullptr;
  int (*grab_mapped)(drmtap_ctx *, drmtap_frame_info *) = nullptr;
  void (*frame_release)(drmtap_ctx *, drmtap_frame_info *) = nullptr;
  int (*get_cursor)(drmtap_ctx *, drmtap_cursor_info *) = nullptr;
  void (*cursor_release)(drmtap_ctx *, drmtap_cursor_info *) = nullptr;
  const char *(*error)(drmtap_ctx *) = nullptr;
  int (*drm_fd)(drmtap_ctx *) = nullptr;
  const char *(*render_node)(drmtap_ctx *) = nullptr;
};

// The loaded library, or nullptr when it is missing or of another version.
const Drmtap *drmtap();

void log_drmtap_error(const Drmtap *lib, drmtap_ctx *ctx, const char *what);

// Copies the rows of a mapped grab into `out` as XRGB8888, width * 4 bytes a
// row; alpha is not used. libdrmtap gives the deeper formats as XRGB8888
// itself. False for another format.
bool copy_xrgb_rows(const drmtap_frame_info &frame, uint8_t *out);
// Draws a visible cursor over `out`, `width` x `height` XRGB8888 pixels, as
// the stream draws it: the image is premultiplied ARGB8888, and x and y are
// its top left corner.
void draw_cursor(uint8_t *out, int width, int height,
                 const drmtap_cursor_info &cursor);

// A cursor on a copy of the X screen: premultiplied ARGB pixels, with their size
// and place in the pixels of the picture. The Rust side mirrors it (RawCursor in
// src/video/kms/x11.rs).
struct X11Cursor {
  int32_t x;
  int32_t y;
  uint32_t width;
  uint32_t height;
  const uint32_t *pixels;
};

// `cursor` as the encoders draw it; one that is not shown for null.
inline drmtap_cursor_info shown_cursor(const X11Cursor *cursor) {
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
  return shown;
}

// The shortest side, in pixels, of a scanout that counts as a desktop. KWin
// has a 32x32 framebuffer on the primary plane while it sets a mode, and the
// desktop's framebuffer follows it.
constexpr uint32_t MIN_SCANOUT_SIDE = 128;

// What the first grab of a display, with the result `ret`, says about it:
// KMS_OPENED for the frame of a desktop, and otherwise why there is none.
KmsOpenFailure check_first_grab(int ret, const drmtap_frame_info &frame);

// One grabbed scanout, held from the grab until KmsCapture::release.
struct KmsFrame {
  drmtap_dmabuf_desc desc = {};
  drmtap_frame_info info = {};
};

class KmsCursor;

// The connector's fixed panel orientation and the property IDs needed to
// follow the primary plane's rotation. The Rust side mirrors this in refresh.rs.
struct Crtc {
  uint32_t id, panel_orientation, primary, prop_crtc, prop_rotation;
};

// A capture of one display. The geometry and fourcc describe the pipeline
// at open; the modifier describes the latest grab.
struct KmsCapture {
  enum class Formats { Fixed, PackedRgb };

  const Drmtap *lib = nullptr;
  drmtap_ctx *ctx = nullptr;
  // The CRTC behind the selected connector. Its ID is zero when
  // libdrmtap chose the display.
  Crtc display = {};
  int width = 0;
  int height = 0;
  uint32_t fourcc = 0;
  uint64_t modifier = 0;
  // The modifier the pipeline was built with. While frames carry another, a
  // failed import rebuilds the pipeline.
  uint64_t opened_modifier = 0;
  // Desktop framebuffer from the last successful grab, or 0 before it.
  uint32_t last_fb = 0;
  std::chrono::steady_clock::time_point next_frame;
  // When the last framebuffer change ended a wait.
  std::chrono::steady_clock::time_point last_flip;
  std::chrono::microseconds period{0};
  // When the schedule of the KVM wants the next grab, and how long that grab
  // may wait for a new picture. Without one, the grabs keep `period`.
  struct Slot {
    std::chrono::steady_clock::time_point at;
    std::chrono::microseconds window;
  };
  std::optional<Slot> slot;
  // The last grab in a slot.
  std::chrono::steady_clock::time_point slot_grab;

  KmsCapture() = default;
  KmsCapture(const KmsCapture &) = delete;
  KmsCapture &operator=(const KmsCapture &) = delete;
  ~KmsCapture() { close(); }

  // Opens a capture on `device`, of the CRTC behind `connector_id` when it
  // is not 0, without a grab.
  KmsOpenFailure open_display(const char *device, uint32_t connector_id);
  // Opens a capture as open_display does, and grabs the first frame into
  // `first`. The first grab must succeed, with a frame of MIN_SCANOUT_SIDE or
  // more a side, for the display to count as capturable; a smaller frame is
  // KMS_NO_SCANOUT. The first grab is also where libdrmtap first runs the
  // helper, so a helper this account cannot use surfaces here rather than at
  // open.
  KmsOpenFailure open(const char *device, uint32_t connector_id,
                      KmsFrame &first);
  void close();
  // Takes the geometry, format and modifier of `desc` as the pipeline's.
  void adopt(const drmtap_dmabuf_desc &desc);
  // Grabs are paced at `fps`, starting now.
  void start_pacing(int fps);
  // A new rate takes effect at once: a frame due after one period of the
  // new rate comes at that period.
  void set_pacing(int fps);
  // Sleeps until the next frame is due, one period after the last. With a
  // cursor, the next is due a little sooner, and the wait goes on until
  // the display shows a new framebuffer or cursor, or until the picture is
  // due anyway. With a slot, waits for it instead. False when there is
  // nothing to grab: nothing changed for `longest`, or the slot has no new
  // picture, or it comes sooner than the frame rate allows.
  bool wait_for_frame(KmsCursor *cursor = nullptr,
                      std::chrono::microseconds longest = {});
  // Grabs the current scanout. Returns KMS_PULL_ENCODED with `frame` held,
  // or, with nothing held, the pull to report: KMS_PULL_SCANOUT_CHANGED for
  // a new display configuration and KMS_PULL_GRAB_FAILED for a failed grab.
  // EGL can import packed RGB frames by their individual formats.
  int32_t grab(KmsFrame &frame, Formats formats = Formats::Fixed);
  void release(KmsFrame &frame);
  // Reads the current scanout into `out`, which holds `len` bytes, as
  // XRGB8888 rows of width * 4 bytes, with `cursor` drawn on top when it is
  // visible. libdrmtap maps the scanout through its helper, makes a tiled one
  // linear and a 10-bit one 8-bit. Returns 0, or -1 with the reason logged.
  int32_t snapshot(uint8_t *out, size_t len, const drmtap_cursor_info &cursor);
  // The next wait_for_frame waits `delay_us` for its slot.
  void set_slot(uint32_t delay_us, uint32_t window_us);
  // Borrows the file descriptor for the CRTC behind this capture.
  int crtc(Crtc *out) const {
    *out = display;
    return lib->drm_fd(ctx);
  }
  // The last grab carries another modifier than the pipeline was built
  // with.
  bool other_modifier() const { return modifier != opened_modifier; }

 private:
  // How long the grab of an unchanged framebuffer waits.
  std::chrono::microseconds
  unchanged_wait(std::chrono::steady_clock::time_point now) const;
  bool wait_for_slot(KmsCursor *cursor);
};

// The hardware cursor of a capture, read cheaply. libdrmtap reads the cursor
// through its helper, which copies the whole image from the cursor buffer on
// each call; on a GPU whose cursor buffer is in video memory that costs
// milliseconds. The cursor plane's properties need no privilege, so they give
// the framebuffer and position on every read, and the image comes through
// libdrmtap when the framebuffer changes, when the cursor shows again after
// it was hidden, and at least every CURSOR_REFRESH while it shows. A
// framebuffer ID names a buffer, not its contents: a compositor can draw a
// new cursor image into the buffer it shows, and only the refresh sees that.
class KmsCursor {
 public:
  // The longest a cursor image that changed in place shows stale. A refresh
  // costs one helper read: 8 ms on an RTX 3060, so about 3% of the frame
  // time at this interval.
  static constexpr std::chrono::milliseconds CURSOR_REFRESH{250};

  KmsCursor() = default;
  KmsCursor(const KmsCursor &) = delete;
  KmsCursor &operator=(const KmsCursor &) = delete;
  ~KmsCursor();

  // Finds the primary and cursor planes of an open capture. With no CRTC
  // selected, the first visible cursor wins. On a driver without atomic
  // plane properties, every cursor read goes through libdrmtap.
  void open(KmsCapture &capture);
  // The cursor in framebuffer coordinates. `out.pixels` points into this
  // object and stays valid until the next read; `out` is not for
  // drmtap_cursor_release.
  int read(const KmsCapture &capture, drmtap_cursor_info &out);
  // The planes still show `desktop_fb` and the cursor of the last read. A
  // hint only: a compositor can also draw into the framebuffer it shows.
  bool same_planes(uint32_t desktop_fb);
  bool same_desktop(uint32_t desktop_fb);
  // Looks for a flip away from `desktop_fb` on a thread, until flipped()
  // ends the watch. A compositor cycles through a few framebuffers, so on a
  // fast display the ID of the last grab can be on screen again, with a new
  // picture, by the end of an encode.
  void watch(uint32_t desktop_fb);
  // Ends the watch, and tells if the display flipped during it, or can have.
  bool flipped();
  // When the last watch saw the display flip, or 0 if it saw no flip.
  uint64_t flipped_us();
  // Whether the cursor just read, which a picture shows, differs from the one of the
  // picture before.
  bool differs(const drmtap_cursor_info &next);

 private:
  void run_watch();
  bool bound(uint64_t plane_crtc) const;
  bool load_planes(Crtc &display);
  bool same_cursor();
  // The framebuffer on the display. None when the kernel does not tell.
  std::optional<uint32_t> shown_desktop();
  // False on a query failure. A successful read with fb == 0 means hidden.
  bool cursor_state(uint64_t &fb, int32_t &x, int32_t &y);
  // The framebuffer, CRTC and position of `plane`.
  bool plane_state(uint32_t plane, uint64_t &fb, uint64_t &plane_crtc,
                   int32_t &x, int32_t &y);
  int fetch_image(const KmsCapture &capture, uint32_t rotation);

  std::thread watcher;
  std::mutex watch_mutex;
  std::condition_variable watch_changed;
  // The framebuffer under watch, or 0 for none.
  uint32_t watched_fb = 0;
  bool flip_seen = false;
  uint64_t flip_us = 0;
  bool closing = false;

  // Borrowed from the capture, which has to live longer: the thread reads it
  // too.
  int fd = -1;
  // Whether the planes tell of the cursor. The desktop's framebuffer is known
  // without that.
  bool cursor_readable = false;
  uint32_t crtc = 0;
  // Every cursor plane of the device; the one last bound to the CRTC first.
  std::vector<uint32_t> planes;
  uint32_t prop_fb = 0, prop_crtc = 0, prop_x = 0, prop_y = 0;
  // The cursor image is cached in framebuffer order, but movement is
  // detected in the original CRTC coordinates. A zero ID means no cache.
  uint64_t image_fb = 0;
  uint32_t image_rotation = 0;
  std::chrono::steady_clock::time_point image_at;
  drmtap_cursor_info image = {};
  // The cursor of the last picture, for differs().
  uint64_t pictured_fb = 0;
  drmtap_cursor_info pictured = {};
  std::vector<uint32_t> pixels;
};

// Fits `width x height` into `max_width x max_height`, preserving shape, with
// even dimensions and without enlarging.
inline void fit_size(int width, int height, int max_width, int max_height,
                     int &out_width, int &out_height) {
  if (max_width <= 0 || max_height <= 0 ||
      (width <= max_width && height <= max_height)) {
    out_width = std::max(2, width & ~1);
    out_height = std::max(2, height & ~1);
    return;
  }
  if (int64_t(max_width) * height <= int64_t(max_height) * width) {
    out_width = std::max(2, max_width & ~1);
    out_height = std::max(2, int(int64_t(height) * max_width / width) & ~1);
  } else {
    out_width = std::max(2, int(int64_t(width) * max_height / height) & ~1);
    out_height = std::max(2, max_height & ~1);
  }
}
