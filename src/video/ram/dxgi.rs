//! DXGI duplicates the desktop on the display's adapter. Its video processor
//! converts BGRA to NV12 directly into an encoder texture when the two share
//! a device. Otherwise capture reads back NV12, or BGRA for CPU conversion
//! on a GPU without a video processor. GDI always converts on the CPU.

use super::{
    cursor::{Cursor, CursorShape, Surface},
    texture::{Pool, Texture},
};
use crate::video::{
    clock::{now_us, us_of},
    desktop::{self, Bitmap, Cached, Duplicator, Grab, Image, Monitor, Pixels, Pointer, Target},
    display::{Com, Display, Output},
    nv12::{
        pixels::{bgra_to_nv12, Rect, BGRA_BYTES},
        Nv12Layout,
    },
    FRAME_INTERVAL,
};
use std::{
    io, mem, ptr, slice,
    sync::Arc,
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        dxgi::{IDXGIDevice, IDXGIResource},
        dxgi1_2::{IDXGIOutputDuplication, DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO},
        dxgiformat::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12},
        dxgitype::{
            DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
            DXGI_MODE_ROTATION_ROTATE90, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        },
        minwindef::{FALSE, TRUE},
        windef::{HDC, RECT},
        winerror::{DXGI_ERROR_WAIT_TIMEOUT, HRESULT, S_OK},
    },
    um::{
        d3d11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
            ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
            ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
            ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
            D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_VPIV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
            D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM,
            D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_ROTATION, D3D11_VIDEO_PROCESSOR_ROTATION_180,
            D3D11_VIDEO_PROCESSOR_ROTATION_270, D3D11_VIDEO_PROCESSOR_ROTATION_90,
            D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
        },
        d3dcommon::D3D_DRIVER_TYPE_UNKNOWN,
        unknwnbase::IUnknown,
        wingdi::{
            BitBlt, CreateDCW, DeleteDC, GdiFlush, SetStretchBltMode, StretchBlt, CAPTUREBLT,
            HALFTONE, SRCCOPY,
        },
    },
    Interface,
};

/// The time to the next frame after one that came on time: a little under
/// FRAME_INTERVAL, so that a display at the stream's own rate passes each
/// image.
const FRAME_SPACING: Duration = Duration::from_micros(FRAME_INTERVAL.as_micros() as u64 * 19 / 20);
/// The step of the schedule that lets a frame come sooner after a late one:
/// two refreshes at 225 Hz, the fastest display that the KVM presents. A
/// shorter step would now and then take two images in a row of a picture
/// that changes on each refresh.
const FRAME_STEP: Duration = Duration::from_micros(FRAME_INTERVAL.as_micros() as u64 * 16 / 15);
/// How long an early image waits past its time for a newer one.
const EARLY_GRACE: Duration = Duration::from_micros(FRAME_INTERVAL.as_micros() as u64 / 4);

/// The capture of one display of this computer.
pub type Desktop = desktop::Desktop<Display>;

impl Monitor for Display {
    type Gdi = Gdi;
    type Dxgi = Duplication;
    type Pool = Option<Arc<Pool>>;

    fn target(&self) -> Target {
        Target {
            name: self.name(),
            origin: self.origin(),
            size: (self.width(), self.height()),
        }
    }

    fn cursor() -> io::Result<Option<(i32, i32)>> {
        super::cursor::position()
    }

    fn gdi(target: &Target) -> io::Result<Gdi> {
        Gdi::new(target)
    }

    fn duplicate(&self, size: (usize, usize), pool: Self::Pool) -> io::Result<Duplication> {
        let output = self
            .dxgi
            .as_ref()
            .ok_or_else(|| io::Error::other(format!("DXGI does not list {}", self.name())))?;
        let pool = pool.filter(|pool| same_adapter(&pool.device(), output));
        Pool::with_lock(pool.as_deref(), || {
            Duplication::new(output, self, size, pool.clone())
        })
        .map_err(|err| io::Error::other(format!("DXGI duplication failed ({err})")))
    }
}

fn check(result: HRESULT) -> io::Result<()> {
    match result {
        S_OK => Ok(()),
        _ => Err(io::Error::other(format!("error {result:#x}"))),
    }
}

/// The interface that a COM call creates through its out-pointer.
fn created<T: Interface>(call: impl FnOnce(*mut *mut T) -> HRESULT) -> io::Result<Com<T>> {
    let mut raw = ptr::null_mut();
    check(call(&mut raw))?;
    Com::new(raw).ok_or_else(|| io::Error::other("the call created no interface"))
}

struct Presentation {
    changed_us: u64,
    pointer: Cached,
}

pub struct Duplication {
    device: Com<ID3D11Device>,
    context: Com<ID3D11DeviceContext>,
    duplication: Com<IDXGIOutputDuplication>,
    rotation: DXGI_MODE_ROTATION,
    /// The size of the desktop texture, before rotation.
    source: (u32, u32),
    // The device stays shared even if capture stops writing encoder textures.
    pool: Option<Arc<Pool>>,
    converter: Option<Converter>,
    direct: Option<Direct>,
    /// CPU-readable copies of the NV12 output or of the BGRA desktop.
    nv12_readback: Option<Com<ID3D11Texture2D>>,
    bgra_readback: Option<Com<ID3D11Texture2D>>,
    /// When the next frame is due.
    due: Instant,
    /// A later mouse update cannot change what was in the early image.
    early: Option<Com<ID3D11Texture2D>>,
    pending: Option<Presentation>,
    opened_us: u64,
    pointer: Pointer,
}

impl Duplication {
    fn new(
        output: &Output,
        display: &Display,
        size: (usize, usize),
        pool: Option<Arc<Pool>>,
    ) -> io::Result<Self> {
        let (width, height) = (display.width(), display.height());
        let (device, context) = capture_device(output, pool.as_deref())?;
        let duplication = created(|out| unsafe {
            output
                .output
                .DuplicateOutput(device.as_ptr() as *mut IUnknown, out)
        })?;
        // The rotation of the images that this duplication gives, which the
        // display can have changed since it was listed.
        let mut desc: DXGI_OUTDUPL_DESC = unsafe { mem::zeroed() };
        unsafe { duplication.GetDesc(&mut desc) };
        let rotation = desc.Rotation;
        let rotated = matches!(
            rotation,
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
        );
        let source = if rotated {
            (height as u32, width as u32)
        } else {
            (width as u32, height as u32)
        };
        let size = (size.0 & !1, size.1 & !1);
        let converter = match Converter::new(&device, &context, source, size, rotation) {
            Ok(converter) => Some(converter),
            // The CPU conversion does not rotate or scale. GDI handles both.
            Err(err)
                if rotation >= DXGI_MODE_ROTATION_ROTATE90 || size != (width & !1, height & !1) =>
            {
                return Err(io::Error::other(format!(
                    "scaling or rotating needs the GPU NV12 conversion: {err}"
                )))
            }
            Err(err) => {
                eprintln!("no GPU NV12 conversion ({err}); converting on the CPU");
                None
            }
        };
        let direct = pool
            .as_ref()
            .and(converter.as_ref())
            .and_then(|converter| converter.direct(display.origin(), (width, height)));
        Ok(Self {
            device,
            context,
            duplication,
            rotation,
            source,
            pool,
            converter,
            direct,
            nv12_readback: None,
            bgra_readback: None,
            due: Instant::now(),
            early: None,
            pending: None,
            opened_us: now_us(),
            pointer: Pointer::Unknown,
        })
    }
}

impl Duplicator for Duplication {
    fn frame_due(&mut self) {
        self.due = Instant::now();
    }

    /// Take the first picture at or after the deadline for the newest input.
    /// On a faster display, keep the last early picture in case no other follows.
    fn grab(
        &mut self,
        timeout: Duration,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
        with_pointer: bool,
        accept: impl Fn(Pointer) -> Option<Cached>,
    ) -> io::Result<Option<Grab>> {
        let pool = self.pool.clone();
        let deadline = Instant::now() + timeout;
        loop {
            let until = if self.pending.is_some() {
                deadline.min(self.due + EARLY_GRACE)
            } else {
                deadline
            };
            let wait = until.saturating_duration_since(Instant::now());
            let mut info: DXGI_OUTDUPL_FRAME_INFO = unsafe { mem::zeroed() };
            let mut resource: *mut IDXGIResource = ptr::null_mut();
            // Leave the device free for uploads and snapshots while DXGI waits.
            // SAFETY: The duplication is live and both output pointers are writable.
            let acquired = unsafe {
                self.duplication.AcquireNextFrame(
                    wait.as_micros().div_ceil(1000) as u32,
                    &mut info,
                    &mut resource,
                )
            };
            match acquired {
                DXGI_ERROR_WAIT_TIMEOUT => {
                    let Some(presentation) = self.pending.take() else {
                        return Ok(Some(Grab::Unchanged { moved_us: None }));
                    };
                    let early = self.early.clone().expect("an early image waits");
                    return Pool::with_lock(pool.as_deref(), || {
                        self.deliver(&early, presentation, layout, nv12, with_pointer)
                            .map(Some)
                    });
                }
                result => check(result)?,
            }
            let resource = Com::new(resource);
            let grab = Pool::with_lock(pool.as_deref(), || {
                self.take_image(&info, resource, layout, nv12, with_pointer, &accept)
            });
            // SAFETY: Each successful acquisition needs one release, even on error.
            unsafe { self.duplication.ReleaseFrame() };
            let grab = grab?;
            if self.pending.is_none() {
                return Ok(grab);
            }
        }
    }
}

impl Duplication {
    /// An early image waits for a newer one. A declined image ends the
    /// wait too, since the caller will read the desktop another way.
    fn take_image(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<Com<IDXGIResource>>,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
        with_pointer: bool,
        accept: &impl Fn(Pointer) -> Option<Cached>,
    ) -> io::Result<Option<Grab>> {
        // SAFETY: DXGI initialized both timestamps. Only a mouse update
        // supplies a new visibility report for this output.
        let (mouse, shown) = unsafe {
            (
                *info.LastMouseUpdateTime.QuadPart(),
                *info.LastPresentTime.QuadPart(),
            )
        };
        if mouse != 0 {
            self.pointer = if info.PointerPosition.Visible == FALSE {
                Pointer::InFrame
            } else {
                Pointer::Separate
            };
        }
        let presented = if shown != 0 {
            shown
        } else if mouse != 0 && with_pointer && self.redraws_pointer(layout) {
            mouse
        } else {
            let moved_us = (mouse != 0).then(|| self.time_of(mouse));
            return Ok(Some(Grab::Unchanged { moved_us }));
        };
        self.pending = None;
        let Some(pointer) = accept(self.pointer) else {
            return Ok(None);
        };
        let presentation = Presentation {
            changed_us: self.time_of(presented),
            pointer,
        };
        let texture: Com<ID3D11Texture2D> = resource
            .and_then(|resource| resource.cast())
            .ok_or_else(|| io::Error::other("the desktop frame is not a texture"))?;
        if Instant::now() < self.due {
            self.keep_early(&texture)?;
            self.pending = Some(presentation);
            return Ok(None);
        }
        self.deliver(&texture, presentation, layout, nv12, with_pointer)
            .map(Some)
    }

    /// The time of a value of the performance counter.
    /// The first image can be of a screen that has stood still for long, and counts
    /// from the start.
    fn time_of(&self, counter: i64) -> u64 {
        us_of(counter).max(self.opened_us)
    }

    /// A texture needs a new conversion on a mouse move. An inverted
    /// pointer can still be drawn over the last background in memory.
    fn redraws_pointer(&mut self, layout: &Nv12Layout) -> bool {
        self.direct
            .as_mut()
            .zip(self.converter.as_ref())
            .is_some_and(|(direct, converter)| {
                self.pointer == Pointer::InFrame
                    || !direct.reuses_background(converter, &self.device, layout)
            })
    }

    fn keep_early(&mut self, texture: &Com<ID3D11Texture2D>) -> io::Result<()> {
        let desc = describe(texture);
        let reusable = self.early.as_ref().is_some_and(|early| {
            let kept = describe(early);
            (kept.Width, kept.Height, kept.Format) == (desc.Width, desc.Height, desc.Format)
        });
        if !reusable {
            let copy = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                ..desc
            };
            self.early = Some(create_texture(&self.device, &copy)?);
        }
        let early = self.early.as_ref().expect("created above");
        unsafe {
            self.context.CopyResource(
                early.as_ptr() as *mut ID3D11Resource,
                texture.as_ptr() as *mut ID3D11Resource,
            );
        }
        Ok(())
    }

    /// Converts a desktop image into the frame.
    fn deliver(
        &mut self,
        texture: &Com<ID3D11Texture2D>,
        presentation: Presentation,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
        with_pointer: bool,
    ) -> io::Result<Grab> {
        let desc = describe(texture);
        if (desc.Width, desc.Height) != self.source {
            return Ok(Grab::Resized);
        }
        let started = Instant::now();
        self.due = (self.due + FRAME_STEP).clamp(started, started + FRAME_SPACING);
        let draw = with_pointer && presentation.pointer == Cached::Clean;
        let nv12 = self.convert(texture, &desc, layout, nv12, draw)?;
        let pointer = match &nv12 {
            Image::Texture(_) => Cached::Fixed(with_pointer),
            Image::Memory(_) => presentation.pointer,
        };
        Ok(Grab::Frame {
            pixels: Pixels {
                nv12,
                dxgi: Some(pointer),
                changed_us: presentation.changed_us,
            },
            convert: started.elapsed(),
        })
    }

    fn convert(
        &mut self,
        texture: &Com<ID3D11Texture2D>,
        desc: &D3D11_TEXTURE2D_DESC,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
        draw_pointer: bool,
    ) -> io::Result<Image> {
        if let (Some(converter), Some(pool), Some(direct)) =
            (&self.converter, &self.pool, &mut self.direct)
        {
            match direct.convert(converter, pool, &self.device, texture, layout, draw_pointer) {
                Ok(Some(frame)) => return Ok(Image::Texture(Arc::new(frame))),
                // GDI needs the background only while this pointer is visible.
                Ok(None) => {}
                Err(err) => {
                    eprintln!("encoder texture failed ({err}), reading back the desktop");
                    self.direct = None;
                }
            }
        }

        // Try the same desktop image with just the desktop stream.
        nv12.resize(layout.buffer_len(), 0);
        if let Some(converter) = &mut self.converter {
            let converted = converter
                .render_for_readback(&self.device, texture, layout)
                .and_then(|output| self.read_nv12(&output, layout, nv12));
            match converted {
                Ok(()) => return Ok(Image::Memory(mem::take(nv12))),
                Err(err) => {
                    eprintln!("GPU NV12 conversion failed ({err}), converting on the CPU");
                    self.converter = None;
                    self.direct = None;
                }
            }
        }
        if self.rotation >= DXGI_MODE_ROTATION_ROTATE90
            || (layout.width, layout.height)
                != (desc.Width as usize & !1, desc.Height as usize & !1)
        {
            return Err(io::Error::other(
                "a rotated or scaled display needs the GPU NV12 conversion",
            ));
        }
        self.convert_on_cpu(texture, desc, layout, nv12)?;
        Ok(Image::Memory(mem::take(nv12)))
    }

    fn read_nv12(
        &mut self,
        output: &Com<ID3D11Texture2D>,
        layout: &Nv12Layout,
        nv12: &mut [u8],
    ) -> io::Result<()> {
        let readback = readback(&self.device, &mut self.nv12_readback, &describe(output))?;
        unsafe {
            self.context.CopyResource(
                readback.as_ptr() as *mut ID3D11Resource,
                output.as_ptr() as *mut ID3D11Resource,
            )
        };
        let mapped = Mapped::new(&self.context, &readback)?;
        let (width, height) = (layout.width, layout.height);
        let pitch = mapped.pitch();
        let planes = mapped.bytes(pitch * height * 3 / 2);
        for row in 0..height {
            nv12[row * layout.y_stride..][..width].copy_from_slice(&planes[row * pitch..][..width]);
        }
        let uv = &planes[pitch * height..];
        for row in 0..height / 2 {
            nv12[layout.uv_offset + row * layout.uv_stride..][..width]
                .copy_from_slice(&uv[row * pitch..][..width]);
        }
        Ok(())
    }

    fn convert_on_cpu(
        &mut self,
        texture: &Com<ID3D11Texture2D>,
        desc: &D3D11_TEXTURE2D_DESC,
        layout: &Nv12Layout,
        nv12: &mut [u8],
    ) -> io::Result<()> {
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(io::Error::other(format!(
                "the desktop format {} is not BGRA",
                desc.Format
            )));
        }
        let readback = readback(&self.device, &mut self.bgra_readback, desc)?;
        unsafe {
            self.context.CopyResource(
                readback.as_ptr() as *mut ID3D11Resource,
                texture.as_ptr() as *mut ID3D11Resource,
            )
        };
        let mapped = Mapped::new(&self.context, &readback)?;
        let pitch = mapped.pitch();
        let bgra = mapped.bytes(pitch * layout.height);
        bgra_to_nv12(bgra, pitch, nv12, layout, Rect::whole(layout));
        Ok(())
    }
}

/// The highest priority of IDXGIDevice::SetGPUThreadPriority.
const GPU_THREAD_PRIORITY_MAX: i32 = 7;

fn immediate_context(device: &Com<ID3D11Device>) -> Com<ID3D11DeviceContext> {
    let mut context = ptr::null_mut();
    // SAFETY: The live device returns an owned immediate context.
    unsafe { device.GetImmediateContext(&mut context) };
    Com::new(context).unwrap()
}

fn capture_device(
    output: &Output,
    pool: Option<&Pool>,
) -> io::Result<(Com<ID3D11Device>, Com<ID3D11DeviceContext>)> {
    let (device, context) = match pool {
        Some(pool) => {
            let device = pool.device();
            let context = immediate_context(&device);
            (device, context)
        }
        None => create_device(output)?,
    };
    if let Some(dxgi) = device.cast::<IDXGIDevice>() {
        // SAFETY: This changes only the priority of this device's work.
        unsafe { dxgi.SetGPUThreadPriority(GPU_THREAD_PRIORITY_MAX) };
    }
    Ok((device, context))
}

/// Two adapters from the same vendor can be different cards.
fn same_adapter(device: &Com<ID3D11Device>, output: &Output) -> bool {
    let Some(dxgi) = device.cast::<IDXGIDevice>() else {
        return false;
    };
    // SAFETY: Both adapters are live and GetDesc initializes each descriptor
    // before its locally unique identifier is compared.
    unsafe {
        let Ok(adapter) = created(|out| dxgi.GetAdapter(out)) else {
            return false;
        };
        let mut encoder = mem::zeroed();
        let mut display = mem::zeroed();
        adapter.GetDesc(&mut encoder) == S_OK
            && output.adapter.GetDesc(&mut display) == S_OK
            && encoder.AdapterLuid.LowPart == display.AdapterLuid.LowPart
            && encoder.AdapterLuid.HighPart == display.AdapterLuid.HighPart
    }
}

/// A device on the display's adapter, with video support when the driver
/// offers it.
fn create_device(output: &Output) -> io::Result<(Com<ID3D11Device>, Com<ID3D11DeviceContext>)> {
    let mut last = S_OK;
    for flags in [D3D11_CREATE_DEVICE_VIDEO_SUPPORT, 0] {
        let (mut device, mut context) = (ptr::null_mut(), ptr::null_mut());
        last = unsafe {
            D3D11CreateDevice(
                output.adapter.as_ptr() as *mut _,
                D3D_DRIVER_TYPE_UNKNOWN,
                ptr::null_mut(),
                flags,
                ptr::null(),
                0,
                D3D11_SDK_VERSION,
                &mut device,
                ptr::null_mut(),
                &mut context,
            )
        };
        if let (S_OK, Some(device), Some(context)) = (last, Com::new(device), Com::new(context)) {
            return Ok((device, context));
        }
    }
    check(last)?;
    Err(io::Error::other("D3D11CreateDevice returned no device"))
}

fn describe(texture: &Com<ID3D11Texture2D>) -> D3D11_TEXTURE2D_DESC {
    let mut desc: D3D11_TEXTURE2D_DESC = unsafe { mem::zeroed() };
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

/// The staging texture in `slot` for `desc`, created or replaced as needed.
fn readback(
    device: &Com<ID3D11Device>,
    slot: &mut Option<Com<ID3D11Texture2D>>,
    desc: &D3D11_TEXTURE2D_DESC,
) -> io::Result<Com<ID3D11Texture2D>> {
    if let Some(texture) = slot {
        let current = describe(texture);
        if (current.Width, current.Height, current.Format) == (desc.Width, desc.Height, desc.Format)
        {
            return Ok(texture.clone());
        }
    }
    let staging = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ,
        MiscFlags: 0,
        MipLevels: 1,
        ArraySize: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..*desc
    };
    let texture = create_texture(device, &staging)?;
    *slot = Some(texture.clone());
    Ok(texture)
}

fn create_texture(
    device: &Com<ID3D11Device>,
    desc: &D3D11_TEXTURE2D_DESC,
) -> io::Result<Com<ID3D11Texture2D>> {
    created(|out| unsafe { device.CreateTexture2D(desc, ptr::null(), out) })
}

/// A staging texture mapped for reading until dropped.
struct Mapped<'a> {
    context: &'a Com<ID3D11DeviceContext>,
    texture: &'a Com<ID3D11Texture2D>,
    mapped: D3D11_MAPPED_SUBRESOURCE,
}

impl<'a> Mapped<'a> {
    fn new(
        context: &'a Com<ID3D11DeviceContext>,
        texture: &'a Com<ID3D11Texture2D>,
    ) -> io::Result<Self> {
        let mut mapped: D3D11_MAPPED_SUBRESOURCE = unsafe { mem::zeroed() };
        check(unsafe {
            context.Map(
                texture.as_ptr() as *mut ID3D11Resource,
                0,
                D3D11_MAP_READ,
                0,
                &mut mapped,
            )
        })?;
        Ok(Self {
            context,
            texture,
            mapped,
        })
    }

    fn pitch(&self) -> usize {
        self.mapped.RowPitch as usize
    }

    fn bytes(&self, length: usize) -> &[u8] {
        unsafe { slice::from_raw_parts(self.mapped.pData as *const u8, length) }
    }
}

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        unsafe {
            self.context
                .Unmap(self.texture.as_ptr() as *mut ID3D11Resource, 0)
        };
    }
}

/// A video processor that takes the BGRA desktop of `source` pixels and
/// writes NV12 frames of `width` x `height`.
fn create_processor(
    video_device: &Com<ID3D11VideoDevice>,
    source: (u32, u32),
    (width, height): (usize, usize),
) -> io::Result<(
    Com<ID3D11VideoProcessorEnumerator>,
    Com<ID3D11VideoProcessor>,
)> {
    let rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: source.0,
        InputHeight: source.1,
        OutputFrameRate: rate,
        OutputWidth: width as u32,
        OutputHeight: height as u32,
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    let enumerator: Com<ID3D11VideoProcessorEnumerator> =
        created(|out| unsafe { video_device.CreateVideoProcessorEnumerator(&content, out) })?;
    supports(
        &enumerator,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    )?;
    supports(
        &enumerator,
        DXGI_FORMAT_NV12,
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    )?;
    let processor =
        created(|out| unsafe { video_device.CreateVideoProcessor(enumerator.as_ptr(), 0, out) })?;
    Ok((enumerator, processor))
}

fn render_target(width: usize, height: usize, format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width as u32,
        Height: height as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

struct Memory {
    texture: Com<ID3D11Texture2D>,
    view: Com<ID3D11VideoProcessorOutputView>,
}

type Overlay<'a> = (&'a Com<ID3D11VideoProcessorInputView>, RECT);

enum Icon {
    Blend(Com<ID3D11VideoProcessorInputView>),
    Invert,
}

struct Direct {
    cursor: Cursor,
    origin: (i32, i32),
    display_size: (usize, usize),
    /// The latest pointer shape. Only an inverted pointer leaves the
    /// desktop with a clean background in memory for idle redraws.
    icon: Option<(CursorShape, Icon)>,
}

impl Direct {
    fn reuses_background(
        &mut self,
        converter: &Converter,
        device: &Com<ID3D11Device>,
        layout: &Nv12Layout,
    ) -> bool {
        if !matches!(self.icon, Some((_, Icon::Invert))) {
            return false;
        }
        let Ok(Some((shape, rect))) = self.cursor.pointer(layout, self.origin, self.display_size)
        else {
            return false;
        };
        matches!(self.icon(converter, device, shape, rect), Ok(Icon::Invert))
    }

    fn convert(
        &mut self,
        converter: &Converter,
        pool: &Pool,
        device: &Com<ID3D11Device>,
        desktop: &Com<ID3D11Texture2D>,
        layout: &Nv12Layout,
        draw_pointer: bool,
    ) -> io::Result<Option<Texture>> {
        let pointer = if draw_pointer {
            self.cursor.pointer(layout, self.origin, self.display_size)
        } else {
            Ok(None)
        };
        let overlay = match pointer {
            // A stale handle, like an inverted icon, needs a clean background
            // for the compositor to try drawing in memory.
            Err(_) => return Ok(None),
            Ok(Some((shape, rect))) => {
                let Ok(Icon::Blend(view)) = self.icon(converter, device, shape, rect) else {
                    return Ok(None);
                };
                Some((view, rect))
            }
            Ok(None) => {
                self.icon = None;
                None
            }
        };
        converter.render_texture(pool, desktop, overlay).map(Some)
    }

    /// The view retains the texture. A move changes only the destination
    /// rectangle, and an inverted shape needs no further sampling either.
    fn icon(
        &mut self,
        converter: &Converter,
        device: &Com<ID3D11Device>,
        shape: CursorShape,
        rect: RECT,
    ) -> io::Result<&Icon> {
        if self.icon.as_ref().is_none_or(|(last, _)| shape != *last) {
            let icon = match self.cursor.icon(shape)? {
                Some(pixels) => {
                    let width = (rect.right - rect.left) as usize;
                    let height = (rect.bottom - rect.top) as usize;
                    let texture = bgra_texture(device, width, height, pixels)?;
                    Icon::Blend(converter.input(&texture)?)
                }
                None => Icon::Invert,
            };
            self.icon = Some((shape, icon));
        }
        let (_, icon) = self.icon.as_ref().unwrap();
        Ok(icon)
    }
}

fn bgra_texture(
    device: &Com<ID3D11Device>,
    width: usize,
    height: usize,
    pixels: &[u8],
) -> io::Result<Com<ID3D11Texture2D>> {
    assert_eq!(pixels.len(), width * height * BGRA_BYTES);
    let desc = render_target(width, height, DXGI_FORMAT_B8G8R8A8_UNORM);
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: desc.Width * 4,
        SysMemSlicePitch: 0,
    };
    // SAFETY: The bitmap covers the whole texture in packed BGRA rows.
    created(|out| unsafe { device.CreateTexture2D(&desc, &data, out) })
}

/// The D3D11 video processor set up to turn the BGRA desktop into BT.601
/// limited-range NV12, rotated upright.
struct Converter {
    video_device: Com<ID3D11VideoDevice>,
    video_context: Com<ID3D11VideoContext>,
    enumerator: Com<ID3D11VideoProcessorEnumerator>,
    processor: Com<ID3D11VideoProcessor>,
    can_blend_pointer: bool,
    memory: Option<Memory>,
}

impl Converter {
    fn new(
        device: &Com<ID3D11Device>,
        context: &Com<ID3D11DeviceContext>,
        source: (u32, u32),
        (width, height): (usize, usize),
        rotation: DXGI_MODE_ROTATION,
    ) -> io::Result<Self> {
        let video_device: Com<ID3D11VideoDevice> = device
            .cast()
            .ok_or_else(|| io::Error::other("no video device"))?;
        let video_context: Com<ID3D11VideoContext> = context
            .cast()
            .ok_or_else(|| io::Error::other("no video context"))?;
        let (enumerator, processor) = create_processor(&video_device, source, (width, height))?;
        // SAFETY: The enumerator fills the capability record on success.
        let mut caps = unsafe { mem::zeroed() };
        let known = unsafe { enumerator.GetVideoProcessorCaps(&mut caps) } == S_OK;
        if processor_rotation(rotation).is_some()
            && (!known || caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION == 0)
        {
            return Err(io::Error::other(
                "the video processor cannot rotate the desktop",
            ));
        }
        let converter = Self {
            video_device,
            video_context,
            enumerator,
            processor,
            can_blend_pointer: known
                && caps.MaxInputStreams >= 2
                && caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM != 0,
            memory: None,
        };
        converter.configure(source, (width, height), rotation);
        Ok(converter)
    }

    fn configure(
        &self,
        source: (u32, u32),
        (width, height): (usize, usize),
        rotation: DXGI_MODE_ROTATION,
    ) {
        let (context, processor) = (&self.video_context, self.processor.as_ptr());
        // Full-range RGB in; BT.601 limited-range YCbCr out, as the
        // encoders' streams are tagged.
        let mut input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { bitfield: 0 };
        input.set_RGB_Range(0);
        let mut output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { bitfield: 0 };
        output.set_YCbCr_Matrix(0);
        output.set_Nominal_Range(D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235);
        let source_rect = RECT {
            left: 0,
            top: 0,
            right: source.0 as i32,
            bottom: source.1 as i32,
        };
        let target_rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        unsafe {
            context.VideoProcessorSetStreamFrameFormat(
                processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(processor, 0, FALSE);
            context.VideoProcessorSetStreamColorSpace(processor, 0, &input);
            let _ = context.VideoProcessorSetOutputColorSpace(processor, &output);
            context.VideoProcessorSetStreamSourceRect(processor, 0, TRUE, &source_rect);
            context.VideoProcessorSetStreamDestRect(processor, 0, TRUE, &target_rect);
            context.VideoProcessorSetOutputTargetRect(processor, TRUE, &target_rect);
            if let Some(rotation) = processor_rotation(rotation) {
                let _ = context.VideoProcessorSetStreamRotation(processor, 0, TRUE, rotation);
            }
        }
    }

    fn direct(&self, origin: (i32, i32), display_size: (usize, usize)) -> Option<Direct> {
        if !self.can_blend_pointer {
            return None;
        }
        let cursor = Cursor::new()
            .inspect_err(|err| {
                eprintln!("no GPU pointer overlay ({err}), reading back the desktop");
            })
            .ok()?;
        // SAFETY: This processor supports two streams and per-stream alpha.
        unsafe {
            self.video_context
                .VideoProcessorSetStreamAlpha(self.processor.as_ptr(), 1, TRUE, 1.0);
        }
        Some(Direct {
            cursor,
            origin,
            display_size,
            icon: None,
        })
    }

    fn render_texture(
        &self,
        pool: &Pool,
        desktop: &Com<ID3D11Texture2D>,
        cursor: Option<Overlay<'_>>,
    ) -> io::Result<Texture> {
        let mut frame = pool.take()?;
        let output = self.output(frame.output())?;
        self.convert(desktop, &output, cursor)?;
        Ok(frame)
    }

    fn render_for_readback(
        &mut self,
        device: &Com<ID3D11Device>,
        desktop: &Com<ID3D11Texture2D>,
        layout: &Nv12Layout,
    ) -> io::Result<Com<ID3D11Texture2D>> {
        if self.memory.is_none() {
            let desc = render_target(layout.width, layout.height, DXGI_FORMAT_NV12);
            let texture = create_texture(device, &desc)?;
            let view = self.output(texture.as_ptr())?;
            self.memory = Some(Memory { texture, view });
        }
        let memory = self.memory.as_ref().unwrap();
        self.convert(desktop, &memory.view, None)?;
        Ok(memory.texture.clone())
    }

    fn input(
        &self,
        texture: &Com<ID3D11Texture2D>,
    ) -> io::Result<Com<ID3D11VideoProcessorInputView>> {
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: 0,
            },
        };
        // SAFETY: Both interfaces belong to the same device as the enumerator.
        created(|out| unsafe {
            self.video_device.CreateVideoProcessorInputView(
                texture.as_ptr() as *mut ID3D11Resource,
                self.enumerator.as_ptr(),
                &view_desc,
                out,
            )
        })
    }

    fn output(
        &self,
        texture: *mut ID3D11Texture2D,
    ) -> io::Result<Com<ID3D11VideoProcessorOutputView>> {
        // SAFETY: Both destinations supply a live NV12 render target on this device.
        unsafe {
            let mut desc: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC = mem::zeroed();
            desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
            created(|out| {
                self.video_device.CreateVideoProcessorOutputView(
                    texture.cast(),
                    self.enumerator.as_ptr(),
                    &desc,
                    out,
                )
            })
        }
    }

    fn convert(
        &self,
        desktop: &Com<ID3D11Texture2D>,
        view: &Com<ID3D11VideoProcessorOutputView>,
        cursor: Option<Overlay<'_>>,
    ) -> io::Result<()> {
        let desktop = self.input(desktop)?;
        let processor = self.processor.as_ptr();
        // SAFETY: The views retain their textures through the blit.
        unsafe {
            let mut streams: [D3D11_VIDEO_PROCESSOR_STREAM; 2] = mem::zeroed();
            streams[0].Enable = TRUE;
            streams[0].pInputSurface = desktop.as_ptr();
            let count = if let Some((icon, rect)) = cursor {
                self.video_context
                    .VideoProcessorSetStreamDestRect(processor, 1, TRUE, &rect);
                streams[1].Enable = TRUE;
                streams[1].pInputSurface = icon.as_ptr();
                2
            } else {
                1
            };
            check(self.video_context.VideoProcessorBlt(
                processor,
                view.as_ptr(),
                0,
                count,
                streams.as_ptr(),
            ))
        }
    }
}

fn supports(
    enumerator: &Com<ID3D11VideoProcessorEnumerator>,
    format: DXGI_FORMAT,
    usage: u32,
) -> io::Result<()> {
    let mut flags = 0;
    check(unsafe { enumerator.CheckVideoProcessorFormat(format, &mut flags) })?;
    if flags & usage == 0 {
        return Err(io::Error::other(format!(
            "format {format} is not supported"
        )));
    }
    Ok(())
}

fn processor_rotation(rotation: DXGI_MODE_ROTATION) -> Option<D3D11_VIDEO_PROCESSOR_ROTATION> {
    match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_90),
        DXGI_MODE_ROTATION_ROTATE180 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_180),
        DXGI_MODE_ROTATION_ROTATE270 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_270),
        _ => None,
    }
}

/// GDI capture of one display into a top-down BGRA bitmap.
/// It has no damage and no pointer, and its first picture always comes, also of
/// a desktop that does not change.
pub struct Gdi {
    size: (usize, usize),
    screen: HDC,
    /// The bitmap that BitBlt copies the screen into.
    surface: Surface,
    /// The last delivered frame: GDI reports no damage, so an unchanged
    /// frame counts as no new frame.
    last: Vec<u8>,
}

impl Gdi {
    fn new(target: &Target) -> io::Result<Self> {
        let surface = Surface::new()?;
        let name: Vec<u16> = target.name.encode_utf16().chain([0]).collect();
        let screen = unsafe { CreateDCW(name.as_ptr(), ptr::null(), ptr::null(), ptr::null()) };
        if screen.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            size: target.size,
            screen,
            surface,
            last: Vec::new(),
        })
    }
}

impl Bitmap for Gdi {
    fn invalidate(&mut self) {
        self.last = Vec::new();
    }

    /// GDI reports no damage, so an unchanged frame waits out `timeout`
    /// before the next pass compares again.
    fn grab(
        &mut self,
        timeout: Duration,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
    ) -> io::Result<Grab> {
        let started = Instant::now();
        let changed_us = now_us();
        let (width, height) = self.size;
        let scaled = (layout.width, layout.height) != (width & !1, height & !1);
        let (dw, dh) = if scaled {
            (layout.width, layout.height)
        } else {
            self.size
        };
        self.surface.resize(dw, dh)?;
        let (dc, src, flags) = (self.surface.dc(), self.screen, SRCCOPY | CAPTUREBLT);
        let (sw, sh, ow, oh) = (width as i32, height as i32, dw as i32, dh as i32);
        let copied = unsafe {
            if scaled {
                SetStretchBltMode(dc, HALFTONE);
                StretchBlt(dc, 0, 0, ow, oh, src, 0, 0, sw, sh, flags)
            } else {
                BitBlt(dc, 0, 0, sw, sh, src, 0, 0, flags)
            }
        };
        if copied == FALSE {
            return Err(io::Error::last_os_error());
        }
        unsafe { GdiFlush() };
        let stride = dw * BGRA_BYTES;
        let bgra = self.surface.pixels();
        if self.last == *bgra {
            std::thread::sleep(timeout.saturating_sub(started.elapsed()));
            return Ok(Grab::Unchanged { moved_us: None });
        }
        self.last.clear();
        self.last.extend_from_slice(bgra);
        let converted = Instant::now();
        nv12.resize(layout.buffer_len(), 0);
        bgra_to_nv12(&self.last, stride, nv12, layout, Rect::whole(layout));
        Ok(Grab::Frame {
            pixels: Pixels {
                nv12: Image::Memory(mem::take(nv12)),
                dxgi: None,
                changed_us,
            },
            convert: converted.elapsed(),
        })
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe { DeleteDC(self.screen) };
    }
}

#[cfg(test)]
mod hardware {
    use super::*;
    use crate::protocol::VideoCodec;
    use crate::video::{ram::VideoEncoder, scene::Scene, QualityTarget};

    #[test]
    #[ignore = "requires NVENC and a D3D11 video processor"]
    fn nvenc_keeps_the_pointer_on_repeats() {
        check_repeat("h264_nvenc");
    }

    #[test]
    #[ignore = "requires AMF and a D3D11 video processor"]
    fn amf_keeps_the_pointer_on_repeats() {
        check_repeat("h264_amf");
    }

    fn check_repeat(name: &'static str) {
        let size = (1920, 1080);
        let mut encoder =
            VideoEncoder::with(name, VideoCodec::H264, size, QualityTarget::default())
                .expect("encoder encodes a blank picture");
        let layout = encoder.nv12_layout();
        let pool = encoder.texture_pool().expect("a renderable D3D11 pool");
        let device = pool.device();
        let context = immediate_context(&device);
        let source = (size.0 as u32, size.1 as u32);
        let converter = Converter::new(&device, &context, source, size, 0).unwrap();
        converter.direct((0, 0), size).unwrap();

        let black = bgra_texture(&device, size.0, size.1, &vec![0; size.0 * size.1 * 4]).unwrap();
        // A white pointer with a transparent top half over a black desktop.
        let mut pixels = [255; 32 * 32 * 4];
        for pixel in pixels[..32 * 16 * 4].chunks_exact_mut(4) {
            pixel[3] = 0;
        }
        let white = bgra_texture(&device, 32, 32, &pixels).unwrap();
        let white = converter.input(&white).unwrap();
        let rect = RECT {
            left: 0,
            top: 0,
            right: 32,
            bottom: 32,
        };
        let first = converter
            .render_texture(&pool, &black, Some((&white, rect)))
            .unwrap();
        let first = Arc::new(first);
        let picture = Image::Texture(Arc::clone(&first));
        let scene = Scene {
            changed_us: None,
            pointer: true,
        };
        // The viewer never saw the probe. Its first texture needs an IDR too.
        let keyframe = |encoder: &mut VideoEncoder, pts| {
            let mut packets = encoder.encode(Some((&picture, scene)), pts).unwrap();
            assert_eq!(packets.len(), 1);
            let unit = encoder.unit(packets.pop().unwrap()).unwrap();
            assert!(unit.idr && unit.has_parameter_sets);
        };
        keyframe(&mut encoder, 0);
        let (next, snapshot) = std::thread::scope(|scope| {
            let snapshot = scope.spawn(|| first.snapshot(layout).unwrap());
            let next = Pool::with_lock(Some(&pool), || {
                converter.render_texture(&pool, &black, None).unwrap()
            });
            (next, snapshot.join().unwrap())
        });
        let inside = 24 * layout.y_stride + 16;
        assert!(snapshot[inside] > 220 && snapshot[16] < 30);
        let background = next.snapshot(layout).unwrap();
        assert!(background[inside] < 30);
        encoder.request_keyframe();
        keyframe(&mut encoder, 17);

        // A memory picture uses the same encoder after the GPU repeat.
        assert_eq!(
            encoder
                .encode(Some((&Image::Memory(background), scene)), 34)
                .unwrap()
                .len(),
            1
        );
    }
}
