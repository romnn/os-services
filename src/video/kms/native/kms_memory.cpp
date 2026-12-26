// The scanout in memory, for a computer whose GPU has no encoder for it, as
// most virtual machines have none. The encoder is on the Rust side
// (software.rs).
//
// A copy of the picture stays here, and a read takes only the rows that
// differ. So a screen that does not change costs no more than a comparison,
// and the Rust side learns that there is nothing to encode.

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <string>
#include <utility>
#include <vector>

extern "C" {
#include <drm_fourcc.h>
#include <virtgpu_drm.h>
#include <xf86drm.h>
}

#include "kms_capture.h"

#define LOG_MODULE "KMSMEM"
#include "log.h"

namespace {

// Whether every framebuffer of the device is plain memory. A device that
// cannot draw has no other. The GPU of a virtual machine that draws on the
// host leaves its pictures there.
bool shows_plain_memory(const KmsCapture &capture, const char *device) {
  if (!capture.lib->render_node(capture.ctx))
    return true;
  const int fd = open(device, O_RDWR | O_CLOEXEC);
  if (fd < 0)
    return false;
  bool plain = false;
  if (drmVersion *version = drmGetVersion(fd)) {
    uint64_t draws = 0;
    drm_virtgpu_getparam query = {};
    query.param = VIRTGPU_PARAM_3D_FEATURES;
    query.value = uint64_t(uintptr_t(&draws));
    plain = strcmp(version->name, "virtio_gpu") == 0 &&
            drmIoctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &query) == 0 && !draws;
    drmFreeVersion(version);
  }
  close(fd);
  return plain;
}

// The framebuffers of the display in the memory of this process. To map one
// for each read would take longer than to read it.
class Mappings {
 public:
  Mappings() = default;
  Mappings(const Mappings &) = delete;
  Mappings &operator=(const Mappings &) = delete;
  ~Mappings() { clear(); }

  // The pixels of a framebuffer; nullptr when the CPU cannot map it.
  const uint8_t *find(const drmtap_dmabuf_desc &desc) {
    // A mapping keeps its buffer alive, so no other buffer gets its inode.
    struct stat file = {};
    if (fstat(desc.dma_buf_fd, &file) != 0)
      return nullptr;
    const size_t size = desc.offsets[0] + size_t(desc.pitches[0]) * desc.height;
    for (const Mapping &mapping : mappings) {
      if (mapping.inode == file.st_ino && mapping.size == size)
        return mapping.data + desc.offsets[0];
    }
    void *data = mmap(nullptr, size, PROT_READ, MAP_SHARED, desc.dma_buf_fd, 0);
    if (data == MAP_FAILED)
      return nullptr;
    if (mappings.size() >= MOST)
      clear();
    mappings.push_back({file.st_ino, static_cast<uint8_t *>(data), size});
    return mappings.back().data + desc.offsets[0];
  }

 private:
  // More than a compositor shows in turn.
  static constexpr size_t MOST = 4;

  struct Mapping {
    ino_t inode;
    uint8_t *data;
    size_t size;
  };

  void clear() {
    for (const Mapping &mapping : mappings)
      munmap(mapping.data, mapping.size);
    mappings.clear();
  }

  std::vector<Mapping> mappings;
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

  // Takes what differs in `frame` and in `new_cursor`. Returns 1 when
  // something did, as for the first frame, 0 when nothing did, and -1 for a
  // format that nothing here reads.
  int update(const drmtap_frame_info &frame,
             const drmtap_cursor_info &new_cursor) {
    uncover();
    const int changed = take_rows(frame);
    const bool moved = take_cursor(new_cursor);
    // The rows below the cursor, to put back before the next comparison.
    left = std::clamp(cursor.x, 0, width);
    right = std::clamp(cursor.x + int(cursor.width), left, width);
    top = std::clamp(cursor.y, 0, height);
    bottom = std::clamp(cursor.y + int(cursor.height), top, height);
    covered.resize(size_t(right - left) * 4 * (bottom - top));
    for (int y = top; y < bottom; ++y)
      memcpy(covered_row(y), pixel_row(y), row_size());
    draw_cursor(pixels.data(), width, height, cursor);
    const bool first = std::exchange(empty, false);
    return changed ? changed : moved || first;
  }

 private:
  size_t row_size() const { return size_t(right - left) * 4; }
  uint8_t *pixel_row(int y) {
    return pixels.data() + (size_t(y) * width + left) * 4;
  }
  uint8_t *covered_row(int y) { return covered.data() + (y - top) * row_size(); }

  void uncover() {
    for (int y = top; y < bottom; ++y)
      memcpy(pixel_row(y), covered_row(y), row_size());
  }

  int take_rows(const drmtap_frame_info &frame) {
    const size_t row = size_t(width) * 4;
    auto from = static_cast<const uint8_t *>(frame.data);
    size_t stride = frame.stride;
    if (frame.format != DRM_FORMAT_XRGB8888 &&
        frame.format != DRM_FORMAT_ARGB8888) {
      converted.resize(pixels.size());
      if (!copy_xrgb_rows(frame, converted.data()))
        return -1;
      from = converted.data();
      stride = row;
    }
    int changed = 0;
    uint8_t *to = pixels.data();
    for (int y = 0; y < height; ++y, from += stride, to += row) {
      if (memcmp(to, from, row) != 0) {
        memcpy(to, from, row);
        changed = 1;
      }
    }
    return changed;
  }

  // Keeps a copy of the cursor, and tells whether it is another one.
  bool take_cursor(const drmtap_cursor_info &next) {
    const bool visible = next.visible && next.pixels;
    const size_t count = visible ? size_t(next.width) * next.height : 0;
    const bool same =
        next.x == cursor.x && next.y == cursor.y &&
        next.width == cursor.width && image.size() == count &&
        std::equal(image.begin(), image.end(), next.pixels);
    if (same || (!visible && image.empty()))
      return false;
    cursor = next;
    if (!visible)
      cursor = {};
    image.assign(next.pixels, next.pixels + count);
    cursor.pixels = image.data();
    return true;
  }

  int width = 0, height = 0;
  std::vector<uint8_t> pixels;
  // No frame was taken yet.
  bool empty = true;
  // Room for a framebuffer of another format.
  std::vector<uint8_t> converted;
  drmtap_cursor_info cursor = {};
  std::vector<uint32_t> image;
  // What the cursor covers, and where.
  int left = 0, right = 0, top = 0, bottom = 0;
  std::vector<uint8_t> covered;
};

struct KmsMemory {
  KmsCapture capture;
  KmsCursor cursor;
  bool plain = false;
  // Set once a framebuffer is not plain memory. libdrmtap then reads each one,
  // back through the GPU where that is needed.
  bool read_by_library = false;
  Mappings mappings;
  Picture picture;

  // Grabs what the display shows, with its pixels in `frame.data`, or returns
  // the error of libdrmtap.
  int grab(drmtap_frame_info &frame) {
    const Drmtap *lib = capture.lib;
    if (!read_by_library) {
      drmtap_dmabuf_desc desc = {};
      const int ret = lib->grab_desc(capture.ctx, &desc, &frame);
      // The helper can send some framebuffers only as pixels.
      if (ret < 0 && ret != -ENOTSUP)
        return ret;
      const bool linear =
          desc.modifier == DRM_FORMAT_MOD_LINEAR ||
          (desc.modifier == DRM_FORMAT_MOD_INVALID && plain);
      const uint8_t *data =
          ret == 0 && linear ? mappings.find(desc) : nullptr;
      if (data) {
        frame.data = const_cast<uint8_t *>(data);
        return 0;
      }
      if (ret == 0)
        lib->frame_release(capture.ctx, &frame);
      read_by_library = true;
    }
    return lib->grab_mapped(capture.ctx, &frame);
  }
};

} // namespace

extern "C" {

// Opens the scanout behind `connector_id` of `device` and gives its size. On
// failure returns nullptr and stores why in `failure` (a KmsOpenFailure).
void *kms_memory_open(const char *device, uint32_t connector_id,
                      int32_t *width, int32_t *height, int32_t *failure) {
  auto self = new KmsMemory();
  KmsCapture &capture = self->capture;
  *failure = capture.open_display(device, connector_id);
  if (*failure == KMS_OPENED) {
    self->plain = shows_plain_memory(capture, device);
    self->cursor.open(device, capture.crtc_id);
    drmtap_frame_info frame = {};
    const int ret = self->grab(frame);
    if (ret < 0) {
      log_drmtap_error(capture.lib, capture.ctx, "drmtap grab failed");
      *failure = ret == -ENODEV   ? KMS_NO_SCANOUT
                 : ret == -EACCES ? KMS_HELPER_UNAVAILABLE
                                  : KMS_PIPELINE_FAILED;
    } else {
      if (std::min(frame.width, frame.height) < MIN_SCANOUT_SIDE)
        *failure = KMS_NO_SCANOUT;
      capture.width = int(frame.width);
      capture.height = int(frame.height);
      self->picture.resize(capture.width, capture.height);
      capture.lib->frame_release(capture.ctx, &frame);
    }
  }
  if (*failure != KMS_OPENED) {
    delete self;
    return nullptr;
  }
  *width = capture.width;
  *height = capture.height;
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
  if (self->grab(frame) < 0) {
    log_drmtap_error(capture.lib, capture.ctx, "drmtap grab failed");
    return KMS_PULL_GRAB_FAILED;
  }
  // A cursor that cannot be read is left out.
  drmtap_cursor_info cursor = {};
  if (self->cursor.read(capture, cursor) < 0)
    cursor = {};
  int32_t pull = KMS_PULL_SCANOUT_CHANGED;
  if (int(frame.width) == capture.width && int(frame.height) == capture.height) {
    const int changed = self->picture.update(frame, cursor);
    pull = changed > 0    ? KMS_PULL_ENCODED
           : changed == 0 ? KMS_PULL_IDLE
                          : KMS_PULL_GRAB_FAILED;
    if (changed < 0)
      LOG_ERROR("scanout format " + std::to_string(frame.format) +
                " is not one that is read");
  }
  capture.lib->frame_release(capture.ctx, &frame);
  *pixels = self->picture.data();
  return pull;
}

// Reads the current scanout into `out` (KmsCapture::snapshot), with the
// cursor when `pointer` is not 0.
int32_t kms_memory_snapshot(void *handle, uint8_t *out, size_t len,
                            int32_t pointer) {
  auto self = static_cast<KmsMemory *>(handle);
  drmtap_cursor_info cursor = {};
  if (pointer && self->cursor.read(self->capture, cursor) < 0)
    cursor = {};
  return self->capture.snapshot(out, len, cursor);
}

void kms_memory_close(void *handle) { delete static_cast<KmsMemory *>(handle); }

} // extern "C"
