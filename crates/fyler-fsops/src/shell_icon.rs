//! Rasterizes a Windows type icon without opening a filesystem entry.
//! Optional local EXE/ICO overrides also reject download-marked files.
//! A missing association icon falls back to a native stock icon.
//! Anchor paints its own local UI glyphs and does not ask the Shell worker.
//! Expanded folders use an original open-folder glyph: Windows 11 may
//! return exactly the same stock raster for SIID_FOLDEROPEN and a closed
//! folder, so the fold state must not depend on that Shell resource.

use fyler_core::shell_menu::ShellIcon;
use std::path::Path;

pub fn render(key: &ShellIcon, individual: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    // Return a deterministic open shape before initializing COM or touching
    // Windows resources. The ordinary closed-folder and file icons retain
    // the native Shell route. This independent route is also testable without
    // a Windows runtime.
    if matches!(key, ShellIcon::Folder { expanded: true }) {
        return Ok(expanded_folder_rgba());
    }
    render_native(key, individual)
}

#[cfg(not(windows))]
fn render_native(_key: &ShellIcon, _path: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("Windows icons are unavailable on this platform")
}

#[cfg(windows)]
fn render_native(key: &ShellIcon, individual: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    use std::mem::size_of;
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::UI::Shell::{
        SHFILEINFOW, SHGFI_ADDOVERLAYS, SHGFI_ICON, SHGFI_LINKOVERLAY, SHGFI_USEFILEATTRIBUTES,
        SHGetFileInfoW,
    };
    use windows::core::PCWSTR;

    let _apartment = crate::openwith::Apartment::new()?;
    let mut flags = SHGFI_ICON | SHGFI_USEFILEATTRIBUTES;
    let path;
    let (filename, attributes) = match key {
        ShellIcon::Folder { .. } => ("folder", FILE_ATTRIBUTE_DIRECTORY),
        ShellIcon::FileType(extension) | ShellIcon::Individual { extension, .. } => {
            anyhow::ensure!(
                extension.len() <= 32
                    && extension
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_')),
                "Invalid Shell icon type"
            );
            if extension == "lnk" {
                flags |= SHGFI_LINKOVERLAY;
            }
            path = if extension.is_empty() {
                "file".into()
            } else {
                format!("file.{extension}")
            };
            (path.as_str(), FILE_ATTRIBUTE_NORMAL)
        }
    };
    // Retain the checked handle through the Shell call. Unreadable,
    // cloud, marked or reparse paths use the synthetic type name only.
    let held = match (key, individual) {
        (ShellIcon::Individual { extension, .. }, Some(path))
            if matches!(extension.as_str(), "exe" | "ico")
                && path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(extension)) =>
        {
            crate::preview::open_for_shell_icon(path).ok()
        }
        _ => None,
    };
    let filename = match (&held, individual) {
        (Some(_), Some(path)) => {
            use std::os::windows::ffi::OsStrExt;
            flags = SHGFI_ICON | SHGFI_ADDOVERLAYS;
            crate::long_path::from_fs(path)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        }
        _ => filename.encode_utf16().chain([0]).collect::<Vec<_>>(),
    };
    let mut info = SHFILEINFOW::default();
    let status = unsafe {
        SHGetFileInfoW(
            PCWSTR(filename.as_ptr()),
            attributes,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    render_type_or_stock(key, status, raster::Icon(info.hIcon))
}

#[cfg(windows)]
fn render_type_or_stock(
    key: &ShellIcon,
    status: usize,
    icon: raster::Icon,
) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;
    use windows::Win32::UI::Shell::{
        SHGSI_ICON, SHGetStockIconInfo, SHSTOCKICONINFO, SIID_DOCNOASSOC, SIID_FOLDER,
    };

    if status != 0 && !icon.0.is_invalid() {
        return raster::render(&icon);
    }

    // An association can be absent or temporarily unavailable (especially
    // on a Windows CI profile). Keep the native type-specific icon whenever
    // the Shell provides one, but use its built-in generic artwork otherwise.
    // This lookup never opens the original path or retries an unsafe override.
    let id = match key {
        ShellIcon::Folder { .. } => SIID_FOLDER,
        _ => SIID_DOCNOASSOC,
    };
    let mut info = SHSTOCKICONINFO {
        cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
        ..Default::default()
    };
    let result = unsafe { SHGetStockIconInfo(id, SHGSI_ICON, &mut info) };
    let stock = raster::Icon(info.hIcon);
    result.context("Windows returned no type icon and stock icon lookup failed")?;
    anyhow::ensure!(
        !stock.0.is_invalid(),
        "Windows returned neither a type nor a stock icon"
    );
    raster::render(&stock)
}

/// Original, small filled open-folder artwork. The 32-unit view box and
/// colors describe the icon itself (not UI spacing or the application theme).
/// Fixed 4x supersampling provides clean transparent edges at the native
/// 32px texture size and the listing's scaled 22px display size. No font,
/// external asset, filesystem query or Shell state is involved.
fn expanded_folder_rgba() -> Vec<u8> {
    use fyler_core::shell_menu::SHELL_ICON_EDGE;
    type Point = (f32, f32);
    type Layer = (&'static [Point], [u8; 3]);
    // Back pocket with a tab, then a visibly slanted open front flap.
    // Draw the outline and inner fill separately to retain the opening at
    // small sizes. Colors are straight RGB as in raster::render.
    const LAYERS: [Layer; 4] = [
        (
            &[
                (3., 5.),
                (12., 5.),
                (15., 8.),
                (27., 8.),
                (27., 26.),
                (3., 26.),
            ],
            [173, 123, 45],
        ),
        (
            &[
                (4.4, 6.4),
                (11.4, 6.4),
                (14.5, 9.4),
                (25.6, 9.4),
                (25.6, 24.6),
                (4.4, 24.6),
            ],
            [222, 175, 79],
        ),
        (
            &[(3., 26.), (7.5, 12.), (30., 12.), (26., 26.)],
            [173, 123, 45],
        ),
        (
            &[(4.9, 24.6), (8.5, 13.4), (28.2, 13.4), (25., 24.6)],
            [247, 207, 119],
        ),
    ];
    fn contains(poly: &[Point], x: f32, y: f32) -> bool {
        let mut inside = false;
        for (a, b) in poly
            .iter()
            .zip(poly.iter().cycle().skip(1))
            .take(poly.len())
        {
            if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
                inside = !inside;
            }
        }
        inside
    }
    const SAMPLES: usize = 4;
    let unit = 32. / SHELL_ICON_EDGE as f32;
    let mut rgba = Vec::with_capacity(SHELL_ICON_EDGE.pow(2) * 4);
    for y in 0..SHELL_ICON_EDGE {
        for x in 0..SHELL_ICON_EDGE {
            let mut total = [0u32; 3];
            let mut covered = 0u32;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32) * unit;
                    let py = (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32) * unit;
                    if let Some((_, color)) =
                        LAYERS.iter().rev().find(|(poly, _)| contains(poly, px, py))
                    {
                        covered += 1;
                        for (sum, channel) in total.iter_mut().zip(color) {
                            *sum += u32::from(*channel);
                        }
                    }
                }
            }
            if covered == 0 {
                rgba.extend([0, 0, 0, 0]);
            } else {
                rgba.extend(total.map(|sum| ((sum + covered / 2) / covered) as u8));
                rgba.push(
                    ((covered * 255 + (SAMPLES * SAMPLES / 2) as u32) / (SAMPLES * SAMPLES) as u32)
                        as u8,
                );
            }
        }
    }
    rgba
}

#[cfg(windows)]
mod raster {
    use std::mem::size_of;
    use std::slice;

    use anyhow::ensure;
    use fyler_core::shell_menu::SHELL_ICON_EDGE;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, HDC, HGDIOBJ, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx, HICON};

    pub(super) struct Icon(pub HICON);
    struct Surface {
        dc: HDC,
        bitmap: HGDIOBJ,
        previous: HGDIOBJ,
        pixels: *mut u8,
    }

    impl Drop for Icon {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { DestroyIcon(self.0) };
            }
        }
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            unsafe {
                if !self.previous.is_invalid() {
                    let _ = SelectObject(self.dc, self.previous);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap);
                }
                if !self.dc.is_invalid() {
                    let _ = DeleteDC(self.dc);
                }
            }
        }
    }

    impl Surface {
        fn new() -> anyhow::Result<Self> {
            let edge = SHELL_ICON_EDGE as i32;
            let mut surface = Self {
                dc: unsafe { CreateCompatibleDC(None) },
                bitmap: HGDIOBJ::default(),
                previous: HGDIOBJ::default(),
                pixels: std::ptr::null_mut(),
            };
            ensure!(
                !surface.dc.is_invalid(),
                "Could not allocate a GDI device context"
            );
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: edge,
                    biHeight: -edge,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = std::ptr::null_mut();
            let bitmap = unsafe {
                CreateDIBSection(
                    Some(surface.dc),
                    &info,
                    DIB_RGB_COLORS,
                    &mut pixels,
                    None,
                    0,
                )
            }?;
            surface.bitmap = HGDIOBJ(bitmap.0);
            surface.pixels = pixels.cast();
            ensure!(!surface.pixels.is_null(), "Could not allocate icon pixels");
            surface.previous = unsafe { SelectObject(surface.dc, surface.bitmap) };
            ensure!(
                !surface.previous.is_invalid(),
                "Could not select the icon bitmap"
            );
            Ok(surface)
        }

        fn paint(&mut self, icon: &Icon, background: u8) -> anyhow::Result<Vec<u8>> {
            let edge = SHELL_ICON_EDGE as i32;
            // The top-down 32-bit bitmap has no row padding at this width.
            let pixels =
                unsafe { slice::from_raw_parts_mut(self.pixels, SHELL_ICON_EDGE.pow(2) * 4) };
            pixels.fill(background);
            unsafe {
                DrawIconEx(self.dc, 0, 0, icon.0, edge, edge, 0, None, DI_NORMAL)?;
                windows::Win32::Graphics::Gdi::GdiFlush().ok()?;
            }
            Ok(pixels.to_vec())
        }
    }

    pub(super) fn render(icon: &Icon) -> anyhow::Result<Vec<u8>> {
        let mut surface = Surface::new()?;
        let dark = surface.paint(icon, 0)?;
        let light = surface.paint(icon, 255)?;
        let mut rgba = Vec::with_capacity(dark.len());
        for (dark, light) in dark.as_chunks::<4>().0.iter().zip(light.as_chunks::<4>().0) {
            // Paint both backgrounds to support icons that carry a mask rather than alpha.
            let uncovered = (0..3)
                .map(|i| light[i].saturating_sub(dark[i]))
                .min()
                .unwrap_or(255);
            let alpha = 255 - uncovered;
            if alpha == 0 {
                rgba.extend([0, 0, 0, 0]);
            } else {
                rgba.extend(
                    [2, 1, 0].map(|i| (u16::from(dark[i]) * 255 / u16::from(alpha)).min(255) as u8),
                );
                rgba.push(alpha);
            }
        }
        Ok(rgba)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_folder_icons_have_distinct_open_and_closed_pixels() {
        let closed = render(&ShellIcon::Folder { expanded: false }, None).unwrap();
        let open = render(&ShellIcon::Folder { expanded: true }, None).unwrap();
        for pixels in [&closed, &open] {
            assert_eq!(
                pixels.len(),
                fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4
            );
            assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
        }
        assert_eq!(open, expanded_folder_rgba());
        assert_ne!(
            open, closed,
            "The open-folder state must have distinct artwork"
        );
    }

    fn assert_visible(pixels: &[u8]) {
        assert_eq!(
            pixels.len(),
            fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4
        );
        assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
    }

    #[test]
    fn windows_type_icon_has_visible_pixels() {
        let pixels = render(&ShellIcon::FileType("txt".into()), None).unwrap();
        assert_visible(&pixels);
    }

    #[test]
    fn missing_type_icon_uses_visible_native_stock_artwork() {
        use windows::Win32::UI::WindowsAndMessaging::HICON;

        let _apartment = crate::openwith::Apartment::new().unwrap();
        // Exercise the same fallback used after a failed SHGetFileInfoW,
        // without depending on file associations or the runner's profile.
        let file = render_type_or_stock(
            &ShellIcon::FileType("txt".into()),
            0,
            raster::Icon(HICON::default()),
        )
        .unwrap();
        assert_visible(&file);
        // A nonzero return without a valid HICON also requires a fallback.
        let folder = render_type_or_stock(
            &ShellIcon::Folder { expanded: false },
            1,
            raster::Icon(HICON::default()),
        )
        .unwrap();
        assert_visible(&folder);
        assert_ne!(file, folder);
        assert_ne!(folder, expanded_folder_rgba());
    }

    #[test]
    fn invalid_type_still_fails_before_stock_fallback() {
        let error = render(&ShellIcon::FileType("../txt".into()), None).unwrap_err();
        assert!(error.to_string().contains("Invalid Shell icon type"));
    }
}

#[cfg(test)]
mod open_art_tests {
    use super::*;

    #[test]
    fn open_folder_art_has_transparency_and_distinct_front_flap() {
        use fyler_core::shell_menu::SHELL_ICON_EDGE as EDGE;
        let rgba = expanded_folder_rgba();
        assert_eq!(rgba.len(), EDGE.pow(2) * 4);
        assert_eq!(rgba, expanded_folder_rgba());
        assert_eq!(
            rgba,
            render(&ShellIcon::Folder { expanded: true }, None).unwrap()
        );
        let pixel = |x: usize, y: usize| &rgba[(y * EDGE + x) * 4..(y * EDGE + x) * 4 + 4];
        assert_eq!(pixel(0, 0), &[0, 0, 0, 0]);
        assert_eq!(pixel(7, 7), &[222, 175, 79, 255]); // back tab
        assert_eq!(pixel(17, 18), &[247, 207, 119, 255]); // open front flap
        assert_eq!(pixel(28, 9)[3], 0); // exposed space above flap
        assert!(
            rgba.as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| (1..255).contains(&pixel[3]))
        );
    }
}
