//! Rasterizes a Windows type icon without opening a filesystem entry.

use fyler_core::shell_menu::ShellIcon;
use std::path::Path;

#[cfg(not(windows))]
pub fn render(_key: &ShellIcon, _path: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("Windows icons are unavailable on this platform")
}

#[cfg(windows)]
pub fn render(key: &ShellIcon, individual: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    use std::mem::size_of;
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::UI::Shell::{
        SHFILEINFOW, SHGFI_ADDOVERLAYS, SHGFI_ICON, SHGFI_LINKOVERLAY, SHGFI_OPENICON,
        SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
    };
    use windows::core::PCWSTR;

    let _apartment = crate::openwith::Apartment::new()?;
    let mut flags = SHGFI_ICON | SHGFI_USEFILEATTRIBUTES;
    let path;
    let (filename, attributes) = match key {
        ShellIcon::Folder { expanded } => {
            if *expanded {
                flags |= SHGFI_OPENICON;
            }
            ("folder", FILE_ATTRIBUTE_DIRECTORY)
        }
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
    let filename = match (key, individual) {
        (ShellIcon::Individual { extension, .. }, Some(path)) if can_read_icon(path, extension) => {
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
    let icon = raster::Icon(info.hIcon);
    anyhow::ensure!(
        status != 0 && !icon.0.is_invalid(),
        "Windows returned no type icon"
    );
    raster::render(&icon)
}

#[cfg(windows)]
fn can_read_icon(path: &Path, extension: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let skip = FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_REPARSE_POINT;
    path.is_absolute()
        && matches!(extension, "exe" | "ico")
        && path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(extension))
        && std::fs::symlink_metadata(crate::long_path::to_fs(path))
            .is_ok_and(|info| info.is_file() && info.file_attributes() & skip.0 == 0)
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
    fn windows_type_icon_has_visible_pixels() {
        let pixels = render(&ShellIcon::FileType("txt".into()), None).unwrap();
        assert_eq!(
            pixels.len(),
            fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4
        );
        assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
    }
}
