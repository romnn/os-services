//! Windows displays: the DXGI outputs attached to the desktop, named by their
//! GDI device name (`\\.\DISPLAYn`). Without DXGI, GDI lists them.

use super::{select, BUILT_IN};
use std::{io, mem, ptr};
use winapi::{
    shared::{
        dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IID_IDXGIFactory1},
        dxgi1_2::IDXGIOutput1,
        minwindef::FALSE,
        winerror::S_OK,
    },
    um::{
        unknwnbase::IUnknown,
        wingdi::{
            DEVMODEW, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
            DISPLAYCONFIG_TARGET_DEVICE_NAME, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE,
            DISPLAY_DEVICE_MIRRORING_DRIVER,
        },
        winuser::{EnumDisplayDevicesW, EnumDisplaySettingsExW, ENUM_CURRENT_SETTINGS},
    },
    Interface,
};

/// An owned COM interface pointer.
pub struct Com<T: Interface>(*mut T);

impl<T: Interface> Com<T> {
    /// Takes ownership of a pointer a COM call returned; None for null.
    pub fn new(raw: *mut T) -> Option<Self> {
        (!raw.is_null()).then(|| Self(raw))
    }

    pub fn as_ptr(&self) -> *mut T {
        self.0
    }

    /// Asks the object for another of its interfaces.
    pub fn cast<U: Interface>(&self) -> Option<Com<U>> {
        let mut other = ptr::null_mut();
        let result =
            unsafe { (*(self.0 as *mut IUnknown)).QueryInterface(&U::uuidof(), &mut other) };
        if result == S_OK {
            Com::new(other as *mut U)
        } else {
            None
        }
    }
}

impl<T: Interface> std::ops::Deref for Com<T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0 }
    }
}

impl<T: Interface> Clone for Com<T> {
    fn clone(&self) -> Self {
        unsafe { (*(self.0 as *mut IUnknown)).AddRef() };
        Self(self.0)
    }
}

impl<T: Interface> Drop for Com<T> {
    fn drop(&mut self) {
        unsafe { (*(self.0 as *mut IUnknown)).Release() };
    }
}

/// The DXGI objects that duplicate a display.
pub struct Output {
    pub adapter: Com<IDXGIAdapter1>,
    pub output: Com<IDXGIOutput1>,
}

pub struct Display {
    name: String,
    origin: (i32, i32),
    width: usize,
    height: usize,
    online: bool,
    refresh: select::windows::Refresh,
    monitor: Option<DISPLAYCONFIG_TARGET_DEVICE_NAME>,
    /// None when GDI listed the display.
    pub dxgi: Option<Output>,
}

impl Display {
    /// One snapshot of the active paths gives every display its monitor
    /// and refresh rate, even when Windows is moving displays around.
    pub fn all() -> io::Result<Vec<Self>> {
        let mut displays = Self::outputs();
        for path in select::windows::active_paths() {
            let Some(name) = select::windows::source_name(&path) else {
                continue;
            };
            let Some(display) = displays.iter_mut().find(|display| display.name == name) else {
                continue;
            };
            // A clone has the first monitor's identity and the fastest refresh rate.
            if display.monitor.is_none() {
                display.monitor = select::windows::monitor(&path);
            }
            display.refresh.include(&path);
        }
        Ok(displays)
    }

    /// DXGI needs only the outputs, in GDI's order when both agree on the
    /// number of displays. Otherwise DXGI's list wins.
    fn outputs() -> Vec<Self> {
        let gdi = gdi_displays();
        let mut dxgi = dxgi_displays().unwrap_or_default();
        if dxgi.is_empty() {
            return gdi;
        }
        let position = |display: &Display| {
            gdi.iter()
                .position(|other| other.name == display.name)
                .unwrap_or(usize::MAX)
        };
        if dxgi.len() == gdi.len() {
            dxgi.sort_by_key(position);
        }
        dxgi
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn refresh_hz(&self) -> u32 {
        self.refresh.fastest
    }

    /// The refresh rate to show the viewer, or zero when it varies.
    pub fn fixed_refresh_hz(&self) -> u32 {
        self.refresh.fixed()
    }

    pub fn origin(&self) -> (i32, i32) {
        self.origin
    }

    /// Whether the display is attached to the desktop. GDI lists only
    /// attached displays.
    pub fn is_online(&self) -> bool {
        self.online
    }

    pub fn is_primary(&self) -> bool {
        self.origin == (0, 0)
    }

    /// Windows can give a GDI name to another monitor after an unplug.
    /// Only the path of the device can be saved for another connection.
    pub fn monitor_id(&self) -> Option<String> {
        let id = wide_string(&self.monitor.as_ref()?.monitorDevicePath);
        (!id.is_empty()).then_some(id)
    }

    pub fn title(&self) -> String {
        let title = self
            .monitor
            .as_ref()
            .map(|monitor| match monitor.outputTechnology {
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED => BUILT_IN.into(),
                _ => wide_string(&monitor.monitorFriendlyDeviceName),
            });
        title
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.name.trim_start_matches(r"\\.\").into())
    }
}

fn factory() -> io::Result<Com<IDXGIFactory1>> {
    let mut factory = ptr::null_mut();
    let result = unsafe { CreateDXGIFactory1(&IID_IDXGIFactory1, &mut factory) };
    Com::new(factory as *mut IDXGIFactory1)
        .filter(|_| result == S_OK)
        .ok_or_else(|| io::Error::other(format!("CreateDXGIFactory1 failed: {result:#x}")))
}

fn dxgi_displays() -> io::Result<Vec<Display>> {
    let factory = factory()?;
    let mut displays = Vec::new();
    for adapter_index in 0.. {
        let mut adapter = ptr::null_mut();
        unsafe { factory.EnumAdapters1(adapter_index, &mut adapter) };
        let Some(adapter) = Com::new(adapter) else {
            break;
        };
        for output_index in 0.. {
            let mut output: *mut IDXGIOutput = ptr::null_mut();
            unsafe { adapter.EnumOutputs(output_index, &mut output) };
            let Some(output) = Com::new(output) else {
                break;
            };
            let mut desc = unsafe { mem::zeroed() };
            unsafe { output.GetDesc(&mut desc) };
            let Some(output) = output.cast::<IDXGIOutput1>() else {
                continue;
            };
            let bounds = desc.DesktopCoordinates;
            displays.push(Display {
                name: wide_string(&desc.DeviceName),
                origin: (bounds.left, bounds.top),
                width: (bounds.right - bounds.left) as usize,
                height: (bounds.bottom - bounds.top) as usize,
                online: desc.AttachedToDesktop != FALSE,
                refresh: Default::default(),
                monitor: None,
                dxgi: Some(Output {
                    adapter: adapter.clone(),
                    output,
                }),
            });
        }
    }
    Ok(displays)
}

fn gdi_displays() -> Vec<Display> {
    let mut displays = Vec::new();
    for index in 0.. {
        let mut device: DISPLAY_DEVICEW = unsafe { mem::zeroed() };
        device.cb = mem::size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(ptr::null(), index, &mut device, 0) } == FALSE {
            break;
        }
        if device.StateFlags & DISPLAY_DEVICE_ACTIVE == 0
            || device.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0
        {
            continue;
        }
        let mut mode: DEVMODEW = unsafe { mem::zeroed() };
        mode.dmSize = mem::size_of::<DEVMODEW>() as u16;
        let found = unsafe {
            EnumDisplaySettingsExW(
                device.DeviceName.as_ptr(),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                0,
            )
        };
        if found == FALSE {
            continue;
        }
        let position = unsafe { mode.u1.s2().dmPosition };
        displays.push(Display {
            name: wide_string(&device.DeviceName),
            origin: (position.x, position.y),
            width: mode.dmPelsWidth as usize,
            height: mode.dmPelsHeight as usize,
            online: true,
            refresh: Default::default(),
            monitor: None,
            dxgi: None,
        });
    }
    displays
}

/// The text of a NUL-terminated UTF-16 buffer that Windows filled.
pub(super) fn wide_string(value: &[u16]) -> String {
    let end = value.iter().position(|&c| c == 0).unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}
