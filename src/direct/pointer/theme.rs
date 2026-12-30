//! Matches a KMS cursor image to the hotspot in a desktop theme.

use super::Shape;
use crate::video::kms::CursorImage;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    thread,
};

type Point = (i32, i32);
type Raster = (i32, Vec<u32>);
type Theme = HashMap<Raster, Option<Point>>;

static DESKTOP_THEME: OnceLock<Theme> = OnceLock::new();
/// The largest image side the viewer accepts from `guestPointer`.
const MOST_PIXELS: i32 = 512;

pub(super) fn start_loading() {
    if let Err(error) = thread::Builder::new()
        .name("cursor-theme".into())
        .spawn(|| DESKTOP_THEME.get_or_init(desktop_theme))
    {
        eprintln!("direct: cannot start loading the cursor theme: {error}");
    }
}

/// Keeps the last plane image so that a move needs no matching or PNG encoding.
#[derive(Default)]
pub(in crate::direct) struct Matcher {
    size: (i32, i32),
    pixels: Vec<u32>,
    message: Option<Arc<Value>>,
}

impl Matcher {
    pub(in crate::direct) fn message(
        &mut self,
        image: CursorImage<'_>,
        axes: Axes,
        native: (usize, usize),
        stream: (usize, usize),
    ) -> Option<&Arc<Value>> {
        let theme = DESKTOP_THEME.get()?;
        if self.size != image.size || self.pixels != image.pixels {
            self.size = image.size;
            self.pixels.clear();
            self.pixels.extend_from_slice(image.pixels);
            self.message = identify(theme, image.size, image.pixels, axes)
                .and_then(|shape| scale(shape, native, stream).message())
                .map(Arc::new);
        }
        self.message.as_ref()
    }
}

fn desktop_theme() -> Theme {
    let roots = theme_roots();
    let name = env::var("XCURSOR_THEME")
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(configured_theme);
    load(&roots, name.as_deref().unwrap_or("default"))
}

fn configured_theme() -> Option<String> {
    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let is = |name| {
        desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case(name))
    };
    if is("KDE") {
        let path = dirs::config_dir()?.join("kcminputrc");
        return kde_theme(&fs::read_to_string(path).ok()?).map(str::to_owned);
    }
    if is("GNOME") {
        let setting = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "cursor-theme"])
            .output()
            .ok()?;
        if setting.status.success() {
            let setting = String::from_utf8(setting.stdout).ok()?;
            return Some(
                setting
                    .trim()
                    .strip_prefix('\'')?
                    .strip_suffix('\'')?
                    .into(),
            );
        }
    }
    None
}

fn kde_theme(config: &str) -> Option<&str> {
    config
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Mouse]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key.trim() == "cursorTheme").then(|| value.trim()))
        .filter(|value| !value.is_empty())
}

fn theme_roots() -> Vec<PathBuf> {
    if let Some(paths) = env::var_os("XCURSOR_PATH").filter(|paths| !paths.is_empty()) {
        return env::split_paths(&paths)
            .filter(|path| !path.as_os_str().is_empty())
            .filter_map(|path| match path.strip_prefix("~") {
                Ok(relative) => Some(dirs::home_dir()?.join(relative)),
                Err(_) => Some(path),
            })
            .collect();
    }
    let data = dirs::data_dir().map(|path| path.join("icons"));
    let home = dirs::home_dir().map(|path| path.join(".icons"));
    let system = env::var_os("XDG_DATA_DIRS")
        .filter(|paths| !paths.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data.into_iter()
        .chain(home)
        .chain(
            env::split_paths(&system)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("icons")),
        )
        .chain([
            "/usr/share/pixmaps".into(),
            "/usr/share/cursors/xorg-x11".into(),
        ])
        .collect()
}

fn load(roots: &[PathBuf], name: &str) -> Theme {
    let (mut themes, mut files, mut images) = (HashSet::new(), HashSet::new(), Theme::new());
    let mut pending = vec![name.to_owned()];
    while let Some(name) = pending.pop() {
        if !matches!(
            Path::new(&name).components().next(),
            Some(std::path::Component::Normal(_))
        ) || name.contains('/')
            || !themes.insert(name.clone())
        {
            continue;
        }
        for root in roots {
            let folder = root.join(&name);
            let index = fs::read_to_string(folder.join("index.theme")).unwrap_or_default();
            pending.extend(
                index
                    .lines()
                    .filter_map(|line| line.split_once('='))
                    .filter(|(key, _)| key.trim() == "Inherits")
                    .flat_map(|(_, names)| names.split([',', ';']).map(str::trim))
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
            );
            if let Ok(entries) = fs::read_dir(folder.join("cursors")) {
                for path in entries
                    .flatten()
                    .filter_map(|file| file.path().canonicalize().ok())
                {
                    if path.is_file() && files.insert(path.clone()) {
                        read_images(&path, &mut images);
                    }
                }
            }
        }
    }
    images
}

fn read_images(path: &Path, theme: &mut Theme) {
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    for image in xcursor::parser::parse_xcursor_stream(&mut file).unwrap_or_default() {
        // The parser exposes the file bytes. Xcursor stores ARGB words in
        // little-endian order.
        let pixels: Vec<_> = image
            .pixels_rgba
            .chunks_exact(4)
            .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
            .collect();
        if let Some((raster, (left, top))) = crop(image.width as i32, &pixels) {
            let hot = (image.xhot as i32 - left, image.yhot as i32 - top);
            let entry = theme.entry(raster).or_insert(Some(hot));
            if *entry != Some(hot) {
                *entry = None;
            }
        }
    }
}

/// Transparent borders are padding. The offset is needed even if the hotspot
/// points into the padding.
fn crop(width: i32, pixels: &[u32]) -> Option<(Raster, Point)> {
    let (mut left, mut right, mut top, mut bottom) = (width, 0, i32::MAX, 0);
    for (i, _) in pixels.iter().enumerate().filter(|(_, p)| *p >> 24 != 0) {
        let (x, y) = (i as i32 % width, i as i32 / width);
        (left, right, top, bottom) = (left.min(x), right.max(x), top.min(y), bottom.max(y));
    }
    (top != i32::MAX).then(|| {
        let mut visible = Vec::new();
        for row in top..=bottom {
            let start = (row * width + left) as usize;
            visible.extend(
                pixels[start..start + (right - left + 1) as usize]
                    .iter()
                    .map(|&p| if p >> 24 == 0 { 0 } else { p }),
            );
        }
        ((right - left + 1, visible), (left, top))
    })
}

/// How the captured picture's axes run along the logical desktop's axes.
#[derive(Clone, Copy)]
pub(in crate::direct) struct Axes {
    pub swap: bool,
    pub flip_x: bool,
    pub flip_y: bool,
}

fn identify(theme: &Theme, (w, h): Point, pixels: &[u32], axes: Axes) -> Option<Shape> {
    let to_frame = |(x, y)| {
        let (x, y) = if axes.swap { (y, x) } else { (x, y) };
        let x = if axes.flip_x { w - 1 - x } else { x };
        let y = if axes.flip_y { h - 1 - y } else { y };
        (x, y)
    };
    let width = if axes.swap { h } else { w };
    let logical: Vec<_> = (0..w * h)
        .map(|i| {
            let (x, y) = to_frame((i % width, i / width));
            pixels[(y * w + x) as usize]
        })
        .collect();
    let (raster, (left, top)) = crop(width, &logical)?;
    let (x, y) = (*theme.get(&raster)?)?;
    let (x, y) = to_frame((x + left, y + top));
    if !(0..w).contains(&x) || !(0..h).contains(&y) {
        return None;
    }
    let rows = raster.1.len() as i32 / raster.0;
    let (a, b) = to_frame((left, top));
    let (c, d) = to_frame((left + raster.0 - 1, top + rows - 1));
    // Keep the hotspot even if it is in the transparent padding.
    let (left, top) = (a.min(c).min(x), b.min(d).min(y));
    let (width, height) = (a.max(c).max(x) - left + 1, b.max(d).max(y) - top + 1);
    if width > MOST_PIXELS || height > MOST_PIXELS {
        return None;
    }
    Some(Shape {
        width: width as u32,
        height: height as u32,
        hot_spot: ((x - left) as u32, (y - top) as u32),
        pixels: (top..top + height)
            .flat_map(|row| {
                let start = (row * w + left) as usize;
                &pixels[start..start + width as usize]
            })
            .flat_map(|p| p.rotate_left(8).to_be_bytes())
            .collect(),
    })
}

/// Matches the projection from the scanout to the encoded picture on each axis.
fn scale(shape: Shape, native: (usize, usize), stream: (usize, usize)) -> Shape {
    if native == stream {
        return shape;
    }
    let round = |pixels, from, to| (pixels * to + from / 2) / from;
    let width = round(shape.width as usize, native.0, stream.0).max(1);
    let height = round(shape.height as usize, native.1, stream.1).max(1);
    let x = round(shape.hot_spot.0 as usize, native.0, stream.0).min(width - 1);
    let y = round(shape.hot_spot.1 as usize, native.1, stream.1).min(height - 1);
    let pixels = (0..height)
        .flat_map(|row| {
            let source_row = (2 * row + 1) * shape.height as usize / (2 * height);
            (0..width).map(move |col| {
                let source_col = (2 * col + 1) * shape.width as usize / (2 * width);
                4 * (source_row * shape.width as usize + source_col)
            })
        })
        .flat_map(|start| &shape.pixels[start..start + 4])
        .copied()
        .collect();
    Shape {
        width: width as u32,
        height: height as u32,
        hot_spot: (x as u32, y as u32),
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0x8080_0000;
    const BLUE: u32 = 0xff00_00ff;

    fn write_cursor(path: &Path, xhot: u32) {
        let kind = 0xfffd_0002;
        let header = [16u32, 0x0001_0000, 2];
        let contents = [kind, 1, 40, kind, 3, 80];
        let small = [36, kind, 1, 1, 1, 1, 0, 0, 0, RED];
        let large = [36, kind, 3, 1, 3, 1, xhot, 0, 0, 0, RED, BLUE];
        let mut bytes = b"Xcur".to_vec();
        bytes.extend(
            header
                .into_iter()
                .chain(contents)
                .chain(small)
                .chain(large)
                .flat_map(u32::to_le_bytes),
        );
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn an_inherited_cursor_keeps_its_hotspot_through_padding_and_rotation() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        fs::create_dir(root.join("child")).unwrap();
        fs::create_dir_all(root.join("parent/cursors")).unwrap();
        fs::write(
            root.join("child/index.theme"),
            "[Icon Theme]\nInherits = parent\n",
        )
        .unwrap();
        write_cursor(&root.join("parent/cursors/example"), 2);
        let load_theme = || load(&[root.to_owned()], "child");
        let rotated = || Axes {
            swap: true,
            flip_x: false,
            flip_y: true,
        };
        let plane = [0, BLUE, 0, RED, 0, 0];
        let theme = load_theme();
        assert_eq!(theme.len(), 2);
        let Some(shape) = identify(&theme, (2, 3), &plane, rotated()) else {
            panic!("the plane matches the inherited cursor");
        };
        assert_eq!((shape.width, shape.height, shape.hot_spot), (1, 2, (0, 0)));
        assert_eq!(&shape.pixels[4..8], &[128, 0, 0, 128]);
        assert_eq!(identify(&theme, (2, 3), &[RED; 6], rotated()), None);
        assert_eq!(identify(&theme, (2, 3), &[0; 6], rotated()), None);

        write_cursor(&root.join("parent/cursors/conflict"), 1);
        assert_eq!(identify(&load_theme(), (2, 3), &plane, rotated()), None);
    }

    #[test]
    fn transparent_padding_that_contains_the_hotspot_is_kept() {
        let theme = Theme::from([((2, vec![RED, BLUE]), Some((-1, 0)))]);
        let axes = Axes {
            swap: true,
            flip_x: false,
            flip_y: true,
        };
        let plane = [0, BLUE, 0, RED, 0, 0];
        let Some(shape) = identify(&theme, (2, 3), &plane, axes) else {
            panic!("the hotspot is inside the plane's padding");
        };
        assert_eq!((shape.width, shape.height, shape.hot_spot), (1, 3, (0, 2)));
    }

    #[test]
    fn a_smaller_stream_scales_the_shape_and_hotspot_in_picture_axes() {
        let shape = Shape {
            width: 8,
            height: 4,
            hot_spot: (4, 2),
            pixels: (0..32).flat_map(|red| [red, 0, 0, 255]).collect(),
        };
        let shape = scale(shape, (1920, 1080), (960, 810));
        assert_eq!((shape.width, shape.height, shape.hot_spot), (4, 3, (2, 2)));
        assert_eq!(shape.pixels.len(), 4 * 3 * 4);
        assert_eq!(&shape.pixels[..4], &[1, 0, 0, 255]);
        assert_eq!(&shape.pixels[44..], &[31, 0, 0, 255]);
    }

    #[test]
    fn kde_reads_the_cursor_theme_from_its_mouse_section() {
        assert_eq!(
            kde_theme(
                "[Icons]\ncursorTheme=no\n[Mouse]\ncursorTheme = Breeze\n[Other]\ncursorTheme=no"
            ),
            Some("Breeze")
        );
        assert_eq!(kde_theme("[Mouse]\n[Other]\ncursorTheme=no"), None);
    }
}
