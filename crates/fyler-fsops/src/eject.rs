//! Resolve a mounted volume to its physical PnP disk and request safe removal.

#[cfg(not(windows))]
use std::path::Path;

#[cfg(not(windows))]
#[derive(Debug)]
pub struct Removal;

#[cfg(not(windows))]
impl Removal {
    pub fn capture(_root: &Path) -> anyhow::Result<Self> {
        anyhow::bail!("Safe removal requires Windows")
    }

    pub fn affects(&self, _root: &Path) -> anyhow::Result<bool> {
        anyhow::bail!("Safe removal requires Windows")
    }

    pub fn request(self) -> anyhow::Result<()> {
        anyhow::bail!("Safe removal requires Windows")
    }
}

#[cfg(windows)]
pub use win::{Removal, VolumeNotifications};

#[cfg(not(windows))]
pub struct VolumeNotifications;

#[cfg(not(windows))]
impl VolumeNotifications {
    pub fn register(_notify: impl Fn() + Send + Sync + 'static) -> anyhow::Result<Self> {
        anyhow::bail!("Windows volume notifications are unavailable")
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Component, Path, PathBuf, Prefix};

    use anyhow::{Context, ensure};
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows::Win32::Devices::Properties::{
        DEVPKEY_Device_InstanceId, DEVPKEY_Device_SafeRemovalRequired, DEVPROP_TYPE_BOOLEAN,
        DEVPROP_TYPE_STRING, DEVPROPTYPE,
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        GUID_DEVINTERFACE_DISK, GUID_DEVINTERFACE_VOLUME, IOCTL_STORAGE_GET_DEVICE_NUMBER,
        STORAGE_DEVICE_NUMBER, VOLUME_DISK_EXTENTS,
    };
    use windows::core::PCWSTR;

    use crate::drives::VolumeLocation;

    const DRIVE_REMOTE: u32 = 4;

    #[derive(Debug)]
    pub struct Removal {
        root: PathBuf,
        volume: PathBuf,
        disk: u32,
        instance: Vec<u16>,
    }

    impl Removal {
        pub fn capture(root: &Path) -> anyhow::Result<Self> {
            let volume = volume_device(root)?.context("The folder is not on a local disk")?;
            let disk = disk_for_volume(&volume)?;
            ensure!(
                disk != system_disk()?,
                "The Windows system disk cannot be removed"
            );
            let instance = disk_instance(disk)?;
            let node = locate(&instance)?;
            require_safe_removal(node)?;
            Ok(Self {
                root: root.to_owned(),
                volume,
                disk,
                instance,
            })
        }

        pub fn affects(&self, root: &Path) -> anyhow::Result<bool> {
            let Some(volume) = volume_device(root)? else {
                return Ok(false);
            };
            Ok(volume == self.volume || disk_for_volume(&volume)? == self.disk)
        }

        pub fn request(self) -> anyhow::Result<()> {
            let now = Self::capture(&self.root)?;
            ensure!(
                now.volume == self.volume && now.disk == self.disk && now.instance == self.instance,
                "The selected storage device changed after confirmation"
            );
            let node = locate(&self.instance)?;
            let mut veto = PNP_VETO_TYPE::default();
            let mut name = [0u16; 260];
            let result =
                unsafe { CM_Request_Device_EjectW(node, Some(&mut veto), Some(&mut name), 0) };
            if result != CR_SUCCESS {
                let length = name
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(name.len());
                let holder = String::from_utf16_lossy(&name[..length]);
                anyhow::bail!(
                    "Windows declined safe removal (status {}, veto {}, holder: {}). Retry or use Safely Remove Hardware in the notification area.",
                    result.0,
                    veto.0,
                    holder
                );
            }
            Ok(())
        }
    }

    fn volume_device(root: &Path) -> anyhow::Result<Option<PathBuf>> {
        use std::os::windows::ffi::OsStrExt;
        let path = crate::long_path::from_fs(root);
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            anyhow::bail!("Storage scope requires an absolute Windows path");
        };
        match prefix.kind() {
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => return Ok(None),
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                let mut drive = PathBuf::from(prefix.as_os_str());
                drive.push(r"\");
                let wide: Vec<_> = drive.as_os_str().encode_wide().chain([0]).collect();
                if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } == DRIVE_REMOTE {
                    return Ok(None);
                }
            }
            _ => anyhow::bail!("Storage scope could not be resolved for {}", root.display()),
        }
        Ok(Some(VolumeLocation::capture(&path)?.volume_device()))
    }

    fn system_disk() -> anyhow::Result<u32> {
        use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
        let mut path = vec![0; 32_768];
        let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut path)) } as usize;
        ensure!(
            len > 0 && len < path.len(),
            "Cannot identify the Windows system disk"
        );
        let path = PathBuf::from(OsString::from_wide(&path[..len]));
        let volume = volume_device(&path)?.context("Cannot identify the Windows system volume")?;
        disk_for_volume(&volume)
    }

    fn open_device(path: &Path) -> anyhow::Result<File> {
        OpenOptions::new()
            .access_mode(0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(path)
            .with_context(|| format!("Open Windows storage device {}", path.display()))
    }

    // Call only with C-layout IOCTL outputs whose fields accept every returned bit pattern.
    unsafe fn control<T: Default>(file: &File, code: u32) -> anyhow::Result<T> {
        let mut output = T::default();
        let mut read = 0;
        unsafe {
            DeviceIoControl(
                HANDLE(file.as_raw_handle()),
                code,
                None,
                0,
                Some((&raw mut output).cast()),
                size_of::<T>() as u32,
                Some(&mut read),
                None,
            )
        }?;
        ensure!(
            read as usize >= size_of::<T>(),
            "Windows returned a truncated storage response"
        );
        Ok(output)
    }

    fn disk_for_volume(path: &Path) -> anyhow::Result<u32> {
        let file = open_device(path)?;
        let extents: VOLUME_DISK_EXTENTS =
            unsafe { control(&file, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS) }
                .context("Resolve storage to a single physical disk")?;
        ensure!(
            extents.NumberOfDiskExtents == 1,
            "Storage spans more than one disk extent"
        );
        Ok(extents.Extents[0].DiskNumber)
    }

    fn disk_instance(disk: u32) -> anyhow::Result<Vec<u16>> {
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        let mut count = 0;
        let status = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut count,
                &GUID_DEVINTERFACE_DISK,
                PCWSTR::null(),
                flags,
            )
        };
        check(status, "Count active Windows disk interfaces")?;
        ensure!(
            (1..=65_536).contains(&count),
            "Invalid Windows disk interface list size"
        );
        let mut interfaces = vec![0; count as usize];
        check(
            unsafe {
                CM_Get_Device_Interface_ListW(
                    &GUID_DEVINTERFACE_DISK,
                    PCWSTR::null(),
                    &mut interfaces,
                    flags,
                )
            },
            "Enumerate active Windows disk interfaces",
        )?;
        for interface in interfaces
            .split(|&unit| unit == 0)
            .take_while(|name| !name.is_empty())
        {
            let path = PathBuf::from(OsString::from_wide(interface));
            let number = open_device(&path).and_then(|file| unsafe {
                control::<STORAGE_DEVICE_NUMBER>(&file, IOCTL_STORAGE_GET_DEVICE_NUMBER)
            });
            if number.is_ok_and(|number| number.DeviceNumber == disk) {
                let interface: Vec<_> = interface.iter().copied().chain([0]).collect();
                let mut id = [0u16; 512];
                let mut bytes = size_of::<[u16; 512]>() as u32;
                let mut kind = DEVPROPTYPE::default();
                check(
                    unsafe {
                        CM_Get_Device_Interface_PropertyW(
                            PCWSTR(interface.as_ptr()),
                            &DEVPKEY_Device_InstanceId,
                            &mut kind,
                            Some(id.as_mut_ptr().cast()),
                            &mut bytes,
                            0,
                        )
                    },
                    "Read the Windows disk instance ID",
                )?;
                ensure!(
                    kind == DEVPROP_TYPE_STRING,
                    "The Windows disk instance ID has an invalid type"
                );
                let end = id
                    .iter()
                    .position(|&unit| unit == 0)
                    .context("Unterminated disk instance ID")?;
                ensure!(end > 0, "Empty Windows disk instance ID");
                return Ok(id[..=end].to_vec());
            }
        }
        anyhow::bail!("Windows could not identify a removable device for physical disk {disk}")
    }

    fn locate(instance: &[u16]) -> anyhow::Result<u32> {
        let mut node = 0;
        check(
            unsafe {
                CM_Locate_DevNodeW(
                    &mut node,
                    PCWSTR(instance.as_ptr()),
                    CM_LOCATE_DEVNODE_NORMAL,
                )
            },
            "Find the approved Windows disk device",
        )?;
        Ok(node)
    }

    fn require_safe_removal(node: u32) -> anyhow::Result<()> {
        let mut state = CM_DEVNODE_STATUS_FLAGS::default();
        let mut problem = CM_PROB::default();
        check(
            unsafe { CM_Get_DevNode_Status(&mut state, &mut problem, node, 0) },
            "Check disk removability",
        )?;
        ensure!(
            state.contains(DN_REMOVABLE),
            "Windows does not report this disk as removable"
        );
        let mut required = 0u8;
        let mut bytes = 1;
        let mut kind = DEVPROPTYPE::default();
        check(
            unsafe {
                CM_Get_DevNode_PropertyW(
                    node,
                    &DEVPKEY_Device_SafeRemovalRequired,
                    &mut kind,
                    Some(&mut required),
                    &mut bytes,
                    0,
                )
            },
            "Read Windows safe-removal policy",
        )?;
        ensure!(
            kind == DEVPROP_TYPE_BOOLEAN && bytes == 1 && required == 0xff,
            "Windows does not report the disk as a safe-removal target"
        );
        Ok(())
    }

    fn check(result: CONFIGRET, operation: &str) -> anyhow::Result<()> {
        ensure!(
            result == CR_SUCCESS,
            "{operation} (Windows status {})",
            result.0
        );
        Ok(())
    }

    type NotifyCallback = Box<dyn Fn() + Send + Sync>;

    pub struct VolumeNotifications {
        handle: HCMNOTIFICATION,
        context: *mut NotifyCallback,
    }

    impl VolumeNotifications {
        pub fn register(notify: impl Fn() + Send + Sync + 'static) -> anyhow::Result<Self> {
            let callback: NotifyCallback = Box::new(notify);
            let context = Box::into_raw(Box::new(callback));
            let mut handle = HCMNOTIFICATION::default();
            let filter = CM_NOTIFY_FILTER {
                cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
                FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
                u: CM_NOTIFY_FILTER_0 {
                    DeviceInterface: CM_NOTIFY_FILTER_0_0 {
                        ClassGuid: GUID_DEVINTERFACE_VOLUME,
                    },
                },
                ..Default::default()
            };
            let status = unsafe {
                CM_Register_Notification(
                    &filter,
                    Some(context.cast()),
                    Some(volume_notification),
                    &mut handle,
                )
            };
            if let Err(error) = check(status, "Subscribe to Windows volume changes") {
                drop(unsafe { Box::from_raw(context) });
                return Err(error);
            }
            Ok(Self { handle, context })
        }
    }

    impl Drop for VolumeNotifications {
        fn drop(&mut self) {
            // Windows waits for in-flight callbacks before unregistering.
            if unsafe { CM_Unregister_Notification(self.handle) } == CR_SUCCESS {
                drop(unsafe { Box::from_raw(self.context) });
            }
        }
    }

    unsafe extern "system" fn volume_notification(
        _handle: HCMNOTIFICATION,
        context: *const std::ffi::c_void,
        _action: CM_NOTIFY_ACTION,
        _event: *const CM_NOTIFY_EVENT_DATA,
        _size: u32,
    ) -> u32 {
        // The registration retains this callback until Windows unregisters it.
        let callback = unsafe { &*context.cast::<NotifyCallback>() };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
        0
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_system_volume_is_never_a_safe_removal_candidate() {
            let root = std::env::var_os("SystemDrive").expect("Windows system drive");
            let mut root = PathBuf::from(root);
            root.push(r"\");
            let volume = volume_device(&root).unwrap().unwrap();
            let disk = disk_for_volume(&volume).unwrap();
            let instance = disk_instance(disk).unwrap();
            let node = locate(&instance).unwrap();
            assert!(require_safe_removal(node).is_err());
            assert!(Removal::capture(&root).is_err());
        }
    }
}
