#![allow(non_snake_case)]

use super::{WinHwnd, sta, transfer_root};
use std::{io, path::Path};
use windows::{
    Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{
            FileOperation, IFileOperation, IFileOperationProgressSink,
            IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName,
            SIGDN_FILESYSPATH,
        },
    },
    core::{Error, HRESULT, HSTRING, PCWSTR, Ref, Result, implement},
};

#[implement(IFileOperationProgressSink)]
struct Sink {
    cancel: bool,
}

impl Sink_Impl {
    fn pre(&self, kind: &str, flags: u32) -> Result<()> {
        println!("shell_pre,{kind},flags={flags:#x},cancel={}", self.cancel);
        if self.cancel {
            return Err(Error::from_hresult(HRESULT(0x800704C7_u32 as i32)));
        }
        Ok(())
    }

    fn post(&self, kind: &str, flags: u32, status: HRESULT, item: Ref<IShellItem>) -> Result<()> {
        let path = item.as_ref().and_then(|item| unsafe {
            let path = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let text = path.to_string().ok();
            CoTaskMemFree(Some(path.as_ptr().cast()));
            text
        });
        println!(
            "shell_post,{kind},flags={flags:#x},hr={:#x},actual={path:?}",
            status.0
        );
        Ok(())
    }
}

impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> Result<()> {
        println!("shell_begin");
        Ok(())
    }
    fn FinishOperations(&self, result: HRESULT) -> Result<()> {
        println!("shell_finish,hr={:#x}", result.0);
        Ok(())
    }
    fn PreRenameItem(&self, f: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        self.pre("rename", f)
    }
    fn PostRenameItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        item: Ref<IShellItem>,
    ) -> Result<()> {
        self.post("rename", f, hr, item)
    }
    fn PreMoveItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        self.pre("move", f)
    }
    fn PostMoveItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        item: Ref<IShellItem>,
    ) -> Result<()> {
        self.post("move", f, hr, item)
    }
    fn PreCopyItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        self.pre("copy", f)
    }
    fn PostCopyItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        item: Ref<IShellItem>,
    ) -> Result<()> {
        self.post("copy", f, hr, item)
    }
    fn PreDeleteItem(&self, f: u32, _: Ref<IShellItem>) -> Result<()> {
        self.pre("delete", f)
    }
    fn PostDeleteItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        hr: HRESULT,
        item: Ref<IShellItem>,
    ) -> Result<()> {
        self.post("delete", f, hr, item)
    }
    fn PreNewItem(&self, f: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        self.pre("new", f)
    }
    fn PostNewItem(
        &self,
        f: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        hr: HRESULT,
        item: Ref<IShellItem>,
    ) -> Result<()> {
        self.post("new", f, hr, item)
    }
    fn UpdateProgress(&self, total: u32, completed: u32) -> Result<()> {
        println!("shell_progress,{completed},{total}");
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

fn item(path: &Path) -> Result<IShellItem> {
    let path = path.to_string_lossy();
    let name = HSTRING::from(path.strip_prefix(r"\\?\").unwrap_or(&path));
    unsafe { SHCreateItemFromParsingName(&name, None::<&windows::Win32::System::Com::IBindCtx>) }
}

pub(super) fn copy(hwnd: WinHwnd, cancel: bool) -> io::Result<String> {
    let (_ole, _) = sta()?;
    let root = transfer_root()?;
    let source = root.join("outgoing.txt");
    let destination = root.join("shell-target");
    if !std::fs::symlink_metadata(&source)?.is_file() || destination.canonicalize()? != destination
    {
        return Err(io::Error::other(
            "Expected generated source and non-redirected fixture child directory",
        ));
    }
    let source = item(&source).map_err(io::Error::other)?;
    let destination = item(&destination).map_err(io::Error::other)?;
    let result = (|| unsafe {
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        let sink: IFileOperationProgressSink = Sink { cancel }.into();
        operation.SetOwnerWindow(hwnd)?;
        let cookie = operation.Advise(&sink)?;
        let queued = operation.CopyItem(
            &source,
            &destination,
            PCWSTR::null(),
            None::<&IFileOperationProgressSink>,
        );
        let completed = queued.and_then(|()| operation.PerformOperations());
        let aborted = operation.GetAnyOperationsAborted();
        operation.Unadvise(cookie)?;
        let aborted = aborted?.as_bool();
        println!("shell_result,completed={completed:?},aborted={aborted}");
        Ok::<_, Error>(format!("Shell result {completed:?}, aborted {aborted}"))
    })();
    result.map_err(io::Error::other)
}
