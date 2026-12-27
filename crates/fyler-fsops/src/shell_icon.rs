//! Rasterizes a Windows type icon without opening a filesystem entry.
//! Optional local EXE/ICO overrides also reject download-marked files.
//! Anchor paints its own local UI glyphs and does not ask the Shell worker.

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
        SHFILEINFOW, SHGFI_ADDOVERLAYS, SHGFI_ICON, SHGFI_LINKOVERLAY, SHGFI_USEFILEATTRIBUTES,
        SHGSI_ICON, SHGetFileInfoW, SHGetStockIconInfo, SHSTOCKICONINFO, SIID_FOLDEROPEN,
    };
    use windows::core::PCWSTR;

    let _apartment = crate::openwith::Apartment::new()?;
    if let ShellIcon::Folder { expanded: true } = key {
        // SHGFI_OPENICON is not a reliable request for the open state when
        // combined with synthetic USEFILEATTRIBUTES. The stock item is
        // explicitly a Windows open folder; an error leaves the UI's
        // open-folder fallback visible instead of substituting a closed icon.
        let mut info = SHSTOCKICONINFO {
            cbSize: size_of::<SHSTOCKICONINFO>() as u32,
            ..Default::default()
        };
        unsafe { SHGetStockIconInfo(SIID_FOLDEROPEN, SHGSI_ICON, &mut info) }?;
        let icon = raster::Icon(info.hIcon);
        anyhow::ensure!(!icon.0.is_invalid(), "Windows returned no open-folder icon");
        return raster::render(&icon);
    }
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
    let icon = raster::Icon(info.hIcon);
    anyhow::ensure!(
        status != 0 && !icon.0.is_invalid(),
        "Windows returned no type icon"
    );
    raster::render(&icon)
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
        assert_ne!(
            open, closed,
            "The open-folder state must have distinct artwork"
        );
    }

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
