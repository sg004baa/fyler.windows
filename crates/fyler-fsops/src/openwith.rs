//! Windows standard dialogs, called only from the Shell dialog process.

use std::path::{Path, PathBuf};

#[cfg(windows)]
pub fn open_with_system_dialog(path: &Path) -> anyhow::Result<()> {
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{OAIF_EXEC, OPENASINFO, SHOpenWithDialog};
    use windows::core::PCWSTR;

    let _apartment = Apartment::new()?;
    let wide = wide_path(path);
    let info = OPENASINFO {
        pcszFile: PCWSTR(wide.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_EXEC,
    };
    // The structure and its NUL-terminated path stay alive through the call.
    match unsafe { SHOpenWithDialog(None, &info) } {
        Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => Ok(()),
        result => Ok(result?),
    }
}

#[cfg(not(windows))]
pub fn open_with_system_dialog(_path: &Path) -> anyhow::Result<()> {
    anyhow::bail!("The Windows Open With dialog is unavailable on this platform");
}

#[cfg(windows)]
pub fn show_properties(paths: &[PathBuf]) -> anyhow::Result<()> {
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::UI::Shell::{
        BHID_DataObject, SHCreateShellItemArrayFromIDLists, SHMultiFileProperties, SHOP_FILEPATH,
        SHObjectProperties,
    };
    use windows::core::PCWSTR;

    let _apartment = Apartment::new()?;
    if let [path] = paths {
        let wide = wide_path(path);
        let existing = property_dialogs();
        // SHObjectProperties may return while its dialog is running on another thread.
        anyhow::ensure!(
            unsafe {
                SHObjectProperties(None, SHOP_FILEPATH, PCWSTR(wide.as_ptr()), PCWSTR::null())
            }
            .as_bool(),
            "Windows could not show properties for {}",
            path.display()
        );
        wait_for_property_dialog(&existing)?;
        return Ok(());
    }

    let ids = paths
        .iter()
        .map(|path| ItemId::parse(path))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let pointers: Vec<_> = ids.iter().map(|id| id.0.cast_const()).collect();
    // Each pointer comes from SHParseDisplayName and is owned by ids.
    let items = unsafe { SHCreateShellItemArrayFromIDLists(&pointers) }?;
    let data: IDataObject = unsafe { items.BindToHandler(None, &BHID_DataObject) }?;
    unsafe { SHMultiFileProperties(&data, 0) }?;
    Ok(())
}

#[cfg(windows)]
fn property_dialogs() -> Vec<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
    use windows::core::BOOL;

    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetWindowThreadProcessId, IsWindowVisible,
        };

        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let mut class = [0u16; 16];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        if pid == unsafe { windows::Win32::System::Threading::GetCurrentProcessId() }
            && unsafe { IsWindowVisible(hwnd).as_bool() }
            && len == 6
            && class[..6]
                .iter()
                .copied()
                .eq(b"#32770".iter().copied().map(u16::from))
        {
            unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(hwnd);
        }
        BOOL(1)
    }

    let mut windows = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut windows as *mut _ as isize)) };
    windows
}

#[cfg(windows)]
fn wait_for_property_dialog(existing: &[windows::Win32::Foundation::HWND]) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    let appeared = loop {
        if let Some(dialog) = property_dialogs()
            .into_iter()
            .find(|hwnd| !existing.contains(hwnd))
        {
            break dialog;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "Windows did not display the properties dialog"
        );
        pump_window_messages()?;
        std::thread::sleep(Duration::from_millis(25));
    };
    while property_dialogs().contains(&appeared) {
        pump_window_messages()?;
        std::thread::sleep(Duration::from_millis(25));
    }

    fn pump_window_messages() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
        };
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
            anyhow::ensure!(message.message != WM_QUIT, "Windows closed the Shell host");
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn show_properties(_paths: &[PathBuf]) -> anyhow::Result<()> {
    anyhow::bail!("Windows file properties are unavailable on this platform");
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    crate::long_path::from_fs(path)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect()
}

#[cfg(windows)]
pub(crate) struct Apartment;

#[cfg(windows)]
impl Apartment {
    pub(crate) fn new() -> anyhow::Result<Self> {
        unsafe { windows::Win32::System::Ole::OleInitialize(None) }?;
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Ole::OleUninitialize() };
    }
}

#[cfg(windows)]
pub(crate) struct ItemId(pub(crate) *mut windows::Win32::UI::Shell::Common::ITEMIDLIST);

#[cfg(windows)]
impl ItemId {
    pub(crate) fn parse(path: &Path) -> anyhow::Result<Self> {
        use windows::Win32::UI::Shell::SHParseDisplayName;
        use windows::core::PCWSTR;

        let wide = wide_path(path);
        let mut id = Self(std::ptr::null_mut());
        unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut id.0, 0, None) }?;
        anyhow::ensure!(!id.0.is_null(), "Windows returned an empty Shell item");
        Ok(id)
    }
}

#[cfg(windows)]
impl Drop for ItemId {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(self.0.cast())) };
    }
}

/// COM apartment初期化のRAIIガード。[`crate::shortcut`]とも共有する。
#[cfg(windows)]
pub(crate) struct ComApartment {
    uninitialize: bool,
}

#[cfg(windows)]
impl ComApartment {
    pub(crate) fn initialize() -> anyhow::Result<Self> {
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

        // SAFETY: COM初期化は現在スレッドに対する呼び出し。成功時のみDropで
        // CoUninitializeする。RPC_E_CHANGED_MODEは既存COMモードを尊重して続行する。
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self {
                uninitialize: false,
            });
        }
        result
            .ok()
            .map_err(|error| anyhow::anyhow!("Failed to initialize COM: {error}"))?;
        Ok(Self { uninitialize: true })
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: `initialize` で成功したCOM初期化と対応する終了処理。
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}
