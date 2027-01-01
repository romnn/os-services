//! Copies of an output in memory, for an encoder on the processor and for
//! snapshots.

use super::{Area, Screen};
use std::{
    error::Error,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    ptr, slice,
};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        render::{
            self, ConnectionExt as _, CreatePictureAux, PictOp, Picture, PictureWrapper,
            QueryPictFormatsReply, Transform,
        },
        shm::{self, ConnectionExt as _, SegWrapper},
        xproto::{ConnectionExt as _, Drawable, ImageFormat, PixmapWrapper, SubwindowMode},
    },
};

/// The depth of the root window whose pixels are XRGB8888.
const DEPTH: u8 = 24;
/// One in RENDER's numbers of 16.16 bits.
const ONE: render::Fixed = 1 << 16;

/// Room for a picture of the output, as XRGB8888 rows without a gap.
pub struct Memory {
    storage: Storage,
    size: (u32, u32),
    /// None when the picture is the output's area as it is.
    converted: Option<Converted>,
}

/// Without MIT-SHM 1.2 the server sends the pixels in its reply.
enum Storage {
    Shared(shm::Seg, Mapping),
    Reply(Vec<u8>),
}

/// The segment in the memory of this process.
struct Mapping {
    pixels: *mut u8,
    length: usize,
}

/// Where the server scales the area to the size of the picture, or brings another
/// depth to 24 bits, first.
#[derive(Clone, Copy)]
struct Converted {
    from: Picture,
    to: Picture,
    pixmap: Drawable,
}

impl Mapping {
    /// Maps the file, which has this length.
    fn new(file: BorrowedFd, length: usize) -> io::Result<Self> {
        // SAFETY: the mapping is a new one, and the kernel checks the rest.
        let pixels = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if pixels == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let pixels = pixels.cast();
        Ok(Self { pixels, length })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping came from mmap with this length and is used no more.
        unsafe { libc::munmap(self.pixels.cast(), self.length) };
    }
}

fn segment(
    screen: &Screen,
    size: (u32, u32),
) -> Result<(SegWrapper<&super::RustConnection>, Mapping), Box<dyn Error>> {
    let connection = &screen.connection;
    let id = connection.generate_id()?;
    let length = length(size);
    let reply = connection
        .shm_create_segment(id, length as u32, false)?
        .reply()?;
    let segment = SegWrapper::for_seg(connection, id);
    Ok((segment, Mapping::new(reply.shm_fd.as_fd(), length)?))
}

impl Memory {
    pub fn new(screen: &Screen, size: (u32, u32)) -> Result<Self, Box<dyn Error>> {
        let connection = &screen.connection;
        let area = screen.shown.area;
        let shared = if connection
            .extension_information(shm::X11_EXTENSION_NAME)?
            .is_some()
        {
            let version = connection.shm_query_version()?.reply()?;
            (version.major_version, version.minor_version) >= (1, 2)
        } else {
            false
        };
        // Keep the wrapper until the conversion is set up too, so that a
        // failed attempt gives the segment back to the server.
        let segment = if shared {
            Some(segment(screen, size)?)
        } else {
            None
        };
        let as_it_is = (area.width, area.height) == size && screen.root.root_depth == DEPTH;
        let converted = if as_it_is {
            None
        } else {
            Some(Converted::new(screen, size)?)
        };
        let storage = match segment {
            Some((segment, mapping)) => Storage::Shared(segment.into_seg(), mapping),
            None => Storage::Reply(Vec::new()),
        };
        Ok(Self {
            storage,
            size,
            converted,
        })
    }

    /// Two buffers for successive copies. Only one copy runs at a time,
    /// so both can read from the same pixmap when the server scales it.
    pub fn pair(screen: &Screen, size: (u32, u32)) -> Result<(Self, Self), Box<dyn Error>> {
        let first = Self::new(screen, size)?;
        let storage = match first.storage {
            Storage::Shared(..) => {
                let (segment, mapping) = segment(screen, size)?;
                Storage::Shared(segment.into_seg(), mapping)
            }
            Storage::Reply(_) => Storage::Reply(Vec::new()),
        };
        let second = Self { storage, ..first };
        Ok((first, second))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Copies what the output shows into the memory, and notes the pointer and
    /// cursor when `pointer` is true. False as `Screen::finish_copy` says.
    pub fn copy(&mut self, screen: &mut Screen, pointer: bool) -> Result<bool, Box<dyn Error>> {
        screen.start_copy()?;
        let connection = &screen.connection;
        let (width, height) = (self.size.0 as u16, self.size.1 as u16);
        let (from, x, y) = match &self.converted {
            None => {
                let Area { x, y, .. } = screen.shown.area;
                (screen.root.root, x as i16, y as i16)
            }
            Some(Converted { from, to, pixmap }) => {
                let none = x11rb::NONE;
                connection.render_composite(
                    PictOp::SRC,
                    *from,
                    none,
                    *to,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    width,
                    height,
                )?;
                (*pixmap, 0, 0)
            }
        };
        let format = ImageFormat::Z_PIXMAP;
        let copied = match &mut self.storage {
            Storage::Shared(segment, _) => connection
                .shm_get_image(from, x, y, width, height, !0, format.into(), *segment, 0)?
                .reply()
                .map(|reply| reply.size as usize),
            Storage::Reply(pixels) => connection
                .get_image(format, from, x, y, width, height, !0)?
                .reply()
                .map(|image| {
                    *pixels = image.data;
                    pixels.len()
                }),
        };
        // The server refuses a part that is no longer on the screen, and has told
        // before that the output changed.
        let shown = screen.finish_copy(false, pointer)?;
        if shown && copied? != length(self.size) {
            return Err("the X server did not send four bytes per pixel".into());
        }
        Ok(shown)
    }

    /// The last copy, which is this process's until the next one.
    pub fn pixels(&mut self) -> &mut [u8] {
        match &mut self.storage {
            // SAFETY: the mapping has this length and lives as long as `self`.
            // The server writes to it only in `copy`, which needs `self` too,
            // and has finished when that returns.
            Storage::Shared(_, mapping) => unsafe {
                slice::from_raw_parts_mut(mapping.pixels, mapping.length)
            },
            Storage::Reply(pixels) => pixels,
        }
    }
}

fn length((width, height): (u32, u32)) -> usize {
    width as usize * height as usize * 4
}

impl Converted {
    fn new(screen: &Screen, (width, height): (u32, u32)) -> Result<Self, Box<dyn Error>> {
        let (connection, root) = (&screen.connection, &screen.root);
        connection.render_query_version(0, 11)?.reply()?;
        let formats = connection.render_query_pict_formats()?.reply()?;
        let of_root = visual_format(&formats, screen.number, root.root_visual);
        let (of_root, xrgb) = of_root
            .zip(xrgb_format(&formats))
            .ok_or("RENDER does not know the pixels of the screen")?;

        // The windows of the desktop are children of the root window.
        let options = CreatePictureAux::new().subwindowmode(SubwindowMode::INCLUDE_INFERIORS);
        let from = connection.generate_id()?;
        connection
            .render_create_picture(from, root.root, of_root, &options)?
            .check()?;
        let from = PictureWrapper::for_picture(connection, from);
        let (transform, filter) = onto(screen.shown.area, (width, height));
        connection.render_set_picture_transform(from.picture(), transform)?;
        connection.render_set_picture_filter(from.picture(), filter, &[])?;

        let pixmap = connection.generate_id()?;
        connection
            .create_pixmap(DEPTH, pixmap, root.root, width as u16, height as u16)?
            .check()?;
        let pixmap = PixmapWrapper::for_pixmap(connection, pixmap);
        let to = connection.generate_id()?;
        connection
            .render_create_picture(to, pixmap.pixmap(), xrgb, &CreatePictureAux::new())?
            .check()?;
        Ok(Self {
            from: from.into_picture(),
            to,
            pixmap: pixmap.into_pixmap(),
        })
    }
}

/// Tells for each pixel of a picture of `width` x `height` where in `area` it is,
/// and the filter that gets its color.
///
/// The server has the whole screen to read from, so no pixel may be of another
/// output. Between pixels, bilinear takes the four around, and at the edge of an
/// enlarged picture these are not all of the area.
fn onto(area: Area, (width, height): (u32, u32)) -> (Transform, &'static [u8]) {
    // Rounded down, the last pixels stay in the area too.
    let scale = |area: u32, picture: u32| (area * ONE as u32 / picture) as render::Fixed;
    let transform = Transform {
        matrix11: scale(area.width, width),
        matrix13: area.x * ONE,
        matrix22: scale(area.height, height),
        matrix23: area.y * ONE,
        matrix33: ONE,
        ..Transform::default()
    };
    let enlarged = width > area.width || height > area.height;
    (transform, if enlarged { b"nearest" } else { b"bilinear" })
}

fn visual_format(
    formats: &QueryPictFormatsReply,
    screen: usize,
    visual: u32,
) -> Option<render::Pictformat> {
    let mut visuals = formats
        .screens
        .get(screen)?
        .depths
        .iter()
        .flat_map(|depth| &depth.visuals);
    Some(visuals.find(|known| known.visual == visual)?.format)
}

fn xrgb_format(formats: &QueryPictFormatsReply) -> Option<render::Pictformat> {
    let is_xrgb = |format: &&render::Pictforminfo| {
        let colors = format.direct;
        format.depth == DEPTH
            && (colors.red_shift, colors.green_shift, colors.blue_shift) == (16, 8, 0)
            && (colors.red_mask, colors.green_mask, colors.blue_mask) == (0xff, 0xff, 0xff)
    };
    Some(formats.formats.iter().find(is_xrgb)?.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the first and the last pixel of a picture of `picture` pixels get their
    /// color, in halves of a pixel's 1/65,536 from the start of the area.
    fn ends(scale: render::Fixed, picture: u32) -> [i64; 2] {
        [0, i64::from(picture) - 1].map(|pixel| (2 * pixel + 1) * i64::from(scale))
    }

    #[test]
    fn a_picture_has_no_pixel_from_beside_its_area() {
        let pixel = 2 * i64::from(ONE);
        for (area, picture) in [
            (1920, 1280),
            (1281, 1280),
            (4096, 4095),
            (6144, 3840),
            (1280, 1280),
            (640, 1280),
            (1279, 1280),
            (32_767, 3),
        ] {
            let shown = Area {
                x: 7,
                y: 11,
                width: area,
                height: area,
            };
            let (transform, filter) = onto(shown, (picture, picture));
            assert_eq!(
                (transform.matrix13, transform.matrix23),
                (7 * ONE, 11 * ONE)
            );
            assert_eq!(transform.matrix11, transform.matrix22);
            let [first, last] = ends(transform.matrix11, picture);
            // Bilinear reaches half a pixel to both sides.
            let reach = if filter == b"nearest" { 0 } else { pixel / 2 };
            assert!(first >= reach, "{area} to {picture} starts before the area");
            let end = i64::from(area) * pixel;
            assert!(
                last + reach <= end,
                "{area} to {picture} ends beside the area"
            );
        }
    }
}
