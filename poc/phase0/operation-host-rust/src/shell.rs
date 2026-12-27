use std::{ffi::c_void, io, path::Path, ptr::null_mut, sync::mpsc, thread, time::Duration};
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, IBindCtx,
        },
        UI::Shell::{
            FileOperation, IFileOperation, IFileOperationProgressSink, IShellItem,
            SHCreateItemFromParsingName,
        },
    },
    core::{HRESULT, HSTRING, PCWSTR},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetWindowThreadProcessId, IsWindow, MSG,
    PM_REMOVE, PeekMessageW, TranslateMessage, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

pub fn check_owner(owner: usize, client_pid: u32) -> io::Result<()> {
    let mut actual = 0;
    let owner = owner as *mut c_void;
    if unsafe { IsWindow(owner) } == 0
        || unsafe { GetWindowThreadProcessId(owner, &mut actual) } == 0
        || actual != client_pid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Shell owner is absent or does not belong to the authenticated client",
        ));
    }
    Ok(())
}

// This COM object is created, called and dropped on one blocking STA thread.
pub fn transfer(
    root: &Path,
    destination_name: &str,
    move_file: bool,
    cancel: bool,
    owner: usize,
    client_pid: u32,
) -> io::Result<bool> {
    check_owner(owner, client_pid)?;
    let _sta = Sta::new().map_err(io::Error::other)?;
    let root = root.to_string_lossy();
    let root = root.strip_prefix(r"\\?\").unwrap_or(&root);
    let source_path = HSTRING::from(format!(r"{root}\source.txt"));
    let target_path = HSTRING::from(root);
    let name = HSTRING::from(destination_name);
    unsafe {
        let source: IShellItem = SHCreateItemFromParsingName(&source_path, None::<&IBindCtx>)
            .map_err(io::Error::other)?;
        let target: IShellItem = SHCreateItemFromParsingName(&target_path, None::<&IBindCtx>)
            .map_err(io::Error::other)?;
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)
            .map_err(io::Error::other)?;
        op.SetOwnerWindow(HWND(owner as *mut c_void))
            .map_err(io::Error::other)?;
        let sink: IFileOperationProgressSink = progress::Sink { cancel }.into();
        let cookie = op.Advise(&sink).map_err(io::Error::other)?;
        let queued = if move_file {
            op.MoveItem(
                &source,
                &target,
                PCWSTR(name.as_ptr()),
                None::<&IFileOperationProgressSink>,
            )
        } else {
            op.CopyItem(
                &source,
                &target,
                PCWSTR(name.as_ptr()),
                None::<&IFileOperationProgressSink>,
            )
        };
        let completed = queued.and_then(|()| op.PerformOperations());
        let aborted = op.GetAnyOperationsAborted().map(|value| value.as_bool());
        let detached = op.Unadvise(cookie);
        pump_messages();
        println!("shell_result,performed={completed:?},aborted={aborted:?}");
        detached.map_err(io::Error::other)?;
        let sink_cancelled = cancel
            && completed
                .as_ref()
                .is_err_and(|err| err.code() == HRESULT(0x8007_04C7_u32 as i32));
        if aborted.map_err(io::Error::other)? || sink_cancelled {
            return Ok(true);
        }
        completed.map_err(io::Error::other)?;
        Ok(false)
    }
}

struct Sta;

impl Sta {
    fn new() -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Sta {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

pub struct Owner {
    pub hwnd: usize,
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Owner {
    pub fn create(visible: bool) -> io::Result<Self> {
        let (send, ready) = mpsc::sync_channel(1);
        let (stop, receive) = mpsc::channel();
        let thread = thread::spawn(move || {
            let class: Vec<u16> = "STATIC".encode_utf16().chain([0]).collect();
            let title: Vec<u16> = "Phase 0 Operation Host Shell owner"
                .encode_utf16()
                .chain([0])
                .collect();
            let style = WS_OVERLAPPEDWINDOW | if visible { WS_VISIBLE } else { 0 };
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    style,
                    150,
                    150,
                    450,
                    200,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if hwnd.is_null() {
                let _ = send.send(Err(io::Error::last_os_error()));
                return;
            }
            let _ = send.send(Ok(hwnd as usize));
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                receive.recv_timeout(Duration::from_millis(10))
            {
                pump_messages();
            }
            unsafe { DestroyWindow(hwnd) };
        });
        let hwnd = ready.recv().map_err(io::Error::other)??;
        Ok(Self {
            hwnd,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

mod progress;
