//! NV12 frames: a full-resolution Y plane followed by an interleaved U/V
//! plane at half resolution, in the layout an encoder reads. Colors convert
//! with the BT.601 limited-range integer approximation.

#[cfg(any(windows, test))]
pub mod pixels;

/// Where the planes of an NV12 frame are.
#[derive(Clone, Copy, Debug)]
pub struct Nv12Layout {
    pub width: usize,
    pub height: usize,
    pub y_stride: usize,
    pub uv_offset: usize,
    pub uv_stride: usize,
}

impl Nv12Layout {
    /// The planes one after the other, without a gap.
    #[cfg(not(target_os = "linux"))]
    pub fn packed((width, height): (usize, usize)) -> Self {
        Self {
            width,
            height,
            y_stride: width,
            uv_offset: width * height,
            uv_stride: width,
        }
    }

    /// The size of a frame buffer in this layout.
    pub fn buffer_len(&self) -> usize {
        self.uv_offset + self.uv_stride * self.height.div_ceil(2)
    }
}

fn clamp_byte(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

pub fn yuv_to_bgr(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let y = (i32::from(y) - 16).max(0);
    let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
    let blue = clamp_byte((298 * y + 516 * u + 128) >> 8);
    let green = clamp_byte((298 * y - 100 * u - 208 * v + 128) >> 8);
    let red = clamp_byte((298 * y + 409 * v + 128) >> 8);
    (blue, green, red)
}
