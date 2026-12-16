//! Typed Win32 access for per-user Explorer registration.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HANDLE,
};
use windows::Win32::Storage::FileSystem::{CommitTransaction, CreateTransaction};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyTransactedW, RegDeleteValueW, RegOpenKeyExW,
    RegOpenKeyTransactedW, RegQueryValueExW, RegSetValueExW,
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

struct Transaction(HANDLE);

impl Drop for Transaction {
    fn drop(&mut self) {
        // Closing the final handle rolls back a transaction that did not commit.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub struct Change<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub expected: Option<(u32, &'a [u8])>,
    pub value: Option<(u32, &'a [u8])>,
}

/// Check and change values while all keys are enlisted in the same HKCU
/// transaction. Never retry non-transactionally if this hive rejects TxR.
pub fn compare_batch(changes: &[Change<'_>]) -> anyhow::Result<bool> {
    let transaction = Transaction(unsafe {
        CreateTransaction(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            PCWSTR::null(),
        )
    }?);
    for change in changes {
        if !compare_in(&transaction, change)? {
            return Ok(false);
        }
    }
    unsafe { CommitTransaction(transaction.0) }?;
    Ok(true)
}

pub fn compare_replace(
    key: &str,
    name: &str,
    expected: Option<(u32, &[u8])>,
    value: Option<(u32, &[u8])>,
) -> anyhow::Result<bool> {
    compare_batch(&[Change {
        key,
        name,
        expected,
        value,
    }])
}

fn compare_in(transaction: &Transaction, change: &Change<'_>) -> anyhow::Result<bool> {
    let Change {
        key,
        name,
        expected,
        value,
    } = *change;
    let subkey = wide(key);
    let name = wide(name);
    let subkey = PCWSTR(subkey.as_ptr());
    let mut handle = HKEY::default();
    let access = KEY_QUERY_VALUE | KEY_SET_VALUE;
    let mut status = unsafe {
        RegOpenKeyTransactedW(
            HKEY_CURRENT_USER,
            subkey,
            None,
            access,
            &mut handle,
            transaction.0,
            None,
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        if expected.is_some() {
            return Ok(false);
        }
        if value.is_none() {
            return Ok(true);
        }
        status = unsafe {
            RegCreateKeyTransactedW(
                HKEY_CURRENT_USER,
                subkey,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut handle,
                None,
                transaction.0,
                None,
            )
        };
    }
    status.ok()?;
    let key = Key(handle);
    let observed = query(&key, &name)?;
    if observed
        .as_ref()
        .map(|(kind, bytes)| (*kind, bytes.as_slice()))
        != expected
    {
        return Ok(false);
    }
    if value == expected {
        return Ok(true);
    }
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
    Ok(true)
}

/// Publish a flushed backup name. Only an already-locked, validated ledger
/// transition may ask to replace its active record.
pub fn publish_recovery_record(
    from: &std::path::Path,
    to: &std::path::Path,
    replace: bool,
) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let wide = |path: &std::path::Path| {
        crate::long_path::to_fs(path)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = wide(from);
    let to = wide(to);
    let flags = if replace {
        MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }?;
    Ok(())
}

pub fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes only a disposable unique test key; run on the isolated Windows acceptance VM"]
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
        let value = (3, &[0, 10, 0, 255][..]);
        assert!(compare_replace(&path, "", None, Some(value)).unwrap());
        assert_eq!(read(&path, "").unwrap(), Some((3, vec![0, 10, 0, 255])));
        assert!(!compare_replace(&path, "", None, Some((1, &[1, 2]))).unwrap());
        assert!(!compare_replace(&path, "", Some((3, &[0])), None).unwrap());
        assert_eq!(read(&path, "").unwrap(), Some((3, vec![0, 10, 0, 255])));
        assert!(compare_replace(&path, "", Some(value), None).unwrap());
        assert_eq!(read(&path, "").unwrap(), None);
    }
}
