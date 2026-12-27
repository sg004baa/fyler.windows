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

use crate::index_acl::private_dacl;
use anyhow::{Context, Result, ensure};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, LocalFree},
    Security::{
        ACE_HEADER, ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetLengthSid, GetSecurityDescriptorControl, IsValidAcl,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, READ_CONTROL,
    },
};

const SYSTEM: &str = "S-1-5-18";
const NAME: &str = "fyler-filename-index";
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
    let mut dacl = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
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
    // SAFETY: The descriptor allocation owns this DACL until verification returns.
    unsafe { verify_dacl(dacl, sid, directory) }?;
    Ok(())
}

/// SAFETY: `dacl` must be NULL or point to a DACL owned by a live OS descriptor.
unsafe fn verify_dacl(dacl: *const ACL, sid: &str, directory: bool) -> Result<()> {
    // GetSecurityInfo returned a descriptor-owned ACL, but its policy and
    // structure are untrusted. Reject NULL ACLs, malformed ACLs and any count
    // other than the two principals the cache creator installed.
    ensure!(
        !dacl.is_null() && unsafe { IsValidAcl(dacl) } != 0,
        "Index cache ACL unavailable"
    );
    ensure!(
        unsafe { (*dacl).AceCount } == 2,
        "Unexpected index cache access policy"
    );

    // The process token's SID is already in numeric S-R-I-S format. Convert
    // it to binary instead of stringifying the DACL: SDDL can abbreviate
    // the same SID (for example the local Administrator as LA).
    let numeric: Vec<_> = sid.encode_utf16().chain([0]).collect();
    let mut binary = null_mut();
    check(unsafe { ConvertStringSidToSidW(numeric.as_ptr(), &mut binary) })?;
    let _binary = Allocation(binary);
    ensure!(!binary.is_null(), "Index cache user SID unavailable");
    // SAFETY: ConvertStringSidToSidW returned a valid LocalAlloc SID, owned
    // above throughout the comparison; GetLengthSid reports its full size.
    let user =
        unsafe { std::slice::from_raw_parts(binary.cast::<u8>(), GetLengthSid(binary) as usize) };

    let mut aces: [&[u8]; 2] = [&[], &[]];
    for (index, slot) in aces.iter_mut().enumerate() {
        let mut ace = null_mut();
        check(unsafe { GetAce(dacl, index as u32, &mut ace) })?;
        ensure!(!ace.is_null(), "Index cache ACE unavailable");
        // SAFETY: IsValidAcl validated the structure; GetAce returned a
        // pointer to this ACE in the still-owned DACL. Read only the ACE's
        // own reported size, never the ACL's unused capacity.
        *slot = unsafe {
            let size = (*ace.cast::<ACE_HEADER>()).AceSize as usize;
            std::slice::from_raw_parts(ace.cast::<u8>(), size)
        };
    }
    ensure!(
        private_dacl(&aces, user, directory),
        "Unexpected index cache access policy"
    );
    Ok(())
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
    fn native_dacl_preserves_full_administrator_sid_identity() -> Result<()> {
        use windows_sys::Win32::Security::GetSecurityDescriptorDacl;

        // Include an Administrator RID without requiring an Administrator
        // account or touching a real system/security ACL in this test.
        let user = "S-1-5-21-100-200-300-500";
        let sddl = format!("D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)");
        let encoded: Vec<_> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                encoded.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        let descriptor = Allocation(descriptor);
        let mut present = 0;
        let mut dacl = null_mut();
        let mut defaulted = 0;
        check(unsafe {
            GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
        })?;
        assert_ne!(present, 0);
        // SAFETY: dacl points into the live descriptor just created above.
        unsafe {
            verify_dacl(dacl, user, true)?;
            assert!(verify_dacl(dacl, "S-1-5-21-400-200-300-500", true).is_err());
            assert!(verify_dacl(dacl, "S-1-5-32-544", true).is_err());
            assert!(verify_dacl(null_mut(), user, true).is_err());
        }
        Ok(())
    }

    /// Create only the generated file, specifying its owner but allowing Windows
    /// to inherit its DACL from the private parent. Never change an existing ACL.
    fn create_user_owned_fixture(path: &Path, sid: &str) -> Result<()> {
        use std::{io::Write, os::windows::io::FromRawHandle};
        use windows_sys::Win32::{
            Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
        };

        let owner: Vec<_> = format!("O:{sid}").encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                owner.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        let descriptor = Allocation(descriptor);
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        // CREATE_NEW cannot overwrite an existing file, and only the owner is
        // explicit: the actual inherited DACL is verified by prepare below.
        let handle = unsafe {
            CreateFileW(
                wide(path).as_ptr(),
                GENERIC_WRITE,
                0,
                &security,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: CreateFileW returned a new owned handle; File closes it on drop.
        let mut file = unsafe { std::fs::File::from_raw_handle(handle) };
        file.write_all(b"generated ACL fixture; not a DB")?;
        Ok(())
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
        let sid = crate::host_pipe::process_user_sid()?;
        let default_owner = crate::host_pipe::process_default_owner_sid()?;
        let path = cache.join("filename-v1.sqlite3");
        std::fs::write(&path, b"generated ACL fixture; not a DB")?;
        // Windows assigns TokenOwner, not necessarily TokenUser, by default.
        // The supported non-elevated user path must still succeed. An elevated
        // runner may create a group-owned file, which must still fail closed.
        if default_owner == sid || default_owner == SYSTEM {
            assert_eq!(prepare(base.path())?, cache);
        } else {
            let rejection = prepare(base.path())
                .expect_err("a group-owned or foreign-owned child must be rejected");
            assert!(matches!(
                rejection.downcast_ref::<PrepareStep>(),
                Some(PrepareStep::CacheEntry)
            ));
            assert!(
                rejection.chain().any(|cause| {
                    cause.to_string() == "Index cache belongs to a different owner"
                })
            );
        }
        std::fs::remove_file(&path)?;
        // Exercise successful reuse under every CI token, without weakening
        // the production owner check or altering the process token.
        create_user_owned_fixture(&path, &sid)?;
        assert_eq!(prepare(base.path())?, cache);
        Ok(())
    }
}
