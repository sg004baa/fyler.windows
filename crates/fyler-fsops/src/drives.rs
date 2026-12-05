//! 利用可能なドライブの列挙(Windows専用。他OSでは空)。

use std::path::PathBuf;

/// 利用可能なドライブのルートパスを列挙する。
///
/// Windowsでは`GetLogicalDrives`のビットマスクから`C:\`形式のパスを
/// 生成して昇順で返す。Windows以外では空を返す。
#[cfg(windows)]
pub fn list_drives() -> Vec<PathBuf> {
    // SAFETY: 引数を取らず、呼び出し元が保持すべきポインタもないWin32 APIである。
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    drive_paths_from_mask(mask)
}

/// 利用可能なドライブのルートパスを列挙する。
///
/// Windowsでは`GetLogicalDrives`のビットマスクから`C:\`形式のパスを
/// 生成して昇順で返す。Windows以外では空を返す。
#[cfg(not(windows))]
pub fn list_drives() -> Vec<PathBuf> {
    drive_paths_from_mask(0)
}

fn drive_paths_from_mask(mask: u32) -> Vec<PathBuf> {
    (0..26)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| {
            let letter = char::from(b'A' + index as u8);
            PathBuf::from(format!("{letter}:\\"))
        })
        .collect()
}

/// A local volume and a path relative to one of its mount points.
#[cfg(windows)]
#[derive(Clone)]
pub struct VolumeLocation {
    name: Vec<u16>,
    relative: PathBuf,
}

#[cfg(windows)]
impl VolumeLocation {
    pub fn capture(path: &std::path::Path) -> anyhow::Result<Self> {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::Win32::Storage::FileSystem::{
            GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        };
        use windows::core::PCWSTR;

        anyhow::ensure!(
            path.is_absolute(),
            "Volume lookup requires an absolute path"
        );
        let path = crate::long_path::to_fs(path);
        let input: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut mount = vec![0; 32_768];
        // Both buffers are valid and the input is NUL-terminated.
        unsafe { GetVolumePathNameW(PCWSTR(input.as_ptr()), &mut mount) }?;
        let end = mount
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(mount.len());
        anyhow::ensure!(end > 0 && end < mount.len(), "Missing volume mount point");
        let mount_path = PathBuf::from(OsString::from_wide(&mount[..end]));
        let mount_path = crate::long_path::to_fs(&mount_path);
        let relative = path.strip_prefix(mount_path)?.to_owned();
        anyhow::ensure!(
            relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "Invalid relative volume path"
        );
        let mut name = vec![0; 64];
        // GetVolumePathNameW supplies the trailing backslash required by this API.
        unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mount.as_ptr()), &mut name) }?;
        Ok(Self { name, relative })
    }

    pub(crate) fn volume_device(&self) -> PathBuf {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let name = self
            .name
            .split(|&unit| unit == 0)
            .next()
            .unwrap_or_default();
        let name = name.strip_suffix(&[u16::from(b'\\')]).unwrap_or(name);
        PathBuf::from(OsString::from_wide(name))
    }

    pub fn mounted_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Storage::FileSystem::GetVolumePathNamesForVolumeNameW;
        use windows::core::PCWSTR;

        let mut paths = vec![0; 32_768];
        let mut length = 0;
        // The volume GUID path was filled by GetVolumeNameForVolumeMountPointW.
        unsafe {
            GetVolumePathNamesForVolumeNameW(
                PCWSTR(self.name.as_ptr()),
                Some(&mut paths),
                &mut length,
            )
        }?;
        let paths = paths
            .get(..length as usize)
            .ok_or_else(|| anyhow::anyhow!("Invalid mount list length"))?;
        Ok(paths
            .split(|&unit| unit == 0)
            .take_while(|path| !path.is_empty())
            .map(|mount| PathBuf::from(OsString::from_wide(mount)).join(&self.relative))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn volume_location_resolves_the_original_directory() {
        let root = tempfile::tempdir().unwrap();
        let location = VolumeLocation::capture(root.path()).unwrap();
        let expected = crate::identity::capture_identity(root.path()).unwrap();
        assert!(location.mounted_paths().unwrap().iter().any(|path| {
            crate::identity::capture_identity(path).is_ok_and(|identity| identity == expected)
        }));
    }

    #[test]
    fn zero_mask_has_no_drives() {
        assert!(drive_paths_from_mask(0).is_empty());
    }

    #[test]
    fn mask_bits_map_to_sorted_drive_roots() {
        assert_eq!(
            drive_paths_from_mask(0b1100),
            [PathBuf::from("C:\\"), PathBuf::from("D:\\")]
        );
    }
}
