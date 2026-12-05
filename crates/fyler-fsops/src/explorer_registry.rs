//! Typed Win32 access for per-user Explorer registration.

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegFlushKey, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::PCWSTR;

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn read(key: &str, name: &str) -> anyhow::Result<Option<(u32, Vec<u8>)>> {
    let subkey = wide(key);
    let name = wide(name);
    let mut handle = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut handle,
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    status.ok()?;
    query(&Key(handle), &name)
}

fn query(key: &Key, name: &[u16]) -> anyhow::Result<Option<(u32, Vec<u8>)>> {
    let mut count = 0;
    let mut kind = REG_VALUE_TYPE::default();
    let name = PCWSTR(name.as_ptr());
    let status =
        unsafe { RegQueryValueExW(key.0, name, None, Some(&mut kind), None, Some(&mut count)) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status.ok()?;
    anyhow::ensure!(count <= 64 * 1024, "Explorer registry value exceeds 64 KiB");
    let mut bytes = vec![0; count as usize];
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name,
            None,
            Some(&mut kind),
            Some(bytes.as_mut_ptr()),
            Some(&mut count),
        )
    };
    status.ok()?;
    bytes.truncate(count as usize);
    Ok(Some((kind.0, bytes)))
}

pub fn set(key: &str, name: &str, value: Option<(u32, &[u8])>) -> anyhow::Result<()> {
    let subkey = wide(key);
    let name = wide(name);
    let mut handle = HKEY::default();
    let subkey = PCWSTR(subkey.as_ptr());
    let status = if value.is_some() {
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut handle,
                None,
            )
        }
    } else {
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey, None, KEY_SET_VALUE, &mut handle) }
    };
    if value.is_none() && matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(());
    }
    status.ok()?;
    let key = Key(handle);
    let name = PCWSTR(name.as_ptr());
    let status = match value {
        Some((kind, bytes)) => unsafe {
            RegSetValueExW(key.0, name, None, REG_VALUE_TYPE(kind), Some(bytes))
        },
        None => unsafe { RegDeleteValueW(key.0, name) },
    };
    if status != ERROR_SUCCESS && !(value.is_none() && status == ERROR_FILE_NOT_FOUND) {
        status.ok()?;
    }
    // Keep the recovery record until all registry writes have reached disk.
    unsafe { RegFlushKey(key.0) }.ok()?;
    Ok(())
}

pub fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_current_user_key_round_trips_raw_values() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = format!(r"Software\fyler-test-{}-{suffix}", std::process::id());
        struct Cleanup(Vec<u16>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = unsafe {
                    windows::Win32::System::Registry::RegDeleteTreeW(
                        HKEY_CURRENT_USER,
                        PCWSTR(self.0.as_ptr()),
                    )
                };
            }
        }
        let _cleanup = Cleanup(wide(&path));
        assert_eq!(read(&path, "").unwrap(), None);
        set(&path, "", Some((3, &[0, 10, 0, 255]))).unwrap();
        assert_eq!(read(&path, "").unwrap(), Some((3, vec![0, 10, 0, 255])));
        set(&path, "", None).unwrap();
        assert_eq!(read(&path, "").unwrap(), None);
    }
}
