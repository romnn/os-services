// The scanout in memory, for a computer whose GPU has no encoder for it, as
// most virtual machines have none. The encoder is on the Rust side
// (software.rs).
//
// A copy of the picture stays here, and a read takes only the rows that
// differ. So a screen that does not change costs no more than a comparison,
// and the Rust side learns that there is nothing to encode.

#include <errno.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>

#include <algorithm>
#include <string>
#include <utility>
#include <vector>

extern "C" {
#include <drm_fourcc.h>
#include <virtgpu_drm.h>
#include <xf86drm.h>
#include <xf86drmMode.h>
}

#include "kms_capture.h"

#define LOG_MODULE "KMSMEM"
#include "log.h"

namespace {

// The largest picture that OpenH264 encodes, either way up.
constexpr int MOST_LONG_SIDE = 3840;
constexpr int MOST_SHORT_SIDE = 2160;
// The largest cursor that the captures draw.
constexpr uint32_t MOST_CURSOR_SIDE = 1024;

// Whether the framebuffers of the device are plain memory. A device that
// cannot draw has no others. The GPU of a virtual machine that draws on the
// host leaves its pictures there.
bool shows_plain_memory(const KmsCapture &capture) {
  if (!capture.lib->render_node(capture.ctx))
    return true;
  const int fd = capture.lib->drm_fd(capture.ctx);
  drmVersion *version = drmGetVersion(fd);
  const bool virtio = version && strcmp(version->name, "virtio_gpu") == 0;
  drmFreeVersion(version);
  uint64_t draws = 0;
  drm_virtgpu_getparam query = {};
  query.param = VIRTGPU_PARAM_3D_FEATURES;
  query.value = uint64_t(uintptr_t(&draws));
  return virtio && drmIoctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &query) == 0 &&
         !draws;
}

bool is_xrgb(uint32_t format) {
  return format == DRM_FORMAT_XRGB8888 || format == DRM_FORMAT_ARGB8888;
}

// Rows of XRGB8888 pixels.
struct Rows {
  const uint8_t *data;
  size_t stride;
};

// The framebuffers of the display in the memory of this process. To map one
// for each read would take longer than to read it.
class Mappings {
 public:
  Mappings() = default;
  Mappings(const Mappings &) = delete;
  Mappings &operator=(const Mappings &) = delete;
  ~Mappings() { clear(); }

  // The rows of a framebuffer in plain memory. Without data when they need
  // more than a look at that memory, or it cannot be mapped.
  Rows find(const drmtap_dmabuf_desc &desc) {
    const bool linear = desc.modifier == DRM_FORMAT_MOD_LINEAR ||
                        desc.modifier == DRM_FORMAT_MOD_INVALID;
    struct stat file = {};
    if (!linear || !is_xrgb(desc.format) || desc.num_planes > 1 ||
        desc.hdr_eotf != DRMTAP_EOTF_SDR ||
        fstat(desc.dma_buf_fd, &file) != 0)
      return {};
    const size_t end =
        desc.offsets[0] + size_t(desc.pitches[0]) * desc.height;
    if (file.st_size < 0 || end > size_t(file.st_size))
      return {};
    const uint8_t *data = map(desc.dma_buf_fd, file.st_ino, file.st_size);
    if (!data)
      return {};
    return {data + desc.offsets[0], desc.pitches[0]};
  }

  void clear() {
    for (const Mapping &mapping : mappings)
      munmap(mapping.data, mapping.size);
    mappings.clear();
  }

 private:
  // More than a compositor shows in turn.
  static constexpr size_t MOST = 4;

  struct Mapping {
    ino_t inode;
    void *data;
    size_t size;
  };

  const uint8_t *map(int fd, ino_t inode, size_t size) {
    // A mapping keeps its buffer alive, so no other buffer gets its inode.
    for (const Mapping &mapping : mappings) {
      if (mapping.inode == inode)
        return static_cast<const uint8_t *>(mapping.data);
    }
    void *data = mmap(nullptr, size, PROT_READ, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED)
      return nullptr;
    if (mappings.size() >= MOST)
      clear();
    mappings.push_back({inode, data, size});
    return static_cast<const uint8_t *>(data);
  }

  std::vector<Mapping> mappings;
};

// The properties of a display's planes. Another framebuffer, a cursor that
// moves and a new list of damage each change one of them, and so wake the
// capture early. The kernel sends no event for them. The pixels can also change
// without any of this, so the capture still reads on a timer.
class Planes {
 public:
  // Finds the planes that belong to `crtc` alone.
  void open(int device, uint32_t crtc) {
    fd = device;
    uint32_t crtc_bit = 0;
    if (drmModeRes *resources = drmModeGetResources(fd)) {
      for (int i = 0; i < resources->count_crtcs; ++i) {
        if (resources->crtcs[i] == crtc)
          crtc_bit = 1u << i;
      }
      drmModeFreeResources(resources);
    }
    drmModePlaneRes *listed = drmModeGetPlaneResources(fd);
    if (!listed)
      return;
    for (uint32_t i = 0; i < listed->count_planes; ++i) {
      drmModePlane *plane = drmModeGetPlane(fd, listed->planes[i]);
      if (plane && plane->possible_crtcs == crtc_bit)
        ids.push_back(plane->plane_id);
      drmModeFreePlane(plane);
    }
    drmModeFreePlaneResources(listed);
  }

  bool empty() const { return ids.empty(); }

  // Whether a property differs from the last call.
  bool changed() {
    std::vector<uint64_t> now;
    for (const uint32_t id : ids) {
      drmModeObjectProperties *properties =
          drmModeObjectGetProperties(fd, id, DRM_MODE_OBJECT_PLANE);
      if (!properties)
        continue;
      now.insert(now.end(), properties->prop_values,
                 properties->prop_values + properties->count_props);
      drmModeFreeObjectProperties(properties);
    }
    const bool changed = values != now;
    values = std::move(now);
    return changed;
  }

 private:
  int fd = -1;
  std::vector<uint32_t> ids;
  std::vector<uint64_t> values;
};

// XRGB8888 rows of width * 4 bytes with the cursor drawn on them.
class Picture {
 public:
  void resize(int new_width, int new_height) {
    width = new_width;
    height = new_height;
    pixels.assign(size_t(width) * height * 4, 0);
  }

  const uint8_t *data() const { return pixels.data(); }

  // Takes what differs in `rows` and in `next`, which has pixels or is empty.
  // Returns whether something did, as it does the first time.
  bool update(const Rows &rows, const drmtap_cursor_info &next) {
    uncover();
    const bool changed = take_rows(rows);
    const bool moved = take_cursor(next);
    cover();
    return std::exchange(empty, false) || changed || moved;
  }

 private:
  size_t row_size() const { return size_t(right - left) * 4; }
  uint8_t *pixel_row(int y) {
    return pixels.data() + (size_t(y) * width + left) * 4;
  }
  uint8_t *covered_row(int y) { return covered.data() + (y - top) * row_size(); }

  // Draws the cursor, and keeps what it covers for the next comparison.
  void cover() {
    left = std::clamp(cursor.x, 0, width);
    right = std::clamp(cursor.x + int(cursor.width), left, width);
    top = std::clamp(cursor.y, 0, height);
    bottom = std::clamp(cursor.y + int(cursor.height), top, height);
    covered.resize(row_size() * (bottom - top));
    if (covered.empty())
      return;
    for (int y = top; y < bottom; ++y)
      memcpy(covered_row(y), pixel_row(y), row_size());
    draw_cursor(pixels.data(), width, height, cursor);
  }

  void uncover() {
    if (covered.empty())
      return;
    for (int y = top; y < bottom; ++y)
      memcpy(pixel_row(y), covered_row(y), row_size());
  }

  bool take_rows(const Rows &rows) {
    const size_t size = size_t(width) * 4;
    bool changed = false;
    for (int y = 0; y < height; ++y) {
      const uint8_t *from = rows.data + y * rows.stride;
      uint8_t *to = pixels.data() + y * size;
      if (memcmp(to, from, size) != 0) {
        memcpy(to, from, size);
        changed = true;
      }
    }
    return changed;
  }

  // Keeps a copy of the cursor, and tells whether it is another one.
  bool take_cursor(const drmtap_cursor_info &next) {
    const size_t count = size_t(next.width) * next.height;
    if (next.x == cursor.x && next.y == cursor.y &&
        next.width == cursor.width && next.height == cursor.height &&
        (count == 0 || memcmp(image.data(), next.pixels, count * 4) == 0))
      return false;
    cursor = next;
    image.clear();
    if (count > 0)
      image.assign(next.pixels, next.pixels + count);
    cursor.pixels = image.data();
    return true;
  }

  int width = 0, height = 0;
  std::vector<uint8_t> pixels;
  // Nothing was taken yet.
  bool empty = true;
  drmtap_cursor_info cursor = {};
  std::vector<uint32_t> image;
  // What the cursor covers, and where.
  int left = 0, right = 0, top = 0, bottom = 0;
  std::vector<uint8_t> covered;
};

struct KmsMemory {
  KmsCapture capture;
  KmsCursor cursor;
  Planes planes;
  // Whether this file maps the framebuffers. If not, libdrmtap reads them, and
  // does what one needs that is not plain memory: it asks the GPU for the
  // pixels, and reduces them to 8 bits.
  bool maps = false;
  Mappings mappings;
  // Room for the rows of another format than XRGB8888.
  std::vector<uint8_t> converted;
  Picture picture;

  // Grabs what the display shows now. Returns 0 with `frame` held and its
  // pixels in `rows`, or an error, which the log has, with nothing held.
  int grab(drmtap_frame_info &frame, Rows &rows) {
    const Drmtap *lib = capture.lib;
    if (maps) {
      drmtap_dmabuf_desc desc = {};
      const int ret = lib->grab_desc(capture.ctx, &desc, &frame);
      if (ret == 0) {
        rows = mappings.find(desc);
        if (rows.data) {
          rows = cut(rows, frame);
          return 0;
        }
        lib->frame_release(capture.ctx, &frame);
      } else if (ret != -ENOTSUP) {
        log_drmtap_error(lib, capture.ctx, "drmtap grab failed");
        return ret;
      }
      maps = false;
      mappings.clear();
    }
    const int ret = lib->grab_mapped(capture.ctx, &frame);
    if (ret < 0) {
      log_drmtap_error(lib, capture.ctx, "drmtap mapped grab failed");
      return ret;
    }
    if (is_xrgb(frame.format)) {
      rows = cut({static_cast<const uint8_t *>(frame.data), frame.stride}, frame);
      return 0;
    }
    const KmsPlace place = capture.find(frame);
    const size_t stride = size_t(place.width) * 4;
    converted.resize(stride * place.height);
    rows = {converted.data(), stride};
    if (copy_xrgb_rows(frame, place, converted.data()))
      return 0;
    LOG_ERROR("scanout format " + std::to_string(frame.format) +
              " is not one that is read");
    lib->frame_release(capture.ctx, &frame);
    return -ENOTSUP;
  }

  // The rows of the picture in those of `frame`.
  Rows cut(const Rows &rows, const drmtap_frame_info &frame) const {
    const KmsPlace place = capture.find(frame);
    return {rows.data + place.y * rows.stride + place.x * 4, rows.stride};
  }

  // The cursor as the display shows it now; empty when it shows none, and
  // when it cannot be read or drawn.
  drmtap_cursor_info read_cursor() {
    drmtap_cursor_info read = {};
    if (cursor.read(capture, read) < 0 || !read.visible || !read.pixels ||
        read.width == 0 || read.width > MOST_CURSOR_SIDE || read.height == 0 ||
        read.height > MOST_CURSOR_SIDE)
      return {};
    return read;
  }

  KmsOpenFailure open(const char *device, uint32_t connector_id) {
    const KmsOpenFailure opened = capture.open_display(device, connector_id);
    if (opened != KMS_OPENED)
      return opened;
    maps = shows_plain_memory(capture);
    cursor.open(capture);
    // A GPU can still be drawing a framebuffer when the kernel names it. So the
    // planes are watched only on a card whose pictures the CPU should draw.
    if (maps)
      planes.open(capture.lib->drm_fd(capture.ctx), capture.crtc_id);
    drmtap_frame_info frame = {};
    Rows rows = {};
    const int ret = grab(frame, rows);
    capture.adopt(frame);
    const int width = capture.width, height = capture.height;
    const KmsOpenFailure grabbed = check_first_grab(ret, frame);
    if (ret == 0)
      capture.lib->frame_release(capture.ctx, &frame);
    if (grabbed != KMS_OPENED)
      return grabbed;
    if (std::max(width, height) > MOST_LONG_SIDE ||
        std::min(width, height) > MOST_SHORT_SIDE) {
      LOG_ERROR("the display is " + std::to_string(width) + "x" +
                std::to_string(height) +
                ", and the CPU encodes no more than 3840x2160");
      return KMS_FORMAT_UNSUPPORTED;
    }
    picture.resize(width, height);
    return KMS_OPENED;
  }
};

} // namespace

extern "C" {

// Opens the scanout behind `connector_id` of `device`, which an X server draws
// when `x11` is not 0, and gives the place of its picture and whether kms_memory_changed can tell of a change. On failure returns nullptr
// and stores why in `failure` (a KmsOpenFailure).
void *kms_memory_open(const char *device, uint32_t connector_id, int32_t x11,
                      KmsPlace *place, int32_t *watched, int32_t *failure) {
  auto self = new KmsMemory();
  self->capture.x11 = x11 != 0;
  *failure = self->open(device, connector_id);
  if (*failure != KMS_OPENED) {
    delete self;
    return nullptr;
  }
  *place = self->capture.place;
  *watched = !self->planes.empty();
  return self;
}

// Reads what the display shows now, with the cursor. Returns KMS_PULL_ENCODED
// when it differs from the last read, KMS_PULL_IDLE when it does not, and
// otherwise why there is no picture. `pixels` gets its XRGB8888 rows of
// width * 4 bytes, which stay valid until the next read.
int32_t kms_memory_read(void *handle, const uint8_t **pixels) {
  auto self = static_cast<KmsMemory *>(handle);
  KmsCapture &capture = self->capture;
  if (capture.lib->displays_changed(capture.ctx) != 0)
    return KMS_PULL_SCANOUT_CHANGED;
  drmtap_frame_info frame = {};
  Rows rows = {};
  if (self->grab(frame, rows) < 0)
    return KMS_PULL_GRAB_FAILED;
  int32_t pull = KMS_PULL_SCANOUT_CHANGED;
  if (capture.find(frame) == capture.place)
    pull = self->picture.update(rows, self->read_cursor()) ? KMS_PULL_ENCODED
                                                           : KMS_PULL_IDLE;
  capture.lib->frame_release(capture.ctx, &frame);
  *pixels = self->picture.data();
  return pull;
}

// Whether a property of the display's planes changed since the last call.
int32_t kms_memory_changed(void *handle) {
  return static_cast<KmsMemory *>(handle)->planes.changed();
}

// Reads the current scanout into `out` (KmsCapture::snapshot), with the
// cursor when `pointer` is not 0.
int32_t kms_memory_snapshot(void *handle, uint8_t *out, size_t len,
                            int32_t pointer) {
  auto self = static_cast<KmsMemory *>(handle);
  return self->capture.snapshot(
      out, len, pointer ? self->read_cursor() : drmtap_cursor_info{});
}

void kms_memory_close(void *handle) { delete static_cast<KmsMemory *>(handle); }

} // extern "C"
