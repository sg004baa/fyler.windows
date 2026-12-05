//! Explicit Windows sign-in for an existing network location.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, Prefix};
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use anyhow::Context;
use windows_sys::Win32::Foundation::{
    ERROR_BAD_USERNAME, ERROR_CONNECTION_UNAVAIL, ERROR_INVALID_PASSWORD, ERROR_LOGON_FAILURE,
    ERROR_NOT_AUTHENTICATED, ERROR_PASSWORD_EXPIRED, ERROR_PASSWORD_MUST_CHANGE, ERROR_SUCCESS,
};
use windows_sys::Win32::NetworkManagement::WNet::{
    CONNECT_INTERACTIVE, CONNECT_PROMPT, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK,
    WNetAddConnection3W, WNetGetConnectionW,
};

static SIGN_IN: Mutex<()> = Mutex::new(());

pub fn requires_credentials(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let Some(code) = cause
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
        else {
            return false;
        };
        matches!(
            code as u32,
            ERROR_LOGON_FAILURE
                | ERROR_INVALID_PASSWORD
                | ERROR_PASSWORD_EXPIRED
                | ERROR_PASSWORD_MUST_CHANGE
                | ERROR_BAD_USERNAME
                | ERROR_NOT_AUTHENTICATED
        )
    })
}

/// Attempts authentication for an existing UNC path or mapped drive. The
/// credentials and connection belong to Windows and the current logon session.
pub fn reconnect(path: &Path) -> anyhow::Result<bool> {
    let Some(mut remote) = share(path) else {
        return Ok(false);
    };
    let _sign_in = SIGN_IN
        .try_lock()
        .map_err(|_| anyhow::anyhow!("Another Windows network sign-in is already open"))?;
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: remote.as_mut_ptr(),
        ..Default::default()
    };
    let result = unsafe {
        WNetAddConnection3W(
            null_mut(),
            &resource,
            null(),
            null(),
            CONNECT_TEMPORARY | CONNECT_INTERACTIVE | CONNECT_PROMPT,
        )
    };
    if result == ERROR_SUCCESS {
        return Ok(true);
    }
    Err(io::Error::from_raw_os_error(result as i32)).context("Windows network sign-in failed")
}

fn share(path: &Path) -> Option<Vec<u16>> {
    let path = crate::long_path::from_fs(path);
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::UNC(server, name) if !server.is_empty() && !name.is_empty() => {
            let remote = prefix
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>();
            (!remote[..remote.len() - 1].contains(&0)).then_some(remote)
        }
        Prefix::Disk(drive) if path.is_absolute() => {
            let device = [u16::from(drive), u16::from(b':'), 0];
            let mut remote = vec![0; 32_768];
            let mut size = remote.len() as u32;
            let result =
                unsafe { WNetGetConnectionW(device.as_ptr(), remote.as_mut_ptr(), &mut size) };
            if !matches!(result, ERROR_SUCCESS | ERROR_CONNECTION_UNAVAIL) {
                return None;
            }
            let length = remote.iter().position(|unit| *unit == 0)?;
            use std::os::windows::ffi::OsStringExt;
            let name = std::ffi::OsString::from_wide(&remote[..length]);
            if !matches!(Path::new(&name).components().next(),
                Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::UNC(..)))
            {
                return None;
            }
            remote.truncate(length + 1);
            Some(remote)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_distinct_from_permissions_and_unavailable_shares() {
        for code in [ERROR_LOGON_FAILURE, ERROR_PASSWORD_EXPIRED] {
            let error = anyhow::Error::new(io::Error::from_raw_os_error(code as i32))
                .context("could not inspect the remote folder");
            assert!(requires_credentials(&error));
        }
        for code in [5, 53, 64, 121] {
            assert!(!requires_credentials(
                &io::Error::from_raw_os_error(code).into()
            ));
        }
    }

    #[test]
    fn unc_authentication_targets_the_share_root() {
        let expected = std::ffi::OsStr::new(r"\\server\share")
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        assert_eq!(
            share(Path::new(r"\\server\share\sub\files")),
            Some(expected.clone())
        );
        assert_eq!(
            share(Path::new(r"\\?\UNC\server\share\sub")),
            Some(expected)
        );
        assert_eq!(share(Path::new(r"relative\folder")), None);
    }
}
