//! Copies of an output in a pixmap, which stays on the graphics card.

use super::Screen;
use std::{
    error::Error,
    os::fd::{AsRawFd, RawFd},
};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    protocol::{
        dri3::ConnectionExt as _,
        sync::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _, CreateGCAux, Gcontext, SubwindowMode},
    },
    utils::RawFdContainer,
};

/// A pixmap of the X server with the size of the output's area.
pub struct Pixmap {
    pub id: xproto::Pixmap,
    gc: Gcontext,
    fence: sync::Fence,
}

impl Pixmap {
    /// A pixmap and its memory on the graphics card. None under a driver without
    /// DRI3, such as one that draws in main memory.
    pub fn shared(screen: &Screen) -> Result<Option<(Self, Buffer)>, Box<dyn Error>> {
        let dri3 = screen.connection.extension_information("DRI3")?;
        if dri3.is_none() {
            return Ok(None);
        }
        let pixmap = Self::new(screen)?;
        let buffer = pixmap.buffer(screen)?;
        Ok(Some((pixmap, buffer)))
    }

    pub fn new(screen: &Screen) -> Result<Self, Box<dyn Error>> {
        let connection = &screen.connection;
        connection.sync_initialize(3, 1)?.reply()?;
        let (root, depth) = (screen.root.root, screen.root.root_depth);
        let (width, height) = (screen.shown.area.width, screen.shown.area.height);
        let id = connection.generate_id()?;
        connection
            .create_pixmap(depth, id, root, width as u16, height as u16)?
            .check()?;
        // The windows of the desktop are children of the root window.
        let gc = connection.generate_id()?;
        let options = CreateGCAux::new()
            .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS)
            .graphics_exposures(0);
        connection.create_gc(gc, id, &options)?.check()?;
        let fence = connection.generate_id()?;
        connection.sync_create_fence(root, fence, false)?.check()?;
        Ok(Self { id, gc, fence })
    }

    /// Copies what the output shows into the pixmap, and returns when the GPU
    /// has finished, or orders whoever reads the pixmap's `Buffer` after it.
    /// False as `Screen::finish_copy` says.
    pub fn copy(&self, screen: &mut Screen) -> Result<bool, Box<dyn Error>> {
        screen.start_copy()?;
        let (connection, root) = (&screen.connection, screen.root.root);
        let area = screen.shown.area;
        let (x, y) = (area.x as i16, area.y as i16);
        let (width, height) = (area.width as u16, area.height as u16);
        connection.copy_area(root, self.id, self.gc, x, y, 0, 0, width, height)?;
        // The server holds back the next request until the fence triggers, so
        // the answer to that says that the copy is there.
        connection.sync_trigger_fence(self.fence)?;
        connection.sync_await_fence(&[self.fence])?;
        connection.sync_reset_fence(self.fence)?;
        screen.finish_copy(true, screen.draws_pointer)
    }

    fn buffer(&self, screen: &Screen) -> Result<Buffer, Box<dyn Error>> {
        let connection = &screen.connection;
        // The amdgpu driver has version 1.0, and the server answers the request
        // of 1.2 for it too. It says then that the modifier is unknown.
        connection.dri3_query_version(1, 2)?.reply()?;
        let device = connection
            .dri3_open(screen.root.root, 0)?
            .reply()?
            .device_fd;
        let pixmap = connection.dri3_buffers_from_pixmap(self.id)?.reply()?;
        Ok(Buffer {
            device,
            width: pixmap.width.into(),
            height: pixmap.height.into(),
            depth: pixmap.depth,
            modifier: pixmap.modifier,
            strides: pixmap.strides,
            offsets: pixmap.offsets,
            dma_bufs: pixmap.buffers,
        })
    }
}

/// A buffer on the graphics card that a program can share.
pub struct Buffer {
    /// The graphics card, which draws the X screen.
    device: RawFdContainer,
    pub width: u32,
    pub height: u32,
    /// The bits of a pixel that count.
    pub depth: u8,
    pub modifier: u64,
    /// For each plane. A second one has the state of a compressed first one.
    pub strides: Vec<u32>,
    pub offsets: Vec<u32>,
    dma_bufs: Vec<RawFdContainer>,
}

impl Buffer {
    pub fn device(&self) -> RawFd {
        self.device.as_raw_fd()
    }

    /// The dma-buf of each plane.
    pub fn dma_bufs(&self) -> Vec<RawFd> {
        self.dma_bufs.iter().map(AsRawFd::as_raw_fd).collect()
    }
}
