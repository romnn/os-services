//! Still images of the stream, for video.snapshot. The KVM has the encoded
//! stream and no picture, so it asks the sender for one: all of the frame or
//! an area of it, at most a given size, and after the picture stopped
//! changing if the KVM wants that.
//!
//! The pipeline keeps the newest picture and says when it changes.
//! `Snapshots` holds the request while it waits for a still picture, then
//! makes the JPEG on its own thread, so the stream is not held up.

#[cfg(any(not(target_os = "linux"), test))]
use super::nv12::{yuv_to_bgr, Nv12Layout};
use crate::protocol::{
    ScreenRect, ServiceReply, SnapshotRequest, SnapshotStatus, VideoImage, VIDEO_IMAGE_MAX_BYTES,
    VIDEO_IMAGE_MAX_DATA,
};
use crate::session::worker::ServiceReplier;
use jpeg_encoder::{ColorType, Encoder};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// A picture that did not change for this long is still.
const STILL: Duration = Duration::from_millis(100);
/// The longest wait for a still picture, and for the first frame of a
/// stream that has none yet.
const LONGEST_WAIT: Duration = Duration::from_secs(5);
/// How often a request that is due looks for the first frame.
#[cfg(not(target_os = "linux"))]
const FRAME_POLL: Duration = Duration::from_millis(20);
/// Text stays sharp, and a 1920x1080 desktop takes a few messages.
const QUALITY: u8 = 80;
const RGB_BYTES: usize = 3;

/// A copy of the newest picture of the stream.
pub struct Picture {
    width: usize,
    height: usize,
    source_size: (usize, usize),
    pixels: Pixels,
}

enum Pixels {
    #[cfg(any(not(target_os = "linux"), test))]
    Nv12 { data: Vec<u8>, layout: Nv12Layout },
    /// Four bytes for each pixel: blue, green, red, and one that is not
    /// used. Each row is `stride` bytes.
    #[cfg(any(target_os = "linux", test))]
    Bgrx { data: Vec<u8>, stride: usize },
}

impl Picture {
    /// A frame as the encoder reads it. None when `data` is too short for
    /// the layout.
    #[cfg(any(not(target_os = "linux"), test))]
    pub fn nv12(data: Vec<u8>, layout: Nv12Layout) -> Option<Self> {
        (data.len() >= layout.buffer_len()).then_some(Self {
            width: layout.width,
            height: layout.height,
            source_size: (layout.width, layout.height),
            pixels: Pixels::Nv12 { data, layout },
        })
    }

    /// A scanout that is mapped as XRGB8888. None when `data` is too short
    /// for the size.
    #[cfg(any(target_os = "linux", test))]
    pub fn bgrx(
        data: Vec<u8>,
        source_size: (usize, usize),
        stride: usize,
        (width, height): (usize, usize),
    ) -> Option<Self> {
        let (source_width, source_height) = source_size;
        let rows_fit = stride >= source_width * 4 && data.len() >= stride * source_height;
        (width > 0 && width <= source_width && height > 0 && height <= source_height && rows_fit)
            .then_some(Self {
                width,
                height,
                source_size,
                pixels: Pixels::Bgrx { data, stride },
            })
    }

    fn rgb(&self, x: usize, y: usize) -> [u8; RGB_BYTES] {
        match &self.pixels {
            #[cfg(any(not(target_os = "linux"), test))]
            Pixels::Nv12 { data, layout } => {
                let uv = layout.uv_offset + (y / 2) * layout.uv_stride + (x & !1);
                let (blue, green, red) =
                    yuv_to_bgr(data[y * layout.y_stride + x], data[uv], data[uv + 1]);
                [red, green, blue]
            }
            #[cfg(any(target_os = "linux", test))]
            Pixels::Bgrx { data, stride } => {
                let pixel = y * stride + x * 4;
                [data[pixel + 2], data[pixel + 1], data[pixel]]
            }
        }
    }

    /// The area that a request names, or all of the picture. None when a
    /// part of the area is outside the picture.
    fn area(&self, requested: Option<ScreenRect>) -> Option<ScreenRect> {
        let Some(area) = requested else {
            return Some(ScreenRect {
                x: 0,
                y: 0,
                width: self.width as u16,
                height: self.height as u16,
            });
        };
        let inside =
            |start: u16, length: u16, size: usize| usize::from(start) + usize::from(length) <= size;
        (inside(area.x, area.width, self.width) && inside(area.y, area.height, self.height))
            .then_some(area)
    }

    /// `area` as an image of `width` x `height`, in RGB rows. The image is
    /// not larger than the area, and each of its pixels is the average of
    /// the pixels of the picture that it covers.
    fn image(&self, area: ScreenRect, (width, height): (usize, usize)) -> Vec<u8> {
        // Requests use encoded-frame coordinates, while the mapped scanout
        // can be larger. Map the crop boundaries before averaging pixels.
        let from = |start: u16, length: u16, index: usize, count: usize, frame, source| {
            let edge = usize::from(start) + index * usize::from(length) / count;
            edge * source / frame
        };
        let row_at = |row| {
            from(
                area.y,
                area.height,
                row,
                height,
                self.height,
                self.source_size.1,
            )
        };
        let column_at = |column| {
            from(
                area.x,
                area.width,
                column,
                width,
                self.width,
                self.source_size.0,
            )
        };
        let mut image = Vec::with_capacity(width * height * RGB_BYTES);
        for row in 0..height {
            let rows = row_at(row)..row_at(row + 1);
            for column in 0..width {
                let columns = column_at(column)..column_at(column + 1);
                // One pixel of the image can cover a whole 8K scanout, whose
                // sum does not fit 32 bits.
                let mut sum = [0_u64; RGB_BYTES];
                for y in rows.clone() {
                    for x in columns.clone() {
                        let pixel = self.rgb(x, y);
                        (0..RGB_BYTES)
                            .for_each(|channel| sum[channel] += u64::from(pixel[channel]));
                    }
                }
                let count = (rows.len() * columns.len()) as u64;
                image.extend(sum.map(|channel| ((channel + count / 2) / count) as u8));
            }
        }
        image
    }
}

/// The size of the image of an area of `width` x `height`: the area made
/// smaller, with its proportions, until it fits `max`. A zero in `max` is no
/// limit.
fn image_size((width, height): (usize, usize), max: (u16, u16)) -> (usize, usize) {
    let limit = |max: u16, side: usize| match max {
        0 => side,
        max => side.min(max.into()),
    };
    let (max_width, max_height) = (limit(max.0, width), limit(max.1, height));
    if max_width * height <= max_height * width {
        (max_width, (height * max_width / width).max(1))
    } else {
        ((width * max_height / height).max(1), max_height)
    }
}

/// The video.image messages with the image that `request` asks for.
fn answer(
    request: &SnapshotRequest,
    still: bool,
    picture: &Picture,
) -> Result<Vec<VideoImage>, String> {
    let area = picture
        .area(request.area)
        .ok_or("the area is not in the frame")?;
    let size = image_size((area.width.into(), area.height.into()), request.max_size);
    let rgb = picture.image(area, size);
    let mut jpeg = Vec::new();
    Encoder::new(&mut jpeg, QUALITY)
        .encode(&rgb, size.0 as u16, size.1 as u16, ColorType::Rgb)
        .map_err(|error| error.to_string())?;
    if jpeg.len() > VIDEO_IMAGE_MAX_BYTES {
        return Err(format!("the image has {} bytes", jpeg.len()));
    }
    let pieces: Vec<&[u8]> = jpeg.chunks(VIDEO_IMAGE_MAX_DATA).collect();
    let last = pieces.len() - 1;
    Ok(pieces
        .into_iter()
        .enumerate()
        .map(|(index, data)| VideoImage {
            request_id: request.request_id,
            status: SnapshotStatus::Ok,
            more: index != last,
            still,
            frame: (picture.width as u16, picture.height as u16),
            area,
            size: (size.0 as u16, size.1 as u16),
            data: data.to_vec(),
        })
        .collect())
}

/// An answer without an image.
fn refusal(request_id: u32, status: SnapshotStatus) -> ServiceReply {
    ServiceReply::VideoImage(VideoImage {
        request_id,
        status,
        more: false,
        still: false,
        frame: (0, 0),
        area: ScreenRect::default(),
        size: (0, 0),
        data: Vec::new(),
    })
}

/// When the wait of a request ends.
#[derive(Clone, Copy)]
struct Wait {
    since: Instant,
    settle: Duration,
}

impl Wait {
    fn new(since: Instant, settle_ms: u16) -> Self {
        Self {
            since,
            settle: Duration::from_millis(settle_ms.into()).min(LONGEST_WAIT),
        }
    }

    /// The end of the wait for a picture that last changed at `changed`,
    /// and whether the picture is still then: it did not change for
    /// `STILL`, counted from the request at the earliest.
    fn end(&self, changed: Instant) -> (Instant, bool) {
        let quiet = self.since.max(changed) + STILL;
        let limit = self.since + self.settle;
        (quiet.min(limit), quiet <= limit)
    }
}

struct Waiting {
    request: SnapshotRequest,
    replier: ServiceReplier,
    wait: Wait,
}

/// Marks that an image is being made, until the thread ends.
struct Making(Arc<AtomicBool>);

impl Drop for Making {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The snapshot requests of a pipeline: one at a time.
pub struct Snapshots {
    waiting: Option<Waiting>,
    /// When the picture last changed.
    changed: Instant,
    making: Arc<AtomicBool>,
}

impl Snapshots {
    pub fn new() -> Self {
        Self {
            waiting: None,
            changed: Instant::now(),
            making: Arc::default(),
        }
    }

    /// Takes a request. A pipeline that is not `streaming` has no frame.
    pub fn request(&mut self, request: SnapshotRequest, replier: ServiceReplier, streaming: bool) {
        let refuse = |status| replier.reply(refusal(request.request_id, status));
        if !streaming {
            return refuse(SnapshotStatus::Unavailable);
        }
        if self.waiting.is_some() || self.making.load(Ordering::Acquire) {
            return refuse(SnapshotStatus::Busy);
        }
        let wait = Wait::new(Instant::now(), request.settle_ms);
        self.waiting = Some(Waiting {
            request,
            replier,
            wait,
        });
    }

    /// The picture of the stream changed now.
    pub fn picture_changed(&mut self) {
        self.changed = Instant::now();
    }

    /// Whether the wait of the request is over, for a pipeline that must
    /// read the picture to see a change. None without a request, and for a
    /// request that does not wait for a still picture.
    #[cfg(target_os = "linux")]
    pub fn watch(&self) -> Option<bool> {
        let wait = self.waiting.as_ref()?.wait;
        let (end, _) = wait.end(self.changed);
        (!wait.settle.is_zero()).then(|| Instant::now() >= end)
    }

    /// How long the pipeline can wait until it calls `serve`. None without
    /// a request. The Linux pipeline steps at the frame rate and needs no
    /// wake.
    #[cfg(not(target_os = "linux"))]
    pub fn due_in(&self) -> Option<Duration> {
        let waiting = self.waiting.as_ref()?;
        let (end, _) = waiting.wait.end(self.changed);
        let left = end.saturating_duration_since(Instant::now());
        // A request that is due and still here waits for the first frame.
        Some(if left.is_zero() { FRAME_POLL } else { left })
    }

    /// Waits for the first frame and for the picture to settle. Once a
    /// frame is available, a failed read ends the request immediately.
    pub fn serve<T>(&mut self, newest: Option<T>, read: impl FnOnce(T) -> Option<Picture>) {
        let Some(waiting) = self.waiting.take() else {
            return;
        };
        let (end, still) = waiting.wait.end(self.changed);
        let now = Instant::now();
        if now < end || (newest.is_none() && now < waiting.wait.since + LONGEST_WAIT) {
            self.waiting = Some(waiting);
            return;
        }
        match newest.and_then(read) {
            Some(picture) => self.make(waiting, still, picture),
            None => waiting.refuse(SnapshotStatus::Failed),
        }
    }

    /// The stream stopped: a request that waits gets no image.
    pub fn stream_stopped(&mut self) {
        if let Some(waiting) = self.waiting.take() {
            waiting.refuse(SnapshotStatus::Unavailable);
        }
    }

    /// The pipeline could not read the picture: a request that waits gets
    /// no image.
    #[cfg(target_os = "linux")]
    pub fn read_failed(&mut self) {
        if let Some(waiting) = self.waiting.take() {
            waiting.refuse(SnapshotStatus::Failed);
        }
    }

    /// Makes the image and sends it. The log shows that a snapshot happened
    /// and how large it was.
    fn make(&self, waiting: Waiting, still: bool, picture: Picture) {
        self.making.store(true, Ordering::Release);
        let making = Making(self.making.clone());
        thread::Builder::new()
            .name("snapshot".into())
            .spawn(move || {
                let started = Instant::now();
                let answer = answer(&waiting.request, still, &picture);
                // The KVM can ask again as soon as it has the last message.
                drop(making);
                match answer {
                    Ok(messages) => {
                        let first = &messages[0];
                        let bytes: usize = messages.iter().map(|message| message.data.len()).sum();
                        eprintln!(
                            "ipkvm-os-services: snapshot {}x{} bytes={bytes} still={still} ms={}",
                            first.size.0,
                            first.size.1,
                            started.elapsed().as_millis()
                        );
                        for message in messages {
                            waiting.replier.reply(ServiceReply::VideoImage(message));
                        }
                    }
                    Err(reason) => {
                        eprintln!("ipkvm-os-services: snapshot failed: {reason}");
                        waiting.refuse(SnapshotStatus::Failed);
                    }
                }
            })
            .expect("spawn the snapshot thread");
    }
}

impl Waiting {
    fn refuse(&self, status: SnapshotStatus) {
        self.replier.reply(refusal(self.request.request_id, status));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn rect(x: u16, y: u16, width: u16, height: u16) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn request(area: Option<ScreenRect>, max_size: (u16, u16)) -> SnapshotRequest {
        SnapshotRequest {
            request_id: 7,
            area,
            max_size,
            settle_ms: 0,
        }
    }

    /// A picture of `width` x `height` with padded rows, where the pixel at
    /// (x, y) is `color(x, y)` as red, green, blue.
    fn bgrx(width: usize, height: usize, color: impl Fn(usize, usize) -> [u8; 3]) -> Picture {
        let stride = width * 4 + 8;
        let mut data = vec![0xaa; stride * height];
        for y in 0..height {
            for x in 0..width {
                let [red, green, blue] = color(x, y);
                data[y * stride + x * 4..][..3].copy_from_slice(&[blue, green, red]);
            }
        }
        Picture::bgrx(data, (width, height), stride, (width, height)).unwrap()
    }

    #[test]
    fn the_wait_ends_when_the_picture_is_still_or_at_its_limit() {
        let since = Instant::now();
        let wait = Wait::new(since, 1200);
        // The picture last changed before the request: the 100 ms count
        // from the request.
        assert_eq!(wait.end(since - 500 * MS), (since + 100 * MS, true));
        assert_eq!(wait.end(since + 80 * MS), (since + 180 * MS, true));
        assert_eq!(wait.end(since + 1100 * MS), (since + 1200 * MS, true));
        // A picture that changes to the end is not still.
        assert_eq!(wait.end(since + 1101 * MS), (since + 1200 * MS, false));
        // No wait, and a wait that is shorter than a still picture needs.
        assert_eq!(Wait::new(since, 0).end(since - 500 * MS), (since, false));
        assert_eq!(
            Wait::new(since, 50).end(since - 500 * MS),
            (since + 50 * MS, false)
        );
        assert_eq!(
            Wait::new(since, u16::MAX).end(since + 6000 * MS),
            (since + LONGEST_WAIT, false)
        );
    }

    #[test]
    fn an_image_keeps_its_proportions_and_is_never_larger_than_its_area() {
        assert_eq!(image_size((1920, 1080), (0, 0)), (1920, 1080));
        assert_eq!(image_size((1920, 1080), (1280, 720)), (1280, 720));
        // One limit, and the limit that asks for the smaller image decides.
        assert_eq!(image_size((1920, 1080), (960, 0)), (960, 540));
        assert_eq!(image_size((1920, 1080), (1280, 360)), (640, 360));
        assert_eq!(image_size((3440, 1440), (1280, 1280)), (1280, 535));
        assert_eq!(image_size((640, 360), (1280, 720)), (640, 360));
        assert_eq!(image_size((2000, 2), (100, 100)), (100, 1));
    }

    #[test]
    fn an_image_shows_its_area_and_averages_the_pixels_it_covers() {
        // Red is the column and green is the row, in steps of ten.
        let picture = bgrx(8, 6, |x, y| [x as u8 * 10, y as u8 * 10, 200]);
        assert_eq!(
            picture.image(rect(5, 2, 2, 1), (2, 1)),
            [50, 20, 200, 60, 20, 200]
        );
        // Half the size: each pixel is the average of four.
        assert_eq!(
            picture.image(rect(2, 2, 4, 2), (2, 1)),
            [25, 25, 200, 45, 25, 200]
        );
        // Three columns in two: the first pixel covers one, the second two.
        assert_eq!(
            picture.image(rect(0, 0, 3, 1), (2, 1)),
            [0, 0, 200, 15, 0, 200]
        );
    }

    #[test]
    fn a_scaled_snapshot_uses_stream_coordinates() {
        let mut picture = bgrx(8, 6, |x, y| [x as u8 * 10, y as u8 * 10, 200]);
        picture.width = 4;
        picture.height = 3;
        let crop = rect(1, 1, 2, 1);
        assert_eq!(picture.image(crop, (2, 1)), [25, 25, 200, 45, 25, 200]);
        let messages = answer(&request(Some(crop), (0, 0)), false, &picture).unwrap();
        assert_eq!(messages[0].frame, (4, 3));
        assert_eq!(messages[0].area, crop);
        assert_eq!(messages[0].size, (2, 1));
    }

    #[test]
    fn an_nv12_picture_reads_its_planes_through_their_strides() {
        let layout = Nv12Layout {
            width: 4,
            height: 2,
            y_stride: 6,
            uv_offset: 14,
            uv_stride: 6,
        };
        let mut data = vec![0; layout.buffer_len()];
        // White on the left and black on the right, without color.
        data[..12].copy_from_slice(&[235, 235, 16, 16, 9, 9, 235, 235, 16, 16, 9, 9]);
        data[14..18].fill(128);
        let picture = Picture::nv12(data.clone(), layout).unwrap();
        assert_eq!(
            picture.image(rect(1, 0, 2, 2), (2, 2)),
            [255, 255, 255, 0, 0, 0, 255, 255, 255, 0, 0, 0]
        );
        // The right half is red: its chroma pair is the second one.
        data[16..18].copy_from_slice(&[90, 240]);
        data[2..4].fill(81);
        let picture = Picture::nv12(data.clone(), layout).unwrap();
        assert_eq!(picture.rgb(1, 1), [255, 255, 255]);
        assert_eq!(picture.rgb(3, 0), [255, 0, 0]);
        data.pop();
        assert!(Picture::nv12(data, layout).is_none());
    }

    #[test]
    fn an_answer_names_the_frame_the_area_and_the_image() {
        let picture = bgrx(64, 48, |x, y| [x as u8, y as u8, 0]);
        let messages = answer(
            &request(Some(rect(16, 8, 32, 24)), (16, 16)),
            true,
            &picture,
        );
        let [image] = &messages.unwrap()[..] else {
            panic!("a small image is one message");
        };
        assert_eq!((image.request_id, image.status), (7, SnapshotStatus::Ok));
        assert!(image.still && !image.more);
        assert_eq!(
            (image.frame, image.area, image.size),
            ((64, 48), rect(16, 8, 32, 24), (16, 12))
        );
        // The JPEG says the same size: the frame header has the height,
        // then the width.
        let frame_header = image.data.windows(2).position(|pair| pair == [0xff, 0xc0]);
        let sizes = &image.data[frame_header.unwrap() + 5..][..4];
        assert_eq!(sizes, [0, 12, 0, 16]);

        let whole = answer(&request(None, (0, 0)), false, &picture).unwrap();
        assert_eq!(
            (whole[0].area, whole[0].size),
            (rect(0, 0, 64, 48), (64, 48))
        );
        // One pixel past the right edge, past the bottom edge, and past
        // the largest number of a field.
        for outside in [
            rect(33, 0, 32, 48),
            rect(0, 25, 64, 24),
            rect(u16::MAX, 0, 1, 1),
        ] {
            assert!(answer(&request(Some(outside), (0, 0)), false, &picture).is_err());
        }
    }

    #[test]
    fn a_large_image_goes_out_in_pieces_that_join_to_the_jpeg() {
        // Noise does not compress, so the image needs more than one message.
        let mut state = 1_u32;
        let mut noise = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let pixels: Vec<[u8; 3]> = (0..400 * 300)
            .map(|_| [noise(), noise(), noise()])
            .collect();
        let picture = bgrx(400, 300, |x, y| pixels[y * 400 + x]);
        let messages = answer(&request(None, (0, 0)), false, &picture).unwrap();
        assert!(messages.len() > 1, "{} message", messages.len());
        let (last, others) = messages.split_last().unwrap();
        assert!(others
            .iter()
            .all(|piece| piece.more && piece.data.len() == VIDEO_IMAGE_MAX_DATA));
        assert!(!last.more && !last.data.is_empty());
        let jpeg: Vec<u8> = messages
            .iter()
            .flat_map(|piece| piece.data.clone())
            .collect();
        assert_eq!(
            (&jpeg[..2], &jpeg[jpeg.len() - 2..]),
            (&[0xff, 0xd8][..], &[0xff, 0xd9][..])
        );
    }
}
