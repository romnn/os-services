//! A test of the copies on a real X server while its monitors are arranged anew.
//! docs/development.md says how to run it.

use super::{list_outputs, Memory, Pixmap, Reach, Screen};
use crate::video::display::Area;
use std::process::Command;
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat, WindowClass,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Larger than the X screen in every arrangement.
const CANVAS: (u16, u16) = (4096, 3072);

/// The color of a pixel of the X screen, which tells its place.
fn color(x: i32, y: i32) -> [u8; 4] {
    let (fine_x, fine_y) = ((x & 15) as u8, (y & 15) as u8);
    [fine_x << 4 | fine_y, (y >> 4) as u8, (x >> 4) as u8, 0]
}

/// The rows of the canvas, as XRGB8888.
fn canvas() -> Vec<u8> {
    let (width, height) = CANVAS;
    let row = |y| (0..width).flat_map(move |x| color(x.into(), y));
    (0..height.into()).flat_map(row).collect()
}

/// Covers the X screen, also when it grows, with a window that shows the canvas.
/// It is there as long as the connection.
fn paint(server: &str, canvas: &[u8]) -> RustConnection {
    let (connection, screen) = x11rb::connect(Some(server)).unwrap();
    let screen = connection.setup().roots[screen].clone();
    let (width, height) = CANVAS;
    let depth = screen.root_depth;
    let [pixmap, gc, window] = [(); 3].map(|()| connection.generate_id().unwrap());
    connection
        .create_pixmap(depth, pixmap, screen.root, width, height)
        .unwrap();
    connection
        .create_gc(gc, pixmap, &CreateGCAux::new())
        .unwrap();
    for (y, row) in canvas.chunks_exact(usize::from(width) * 4).enumerate() {
        let format = ImageFormat::Z_PIXMAP;
        connection
            .put_image(format, pixmap, gc, width, 1, 0, y as i16, 0, depth, row)
            .unwrap();
    }
    let options = CreateWindowAux::new()
        .override_redirect(1)
        .background_pixmap(pixmap);
    let (class, visual) = (WindowClass::INPUT_OUTPUT, screen.root_visual);
    connection
        .create_window(
            depth,
            window,
            screen.root,
            0,
            0,
            width,
            height,
            0,
            class,
            visual,
            &options,
        )
        .unwrap();
    connection.map_window(window).unwrap();
    connection.sync().unwrap();
    connection
}

/// Checks that a picture of `size` shows `area` of the canvas, and nothing else.
#[track_caller]
fn check(pixels: &mut [u8], (width, height): (u32, u32), area: Area, canvas: &[u8]) {
    assert_eq!(pixels.len(), width as usize * height as usize * 4);
    // The fourth byte has no meaning.
    pixels
        .iter_mut()
        .skip(3)
        .step_by(4)
        .for_each(|unused| *unused = 0);
    let as_it_is = (width, height) == (area.width, area.height);
    for (y, row) in (0..height).zip(pixels.chunks_exact(width as usize * 4)) {
        if as_it_is {
            let start = (area.y + y as i32) as usize * usize::from(CANVAS.0) + area.x as usize;
            let expected = &canvas[start * 4..][..row.len()];
            assert!(row == expected, "row {y} of {area:?} is of another place");
            continue;
        }
        let y = area.y + ((f64::from(y) + 0.5) * f64::from(area.height) / f64::from(height)) as i32;
        for (x, pixel) in (0..width).zip(row.chunks_exact(4)) {
            let x = (f64::from(x) + 0.5) * f64::from(area.width) / f64::from(width);
            let expected = color(area.x + x as i32, y);
            // An enlarged picture repeats its pixels. The coarse part of the place
            // survives a smaller one.
            let near = |channel: usize| pixel[channel].abs_diff(expected[channel]) <= 1;
            assert!(
                pixel == expected || width <= area.width && near(1) && near(2),
                "{pixel:?} is not {expected:?} of {area:?}"
            );
        }
    }
}

/// An open capture of an output, which copies it into memory or into a pixmap.
struct Copies {
    screen: Screen,
    target: Target,
}

enum Target {
    Memory(Memory),
    Pixmap(Pixmap),
}

impl Copies {
    /// One capture for each kind of copy. None of an output that is off.
    fn open(server: &str, output: &str) -> Vec<Self> {
        let targets: [fn(&Screen) -> Target; 2] = [
            |screen| Target::Memory(Memory::new(screen, screen.shown().size).unwrap()),
            |screen| Target::Pixmap(Pixmap::new(screen).unwrap()),
        ];
        let open = |target: fn(&Screen) -> Target| {
            let screen = Screen::open(Some(server), output).unwrap()?;
            let target = target(&screen);
            Some(Self { screen, target })
        };
        targets.into_iter().filter_map(open).collect()
    }

    /// Copies the output and checks the copy. False when the capture has none, as the
    /// output shows something else.
    #[track_caller]
    fn copy(&mut self, canvas: &[u8]) -> bool {
        let screen = &mut self.screen;
        let area = screen.shown().area;
        let copied = match &mut self.target {
            Target::Memory(memory) => {
                let copied = memory.copy(screen, false).unwrap();
                if copied {
                    let size = memory.size();
                    check(memory.pixels(), size, area, canvas);
                }
                copied
            }
            Target::Pixmap(pixmap) => {
                let copied = pixmap.copy(screen).unwrap();
                if copied {
                    let (width, height) = (area.width as u16, area.height as u16);
                    let format = ImageFormat::Z_PIXMAP;
                    let connection = &screen.connection;
                    let image = connection.get_image(format, pixmap.id, 0, 0, width, height, !0);
                    let mut image = image.unwrap().reply().unwrap().data;
                    check(&mut image, (area.width, area.height), area, canvas);
                }
                copied
            }
        };
        if copied {
            // A monitor can keep its pixels while another one changes the
            // part of the mouse range that reaches it.
            let root = screen.connection.get_geometry(screen.root.root).unwrap();
            let root = root.reply().unwrap();
            let desktop = Area {
                width: root.width.into(),
                height: root.height.into(),
                ..Area::default()
            };
            let reach = Reach::new(area, desktop).unwrap();
            assert_eq!(screen.reach(), Some(reach));
        }
        copied
    }
}

/// Runs xrandr with these arguments, where A and B are the two outputs.
fn arrange(server: &str, outputs: &[String], arguments: &str) {
    let named = arguments.split(' ').map(|argument| match argument {
        "A" => &outputs[0],
        "B" => &outputs[1],
        other => other,
    });
    let mut command = Command::new("xrandr");
    // Without a resolution, xrandr works out a smaller size in millimeters each
    // time, and at zero the server refuses it.
    command
        .args(["--display", server, "--dpi", "96"])
        .args(named);
    let done = command.output().expect("xrandr is not installed");
    assert!(done.status.success(), "{command:?}: {done:?}");
}

/// The arguments of xrandr for each arrangement, and what A and B show in it. Both
/// have the mode of the arrangement before when the arguments name none.
fn arrangements() -> [(String, [Option<Area>; 2]); 11] {
    let area = |x, y, width, height| {
        Some(Area {
            x,
            y,
            width,
            height,
        })
    };
    let (a, b) = ("--output A --mode 1280x720", "--output B --mode 1024x768");
    let same = "--output A --mode 1024x768";
    let plain = "--rotate normal --scale 1x1";
    [
        (
            format!("{a} {plain} --pos 0x0 --primary {b} {plain} --pos 1280x0"),
            [area(0, 0, 1280, 720), area(1280, 0, 1024, 768)],
        ),
        (
            "--output B --primary".into(),
            [area(0, 0, 1280, 720), area(1280, 0, 1024, 768)],
        ),
        (
            format!("{a} {plain} --pos 0x768 {b} {plain} --pos 128x0"),
            [area(0, 768, 1280, 720), area(128, 0, 1024, 768)],
        ),
        (
            format!("{a} --rotate left --scale 1x1 --pos 1024x0 {b} {plain} --pos 0x40"),
            [area(1024, 0, 720, 1280), area(0, 40, 1024, 768)],
        ),
        (
            format!("{a} --rotate inverted --scale 1.5x1.5 --pos 1024x0 {b} {plain} --pos 0x0"),
            [area(1024, 0, 1920, 1080), area(0, 0, 1024, 768)],
        ),
        // Enlarged, with the pixels of B right beside A.
        (
            format!("{a} --rotate normal --scale 0.5x0.5 --pos 1024x0 {b} {plain} --pos 0x0"),
            [area(1024, 0, 640, 360), area(0, 0, 1024, 768)],
        ),
        (
            format!("{a} {plain} --pos 1024x0 {b} {plain} --pos 0x0"),
            [area(1024, 0, 1280, 720), area(0, 0, 1024, 768)],
        ),
        // Two of one size, and then in each other's place.
        (
            format!("{same} {plain} --pos 0x0 {b} {plain} --pos 1024x0"),
            [area(0, 0, 1024, 768), area(1024, 0, 1024, 768)],
        ),
        (
            format!("{same} {plain} --pos 1024x0 {b} {plain} --pos 0x0"),
            [area(1024, 0, 1024, 768), area(0, 0, 1024, 768)],
        ),
        (
            "--output A --pos 0x0 --output B --off".into(),
            [area(0, 0, 1024, 768), None],
        ),
        (
            format!("{a} {plain} --pos 0x0 {b} {plain} --pos 0x0"),
            [area(0, 0, 1280, 720), area(0, 0, 1024, 768)],
        ),
    ]
}

/// A copy is of one monitor, whole and nothing else, whatever the arrangement. A
/// capture from before a new arrangement has none any more, unless its monitor kept
/// its place.
#[test]
#[ignore = "arranges the monitors of the X server that IPKVM_TEST_DISPLAY names"]
fn a_copy_is_always_of_the_chosen_monitor() {
    let server = &std::env::var("IPKVM_TEST_DISPLAY").unwrap();
    let outputs = list_outputs(Some(server)).unwrap().outputs;
    let outputs: Vec<_> = outputs.into_iter().map(|output| output.name).collect();
    assert!(
        outputs.len() >= 2,
        "two monitors are needed, not {outputs:?}"
    );
    let canvas = &canvas();
    let _window = paint(server, canvas);
    let mut before: [(Option<Area>, Vec<Copies>); 2] = Default::default();
    for (arguments, areas) in arrangements() {
        arrange(server, &outputs, &arguments);
        for ((output, area), (area_before, captures)) in outputs.iter().zip(areas).zip(&mut before)
        {
            for capture in captures.iter_mut() {
                let copied = capture.copy(canvas);
                assert_eq!(copied, area == *area_before, "{output} after {arguments}");
            }
            *captures = Copies::open(server, output);
            let shown = captures.iter().map(|capture| capture.screen.shown().area);
            let expected = area.into_iter().flat_map(|area| [area; 2]);
            assert!(shown.eq(expected), "{output} after {arguments}");
            let all = captures.iter_mut().all(|capture| capture.copy(canvas));
            assert!(all, "{output} after {arguments}");
            *area_before = area;
        }
    }
}
