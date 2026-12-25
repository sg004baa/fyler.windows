//! Rasterizes a Windows type icon without opening a filesystem entry.
//! Optional local EXE/ICO overrides also reject download-marked files.
//! Anchor uses the Windows-registered known-folder icon resources when available,
//! never the contents of a redirected folder or a live WSL distribution.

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
    if let ShellIcon::Anchor(location) = key {
        return anchor(*location);
    }
    let mut flags = SHGFI_ICON | SHGFI_USEFILEATTRIBUTES;
    let path;
    let (filename, attributes) = match key {
        ShellIcon::Anchor(_) => unreachable!("Anchor icons use their own Windows API"),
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

// Windows-registered standard icons are resolved in the existing Shell icon
// worker process. Avoid probing desktop.ini, a redirected known-folder path,
// cloud files, or the default WSL distribution just to draw the sidebar.
#[cfg(windows)]
fn anchor(location: fyler_core::editor::AnchorLocation) -> anyhow::Result<Vec<u8>> {
    use fyler_core::editor::AnchorLocation::*;
    use windows::Win32::UI::Shell::{
        SHGSI_ICON, SHGetStockIconInfo, SHSTOCKICONINFO, SIID_DESKTOPPC, SIID_DOCNOASSOC,
        SIID_DRIVEFIXED, SIID_DRIVENET, SIID_FOLDER, SIID_IMAGEFILES, SIID_RECYCLER, SIID_USERS,
    };
    if let Ok(pixels) = anchor_native::render(location) {
        return Ok(pixels);
    }

    let id = match location {
        System => SIID_DRIVEFIXED,
        Profile => SIID_USERS,
        Desktop => SIID_DESKTOPPC,
        Documents => SIID_DOCNOASSOC,
        Pictures => SIID_IMAGEFILES,
        OneDrive | Wsl => SIID_DRIVENET,
        Downloads => SIID_FOLDER,
        RecycleBin => SIID_RECYCLER,
    };
    let mut info = SHSTOCKICONINFO {
        cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
        ..Default::default()
    };
    // Valid stock ID and initialized output; when successful Windows gives us the HICON.
    unsafe { SHGetStockIconInfo(id, SHGSI_ICON, &mut info) }?;
    let icon = raster::Icon(info.hIcon);
    anyhow::ensure!(!icon.0.is_invalid(), "Windows returned no Anchor icon");
    raster::render(&icon)
}

// The known folder definition's default icon is a Windows resource specification,
// not a hint to load arbitrary files. Accept only protected standard resources
// in the real System32 directory, never a UNC path, environment-supplied path,
// relative path or a user-supplied executable. The resource index can be negative
// (resource ID) or nonnegative (icon ordinal), as supported by ExtractIconExW.
#[cfg(any(windows, test))]
fn system_icon_resource(value: &str, system_dir: &str) -> Option<(&'static str, i32)> {
    let (file, index) = value.trim().trim_start_matches('@').rsplit_once(',')?;
    let file = file.trim().trim_matches('"').to_ascii_lowercase();
    let system_dir = system_dir.trim_end_matches('\\').to_ascii_lowercase() + "\\";
    let module = file
        .strip_prefix(r"%systemroot%\system32\")
        .or_else(|| file.strip_prefix(r"%windir%\system32\"))
        .or_else(|| file.strip_prefix(&system_dir))?;
    let module = match module {
        "imageres.dll" => "imageres.dll",
        "shell32.dll" => "shell32.dll",
        "ddores.dll" => "ddores.dll",
        _ => return None,
    };
    Some((module, index.trim().parse().ok()?))
}

#[cfg(windows)]
mod anchor_native {
    use super::{raster, system_icon_resource};
    use anyhow::{Context, ensure};
    use fyler_core::editor::AnchorLocation;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, GetDriveTypeW};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::UI::Shell::{
        ExtractIconExW, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads,
        FOLDERID_Pictures, FOLDERID_Profile, FOLDERID_SkyDrive, IKnownFolderManager,
        KNOWNFOLDER_DEFINITION, KnownFolderManager, SHFILEINFOW, SHGFI_ICON, SHGetFileInfoW,
    };
    use windows::core::{GUID, PCWSTR};

    pub(super) fn render(location: AnchorLocation) -> anyhow::Result<Vec<u8>> {
        use AnchorLocation::*;
        match location {
            System => system_drive(),
            // WSL's Explorer namespace registers System32\wsl.exe,-1 as
            // DefaultIcon in Microsoft's WSL installer:
            // https://github.com/microsoft/WSL/blob/master/msipackage/package.wix.in
            // Extract the PE resource; do not execute wsl.exe, bind the
            // Linux namespace or access \wsl.localhost.
            Wsl => extract(&system_directory()?.join("wsl.exe"), -1),
            // The stock Recycler is already a real Windows icon. Avoid
            // querying contents just to choose an empty/full icon.
            RecycleBin => anyhow::bail!("Use the stock Recycle Bin icon"),
            Profile => known_folder(&FOLDERID_Profile),
            Desktop => known_folder(&FOLDERID_Desktop),
            Downloads => known_folder(&FOLDERID_Downloads),
            Documents => known_folder(&FOLDERID_Documents),
            Pictures => known_folder(&FOLDERID_Pictures),
            OneDrive => known_folder(&FOLDERID_SkyDrive),
        }
    }

    fn system_directory() -> anyhow::Result<PathBuf> {
        let mut units = [0u16; 1024];
        let length = unsafe { GetSystemDirectoryW(Some(&mut units)) } as usize;
        ensure!(
            length > 0 && length < units.len(),
            "No Windows system directory"
        );
        Ok(PathBuf::from(std::ffi::OsString::from_wide(
            &units[..length],
        )))
    }

    fn extract(path: &Path, index: i32) -> anyhow::Result<Vec<u8>> {
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        let mut icon = raster::Icon(Default::default());
        let count =
            unsafe { ExtractIconExW(PCWSTR(wide.as_ptr()), index, Some(&mut icon.0), None, 1) };
        ensure!(
            count == 1 && !icon.0.is_invalid(),
            "No registered icon resource"
        );
        raster::render(&icon)
    }

    // FreeKnownFolderDefinitionFields is an inline Windows SDK helper.
    // Each returned string is independently allocated by the Shell with
    // CoTaskMemAlloc and remains owned by this definition until drop.
    #[derive(Default)]
    struct Definition(KNOWNFOLDER_DEFINITION);

    impl Drop for Definition {
        fn drop(&mut self) {
            let def = &self.0;
            for field in [
                def.pszName,
                def.pszDescription,
                def.pszRelativePath,
                def.pszParsingName,
                def.pszTooltip,
                def.pszLocalizedName,
                def.pszIcon,
                def.pszSecurity,
            ] {
                unsafe { CoTaskMemFree(Some(field.0.cast())) };
            }
        }
    }

    fn known_folder(id: &GUID) -> anyhow::Result<Vec<u8>> {
        let folders: IKnownFolderManager =
            unsafe { CoCreateInstance(&KnownFolderManager, None, CLSCTX_INPROC_SERVER) }?;
        let folder = unsafe { folders.GetFolder(id) }?;
        let mut definition = Definition::default();
        unsafe { folder.GetFolderDefinition(&mut definition.0) }?;
        ensure!(
            !definition.0.pszIcon.is_null(),
            "No known-folder default icon"
        );
        let icon = unsafe { definition.0.pszIcon.to_string() }?;
        let system = system_directory()?;
        let (module, index) = system_icon_resource(
            &icon,
            system
                .to_str()
                .context("Invalid Windows system directory")?,
        )
        .context("Known-folder icon is not a standard Windows resource")?;
        extract(&system.join(module), index)
    }

    fn system_drive() -> anyhow::Result<Vec<u8>> {
        // Query only the trusted local OS volume root, never a destination
        // obtained from a redirected profile or user environment variable.
        let system = system_directory()?;
        let root = system
            .ancestors()
            .take_while(|p| p.is_absolute())
            .last()
            .context("Missing Windows system volume")?;
        let wide = root
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        ensure!(
            unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } == 3,
            "System volume is not fixed"
        );
        let mut info = SHFILEINFOW::default();
        let status = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                FILE_ATTRIBUTE_DIRECTORY,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON,
            )
        };
        let icon = raster::Icon(info.hIcon);
        ensure!(status != 0 && !icon.0.is_invalid(), "No Windows drive icon");
        raster::render(&icon)
    }
}

#[cfg(test)]
mod resource_tests {
    use super::system_icon_resource;

    #[test]
    fn accepts_only_standard_windows_icon_resources() {
        let system = r"C:\Windows\System32";
        for (location, expected) in [
            (
                r"%SystemRoot%\system32\imageres.dll,-184",
                Some(("imageres.dll", -184)),
            ),
            (
                r#"@"C:\WINDOWS\System32\shell32.dll", 1"#,
                Some(("shell32.dll", 1)),
            ),
            (r"%windir%\System32\ddores.dll,12", Some(("ddores.dll", 12))),
            (r"\\share\System32\imageres.dll,-184", None),
            (r"%USERPROFILE%\imageres.dll,-184", None),
            (r"C:\Windows\System32\..\imageres.dll,-184", None),
            (r"C:\Windows\System32\not-a-standard-icon.exe,1", None),
            (r"C:\Windows\System32\imageres.dll,no", None),
        ] {
            assert_eq!(
                system_icon_resource(location, system),
                expected,
                "{location}"
            );
        }
    }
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
    fn windows_anchor_icons_have_visible_pixels_even_with_fallbacks() {
        use fyler_core::editor::AnchorLocation;
        for location in AnchorLocation::ALL {
            let pixels = render(&ShellIcon::Anchor(location), None)
                .unwrap_or_else(|error| panic!("{} icon: {error:#}", location.label()));
            assert_eq!(
                pixels.len(),
                fyler_core::shell_menu::SHELL_ICON_EDGE.pow(2) * 4
            );
            assert!(
                pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0),
                "{} icon is transparent",
                location.label()
            );
        }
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
