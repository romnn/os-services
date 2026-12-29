//! sway honors a mapped surface even when it is hidden. In the background
//! the pixel leaves fullscreen programs eligible for direct scanout.

use super::{display_socket, Request, NAME};
use std::{env, error::Error, path::PathBuf};
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_surface::WlSurface,
    },
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::{
    idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
        zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
    },
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Event, ZwlrLayerSurfaceV1},
};

/// Map the surface before asking the compositor to keep the display on.
pub(super) fn inhibit(viewer: &Request) -> Result<(), Box<dyn Error>> {
    let mut path = PathBuf::from(env::var_os("WAYLAND_DISPLAY").ok_or("no Wayland display")?);
    if path.is_relative() {
        let directory = env::var_os("XDG_RUNTIME_DIR").ok_or("no runtime directory")?;
        path = PathBuf::from(directory).join(path);
    }
    let connection = Connection::from_socket(display_socket(viewer, path)?)?;
    let (globals, mut queue) = registry_queue_init::<Compositor>(&connection)?;
    let handle = queue.handle();
    let idle: ZwpIdleInhibitManagerV1 = globals.bind(&handle, 1..=1, ())?;
    let layers: ZwlrLayerShellV1 = globals.bind(&handle, 1..=1, ())?;
    let surfaces: WlCompositor = globals.bind(&handle, 1..=1, ())?;
    let pixels: WpSinglePixelBufferManagerV1 = globals.bind(&handle, 1..=1, ())?;
    let empty = surfaces.create_region(&handle, ());
    let pixel = pixels.create_u32_rgba_buffer(0, 0, 0, 0, &handle, ());
    let mut state = Compositor { answer: None };
    loop {
        // A monitor can disappear while the viewer is connected. Let sway
        // choose another one as soon as there is one.
        while !globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface == "wl_output"))
        {
            queue.blocking_dispatch(&mut state)?;
        }
        let surface = surfaces.create_surface(&handle, ());
        surface.set_input_region(Some(&empty));
        let layer =
            layers.get_layer_surface(&surface, None, Layer::Background, NAME.into(), &handle, ());
        layer.set_size(1, 1);
        surface.commit();

        let mut inhibitor = None;
        loop {
            queue.blocking_dispatch(&mut state)?;
            match state.answer.take() {
                Some(Event::Configure { serial, .. }) => {
                    layer.ack_configure(serial);
                    // Only after the first configure may the surface have a buffer.
                    if inhibitor.is_none() {
                        surface.attach(Some(&pixel), 0, 0);
                        surface.commit();
                        inhibitor = Some(idle.create_inhibitor(&surface, &handle, ()));
                    }
                }
                Some(Event::Closed) => break,
                _ => {}
            }
        }
        if let Some(inhibitor) = inhibitor {
            inhibitor.destroy();
        }
        layer.destroy();
        surface.destroy();
        queue.roundtrip(&mut state)?;
    }
}

struct Compositor {
    answer: Option<Event>,
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Compositor {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.answer = Some(event);
    }
}

delegate_noop!(Compositor: ignore WlCompositor);
delegate_noop!(Compositor: ignore WlSurface);
delegate_noop!(Compositor: ignore WlRegion);
delegate_noop!(Compositor: ignore WlBuffer);
delegate_noop!(Compositor: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(Compositor: ignore ZwlrLayerShellV1);
delegate_noop!(Compositor: ignore ZwpIdleInhibitManagerV1);
delegate_noop!(Compositor: ignore ZwpIdleInhibitorV1);

impl Dispatch<WlRegistry, GlobalListContents> for Compositor {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
