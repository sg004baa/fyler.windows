//! Local, logon-scoped Operation Host pipe. Adapted from the Phase 0 Host probe.

use std::{
    ffi::c_void,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, HANDLE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SECURITY_ATTRIBUTES,
        TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
        TokenLogonSid, TokenStatistics, TokenUser,
    },
    System::{
        Pipes::{
            GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, ImpersonateNamedPipeClient,
        },
        Threading::{
            GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    },
};

const MAX_FRAME: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    user: String,
    logon: String,
    auth_low: u32,
    auth_high: i32,
}

impl Identity {
    pub fn process() -> io::Result<Self> {
        process_identity(unsafe { GetCurrentProcess() })
    }

    pub fn pipe_name(&self) -> String {
        self.scoped_pipe_name("fixture-v1")
    }

    pub fn scoped_pipe_name(&self, scope: &str) -> String {
        format!(
            r"\\.\pipe\fyler-{scope}-{}-{}",
            self.auth_high, self.auth_low
        )
    }

    pub fn check_client(&self, pipe: &NamedPipeServer) -> io::Result<()> {
        // The calling async worker never yields while it holds the impersonation token.
        check(unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) })?;
        let peer = (|| {
            let mut token = null_mut();
            check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) })?;
            let token = unsafe { OwnedHandle::from_raw_handle(token) };
            identity(token.as_raw_handle())
        })();
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
        self.verify(peer?)?;
        let mut pid = 0;
        check(unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) })?;
        self.check_process(pid)
    }

    /// Only used synchronously within an out-of-process COM callback.
    /// Never dispatch or touch the Shell item until the process token is back.
    pub(crate) fn check_com_caller(&self) -> anyhow::Result<()> {
        use windows::Win32::System::Com::{CoImpersonateClient, CoRevertToSelf};
        unsafe { CoImpersonateClient()? };
        let peer = thread_identity();
        if unsafe { CoRevertToSelf() }.is_err() {
            std::process::abort();
        }
        Ok(self.verify(peer?)?)
    }

    fn check_server(&self, pipe: &NamedPipeClient) -> io::Result<()> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) })?;
        self.check_process(pid)
    }

    fn check_process(&self, pid: u32) -> io::Result<()> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        self.verify(process_identity(process.as_raw_handle())?)?;
        let mut image = vec![0u16; 32768];
        let mut len = image.len() as u32;
        check(unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, image.as_mut_ptr(), &mut len)
        })?;
        let actual = String::from_utf16_lossy(&image[..len as usize]);
        let expected = std::env::current_exe()?;
        if !expected.to_string_lossy().eq_ignore_ascii_case(&actual) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected process image",
            ));
        }
        Ok(())
    }

    fn verify(&self, peer: Self) -> io::Result<()> {
        if self != &peer {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected OS user or logon",
            ));
        }
        Ok(())
    }
}

pub fn server(name: &str, identity: &Identity, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor = format!("D:P(A;;GA;;;{})", identity.logon);
    let sddl: Vec<u16> = descriptor.encode_utf16().chain([0]).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    })?;
    let descriptor = LocalMemory(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}

pub async fn client(name: &str) -> io::Result<NamedPipeClient> {
    let options = ClientOptions::new();
    let identity = Identity::process()?;
    for _ in 0..50 {
        match options.open(name) {
            Ok(pipe) => {
                identity.check_server(&pipe)?;
                return Ok(pipe);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "pipe remains busy"))
}

pub async fn read(pipe: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let size = pipe.read_u32_le().await? as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame length",
        ));
    }
    let mut message = vec![0; size];
    pipe.read_exact(&mut message).await?;
    Ok(message)
}

pub async fn write(pipe: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
    if message.is_empty() || message.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid frame length",
        ));
    }
    pipe.write_u32_le(message.len() as u32).await?;
    pipe.write_all(message).await
}

fn thread_identity() -> io::Result<Identity> {
    let mut token = null_mut();
    check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) })?;
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    identity(token.as_raw_handle())
}

fn process_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // TOKEN_QUERY is sufficient and the returned handle belongs to the caller.
    check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn process_identity(process: HANDLE) -> io::Result<Identity> {
    let token = process_token(process)?;
    identity(token.as_raw_handle())
}

/// Disk cache ownership is account-scoped, not a credential for a pipe peer.
/// It does not need a logon group or authentication ID.
pub(crate) fn process_user_sid() -> io::Result<String> {
    let token = process_token(unsafe { GetCurrentProcess() })?;
    token_user_sid(token.as_raw_handle())
}

/// The default owner of files created without an explicit owner may be a group
/// rather than the token user (notably on an elevated Windows CI runner).
#[cfg(test)]
pub(crate) fn process_default_owner_sid() -> io::Result<String> {
    use windows_sys::Win32::Security::{TOKEN_OWNER, TokenOwner};

    let token = process_token(unsafe { GetCurrentProcess() })?;
    let buffer = token_info(token.as_raw_handle(), TokenOwner)?;
    // The owner SID is stored inside this aligned buffer by GetTokenInformation.
    let owner = unsafe { &*buffer.as_ptr().cast::<TOKEN_OWNER>() };
    sid_string(owner.Owner)
}

fn token_user_sid(token: HANDLE) -> io::Result<String> {
    let buffer = token_info(token, TokenUser)?;
    // GetTokenInformation populates this aligned buffer. Its SID pointer stays
    // inside the buffer for the duration of conversion.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

fn identity(token: HANDLE) -> io::Result<Identity> {
    let user = token_user_sid(token)?;
    let groups = token_info(token, TokenLogonSid)?;
    let stats = token_info(token, TokenStatistics)?;
    // Each buffer is pointer-aligned and populated by GetTokenInformation. SID
    // pointers are used while the buffers returned by that call are still alive.
    let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
    let stats = unsafe { &*stats.as_ptr().cast::<TOKEN_STATISTICS>() };
    if groups.GroupCount != 1 {
        return Err(io::Error::other("expected one logon SID"));
    }
    Ok(Identity {
        user,
        logon: sid_string(groups.Groups[0].Sid)?,
        auth_low: stats.AuthenticationId.LowPart,
        auth_high: stats.AuthenticationId.HighPart,
    })
}

fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<usize>> {
    let mut size = 0;
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut size) };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || size == 0 {
        return Err(error);
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    check(unsafe {
        GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), size, &mut size)
    })?;
    Ok(buffer)
}

pub(crate) fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
    let memory = LocalMemory(text.cast());
    let mut len = 0;
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        let result = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        drop(memory);
        Ok(result)
    }
}

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
