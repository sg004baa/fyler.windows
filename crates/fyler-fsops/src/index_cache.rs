//! Dedicated cache root created with a private protected DACL. Unexpected
//! policies are rejected, never rewritten; this cannot alter the app profile.
use std::{
    ffi::c_void,
    io,
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
};

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, LocalFree},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, READ_CONTROL,
    },
};

const NAME: &str = "fyler-filename-index";
const SYSTEM: &str = "S-1-5-18";
const INDEX_CHILDREN: &[&str] = &[
    "filename-v1.sqlite3",
    "filename-v1.sqlite3-journal",
    "filename-v1.sqlite3-wal",
    "filename-v1.sqlite3-shm",
    "disabled",
];

#[derive(Clone, Copy, Debug)]
pub enum PrepareStep {
    ProfileVolume,
    ProcessToken,
    LocateDirectory,
    CreateDirectory,
    CacheVolume,
    CachePermissions,
    CacheEntry,
}

impl std::fmt::Display for PrepareStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ProfileVolume => {
                "Could not verify the profile's local fixed disk or folder hierarchy."
            }
            Self::ProcessToken => "Could not identify the Windows user for the filename index.",
            Self::LocateDirectory => "Could not inspect the filename index folder.",
            Self::CreateDirectory => "Could not create the private filename index folder.",
            Self::CacheVolume => {
                "Could not verify the filename index folder's local disk or hierarchy."
            }
            Self::CachePermissions => {
                "The filename index folder's ownership or permissions could not be verified."
            }
            Self::CacheEntry => "A filename index cache entry could not be verified.",
        })
    }
}

pub fn prepare(base: &Path) -> Result<PathBuf> {
    crate::index_io::local_cache_available(base).context(PrepareStep::ProfileVolume)?;
    let sid = crate::host_pipe::process_user_sid().context(PrepareStep::ProcessToken)?;
    let cache = base.join(NAME);
    match std::fs::symlink_metadata(crate::long_path::to_fs(&cache)) {
        Ok(_) => (), // An existing folder is not recreated or modified.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_private(&cache, &sid).context(PrepareStep::CreateDirectory)?
        }
        Err(error) => return Err(error).context(PrepareStep::LocateDirectory),
    }
    crate::index_io::local_cache_available(&cache).context(PrepareStep::CacheVolume)?;
    verify_security(&cache, &sid, true).context(PrepareStep::CachePermissions)?;
    for leaf in INDEX_CHILDREN {
        let path = cache.join(leaf);
        match std::fs::symlink_metadata(crate::long_path::to_fs(&path)) {
            Ok(_) => verify_security(&path, &sid, false).context(PrepareStep::CacheEntry)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err).context(PrepareStep::CacheEntry),
        }
    }
    Ok(cache)
}

fn create_private(cache: &Path, sid: &str) -> Result<()> {
    let descriptor = format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)");
    let utf16: Vec<_> = descriptor.encode_utf16().chain([0]).collect();
    let mut address: PSECURITY_DESCRIPTOR = null_mut();
    // The input is NUL-terminated. This call returns LocalAlloc ownership.
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            utf16.as_ptr(),
            SDDL_REVISION_1,
            &mut address,
            null_mut(),
        )
    })?;
    let owned = Allocation(address);
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: owned.0,
        bInheritHandle: 0,
    };
    let name = wide(cache);
    // This only constructs the one reserved leaf beneath the verified local
    // profile. Do not repair, take ownership of, or replace an existing path.
    if unsafe { CreateDirectoryW(name.as_ptr(), &security) } == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(err.into());
        }
    }
    // Even if another instance won creation, the caller verifies the directory.
    Ok(())
}

fn verify_security(path: &Path, sid: &str, directory: bool) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(crate::long_path::to_fs(path))?;
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Check object attributes and DACL on the same read-control handle.
    // In particular, do not check a mount's target when the leaf is a link.
    check(unsafe { GetFileInformationByHandle(handle, &mut info) })?;
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Index cache reparse points are not admitted"
    );
    if directory {
        ensure!(file.metadata()?.is_dir(), "Index cache is not a directory");
    } else {
        ensure!(
            file.metadata()?.is_file() && info.nNumberOfLinks == 1,
            "Index cache entry is not a single regular file"
        );
    }
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32).into());
    }
    let descriptor = Allocation(descriptor);
    ensure!(!owner.is_null(), "Index cache owner unavailable");
    let owner = crate::host_pipe::sid_string(owner)?;
    ensure!(
        owner == sid || (!directory && owner == SYSTEM),
        "Index cache belongs to a different owner"
    );

    let mut flags = 0;
    let mut revision = 0;
    check(unsafe { GetSecurityDescriptorControl(descriptor.0, &mut flags, &mut revision) })?;
    ensure!(
        !directory || flags & SE_DACL_PROTECTED != 0,
        "Existing cache directory is not private"
    );
    let mut text = null_mut();
    let mut len = 0;
    // Explicitly stringify just the DACL. Caller owns this allocation.
    check(unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            &mut len,
        )
    })?;
    let _owned = Allocation(text.cast());
    ensure!(
        !text.is_null() && (1..=4096).contains(&len),
        "Index cache ACL unavailable"
    );
    // Restrict the view to the returned length. Removing a trailing NUL is
    // harmless if the API version's length already excludes it.
    let units = unsafe { std::slice::from_raw_parts(text, len as usize) };
    let sddl = String::from_utf16(units.strip_suffix(&[0]).unwrap_or(units))?;
    ensure!(
        private_dacl(&sddl, sid, directory),
        "Unexpected index cache access policy"
    );
    Ok(())
}

/// Only the ordinary two-principal DACL generated by this tool is accepted.
/// Do not interpret object, conditional, or deny ACEs from outside this cache.
fn private_dacl(sddl: &str, sid: &str, directory: bool) -> bool {
    let Some((prefix, aces)) = sddl.split_once('(') else {
        return false;
    };
    if !prefix.starts_with("D:") || !aces.ends_with(')') {
        return false;
    }
    let mut user = false;
    let mut system = false;
    for entry in aces[..aces.len() - 1].split(")(") {
        let fields = entry.split(';').collect::<Vec<_>>();
        if fields.len() != 6 || fields[0] != "A" || !fields[3].is_empty() || !fields[4].is_empty() {
            return false;
        }
        if directory && (!fields[1].contains("OI") || !fields[1].contains("CI")) {
            return false;
        }
        match fields[5] {
            "SY" | SYSTEM if !system => system = true,
            who if who == sid && !user => user = true,
            _ => return false,
        }
    }
    user && system
}
fn wide(path: &Path) -> Vec<u16> {
    crate::long_path::to_fs(path)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect()
}
fn check(value: i32) -> Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error()).context("Index cache security setup failed")
    } else {
        Ok(())
    }
}
struct Allocation(*mut c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        // All non-null pointers came from a Windows API returning LocalAlloc ownership.
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unix_style_unrestricted_or_foreign_acl_is_not_private() {
        let sid = "S-1-5-21-1-2-3-4";
        let ours = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)");
        assert!(private_dacl(&ours, sid, true));
        assert!(!private_dacl(&format!("{ours}(A;OICI;FR;;;WD)"), sid, true));
        assert!(!private_dacl("D:NO_ACCESS_CONTROL", sid, true));
        assert!(!private_dacl(&ours, "S-1-5-21-1-2-3-5", true));
    }

    #[test]
    fn only_generated_private_index_directory_is_accepted() -> Result<()> {
        let base = tempfile::tempdir()?;
        let foreign = base.path().join(NAME);
        std::fs::create_dir(&foreign)?;
        let rejection = prepare(base.path()).expect_err("an inherited DACL is not an index cache");
        assert!(matches!(
            rejection.downcast_ref::<PrepareStep>(),
            Some(PrepareStep::CachePermissions)
        ));
        assert!(foreign.is_dir());
        std::fs::remove_dir(&foreign)?;
        let cache = prepare(base.path())?;
        std::fs::write(
            cache.join("filename-v1.sqlite3"),
            b"generated ACL fixture; not a DB",
        )?;
        assert_eq!(prepare(base.path())?, cache);
        Ok(())
    }
}
