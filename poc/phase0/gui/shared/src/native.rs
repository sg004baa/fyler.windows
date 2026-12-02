//! Windows integration shared by the two front ends.
mod shell;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    ffi::{OsString, c_void},
    fs::{self, OpenOptions},
    io::{self, Write},
    mem::size_of,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows::Win32::Foundation::HWND as WinHwnd;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_MOVE, OleInitialize, OleUninitialize},
    },
    UI::{
        Controls::Dialogs::{
            CommDlgExtendedError, GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
            OPENFILENAMEW,
        },
        Shell::{DROPFILES, DragQueryFileW},
    },
};

#[derive(Clone, Copy)]
pub enum Action {
    Copy,
    Cut,
    Paste,
    Dialog,
    ShellCopy,
    ShellCancel,
}

pub const ACTIONS: &[(Action, &str)] = &[
    (Action::Copy, "Copy file"),
    (Action::Cut, "Cut file"),
    (Action::Paste, "Paste file"),
    (Action::Dialog, "Open dialog"),
    (Action::ShellCopy, "Shell copy"),
    (Action::ShellCancel, "Shell cancel"),
];

fn owner(window: &impl HasWindowHandle) -> io::Result<HWND> {
    match window
        .window_handle()
        .map_err(|error| io::Error::other(format!("{error:?}")))?
        .as_raw()
    {
        RawWindowHandle::Win32(handle) => Ok(handle.hwnd.get() as HWND),
        _ => Err(io::Error::other("Windows HWND required")),
    }
}

fn succeed(ok: bool) -> io::Result<()> {
    ok.then_some(()).ok_or_else(io::Error::last_os_error)
}

struct Clipboard;

impl Clipboard {
    fn open(hwnd: HWND) -> io::Result<Self> {
        succeed(unsafe { OpenClipboard(hwnd) } != 0)?;
        Ok(Self)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn preferred_effect() -> io::Result<u32> {
    let name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
    let id = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
    succeed(id != 0)?;
    Ok(id)
}

fn set_data(format: u32, size: usize, fill: impl FnOnce(*mut c_void)) -> io::Result<()> {
    // The clipboard owns the HGLOBAL only if SetClipboardData succeeds.
    unsafe {
        let allocation = GlobalAlloc(GMEM_MOVEABLE, size);
        succeed(!allocation.is_null())?;
        let pointer = GlobalLock(allocation);
        if pointer.is_null() {
            let error = io::Error::last_os_error();
            GlobalFree(allocation);
            return Err(error);
        }
        fill(pointer);
        GlobalUnlock(allocation);
        if SetClipboardData(format, allocation).is_null() {
            let error = io::Error::last_os_error();
            GlobalFree(allocation);
            return Err(error);
        }
    }
    Ok(())
}

fn transfer_root() -> io::Result<PathBuf> {
    let dir = std::env::var_os("FYLER_PHASE0_TRANSFER_DIR").ok_or_else(|| {
        io::Error::other("Set FYLER_PHASE0_TRANSFER_DIR to the generated fixture")
    })?;
    let dir = fs::canonicalize(dir)?;
    if fs::read(dir.join(".fyler-phase0-fixture"))? != b"phase0\n" {
        return Err(io::Error::other("Invalid transfer fixture marker"));
    }
    Ok(dir)
}

fn offer(hwnd: HWND, cut: bool) -> io::Result<String> {
    let file = transfer_root()?.join("outgoing.txt");
    if !fs::symlink_metadata(&file)?.is_file() {
        return Err(io::Error::other("Fixture file missing"));
    }
    // Explorer expects the Win32 path without the verbatim prefix for this short local fixture.
    let physical = file.to_string_lossy();
    let physical = physical.strip_prefix(r"\\?\").unwrap_or(&physical);
    let wide: Vec<_> = OsString::from(physical)
        .encode_wide()
        .chain([0, 0])
        .collect();
    let effect = preferred_effect()?;
    let clipboard = Clipboard::open(hwnd)?;
    succeed(unsafe { EmptyClipboard() } != 0)?;
    let header_size = size_of::<DROPFILES>();
    set_data(effect, size_of::<u32>(), |pointer| unsafe {
        pointer.cast::<u32>().write(if cut {
            DROPEFFECT_MOVE
        } else {
            DROPEFFECT_COPY
        });
    })?;
    set_data(
        CF_HDROP.into(),
        header_size + wide.len() * size_of::<u16>(),
        |pointer| unsafe {
            pointer.cast::<DROPFILES>().write(DROPFILES {
                pFiles: header_size as u32,
                fWide: 1,
                ..Default::default()
            });
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                pointer.cast::<u8>().add(header_size).cast(),
                wide.len(),
            );
        },
    )?;
    drop(clipboard);
    println!(
        "clipboard_offer,{},{}",
        if cut { "cut" } else { "copy" },
        file.display()
    );
    Ok(if cut {
        "Cut offered to Windows"
    } else {
        "Copy offered to Windows"
    }
    .into())
}

fn paste(hwnd: HWND) -> io::Result<String> {
    let root = transfer_root()?;
    let effect_id = preferred_effect()?;
    let clipboard = Clipboard::open(hwnd)?;
    let (file, effect) = unsafe {
        let files = GetClipboardData(CF_HDROP.into());
        if files.is_null() || DragQueryFileW(files, u32::MAX, null_mut(), 0) != 1 {
            return Err(io::Error::other("Clipboard requires one fixture file"));
        }
        let count = DragQueryFileW(files, 0, null_mut(), 0);
        let mut name = vec![0; count as usize + 1];
        if count == 0 || DragQueryFileW(files, 0, name.as_mut_ptr(), count + 1) != count {
            return Err(io::Error::other("Clipboard path unreadable"));
        }
        let preferred = GetClipboardData(effect_id);
        let effect = if !preferred.is_null() && GlobalSize(preferred) >= size_of::<u32>() {
            let pointer = GlobalLock(preferred);
            succeed(!pointer.is_null())?;
            let result = pointer.cast::<u32>().read_unaligned();
            GlobalUnlock(preferred);
            result
        } else {
            DROPEFFECT_COPY
        };
        (
            PathBuf::from(OsString::from_wide(&name[..count as usize])),
            effect,
        )
    };
    drop(clipboard);
    let source = root.join("incoming.txt");
    if !fs::symlink_metadata(&file)?.is_file() || fs::canonicalize(&file)? != source {
        return Err(io::Error::other(
            "Only incoming.txt in the fixture can be pasted",
        ));
    }
    let destination = root.join("pasted.txt");
    let bytes = fs::read(&source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)?;
    output.write_all(&bytes)?;
    output.sync_all()?;
    // This clipboard PoC only acknowledges copying. A requested MOVE is preserved as an
    // observation until managed transfer and the performed-effect protocol are implemented.
    println!(
        "clipboard_paste,requested={effect},actual=copy,bytes={}",
        bytes.len()
    );
    Ok(format!(
        "Copied {} bytes to pasted.txt (requested effect {effect})",
        bytes.len()
    ))
}

struct Ole;

impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn sta() -> io::Result<(Ole, i32)> {
    let hr = unsafe { OleInitialize(null()) };
    if hr < 0 {
        return Err(io::Error::other(format!("OleInitialize HRESULT {hr:#x}")));
    }
    Ok((Ole, hr))
}

fn standard_dialog(hwnd: HWND) -> io::Result<String> {
    let (_ole, hr) = sta()?;
    let mut selected = vec![0; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: selected.as_mut_ptr(),
        nMaxFile: selected.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    println!("dialog_open,hwnd={hwnd:p},sta_hr={hr:#x}");
    if unsafe { GetOpenFileNameW(&mut dialog) } != 0 {
        println!("dialog_close,selected");
        Ok("Windows dialog selected a file".into())
    } else {
        let code = unsafe { CommDlgExtendedError() };
        println!("dialog_close,code={code:#x}");
        if code == 0 {
            Ok("Windows dialog cancelled".into())
        } else {
            Err(io::Error::other(format!("Common dialog error {code:#x}")))
        }
    }
}

pub fn perform(window: &impl HasWindowHandle, action: Action) -> String {
    let result = owner(window).and_then(|hwnd| match action {
        Action::Copy => offer(hwnd, false),
        Action::Cut => offer(hwnd, true),
        Action::Paste => paste(hwnd),
        Action::Dialog => standard_dialog(hwnd),
        Action::ShellCopy => shell::copy(WinHwnd(hwnd), false),
        Action::ShellCancel => shell::copy(WinHwnd(hwnd), true),
    });
    result.unwrap_or_else(|err| {
        eprintln!("native_error,{err}");
        err.to_string()
    })
}

pub fn transfer_drop(paths: &[PathBuf]) -> String {
    let result = (|| {
        let root = transfer_root()?;
        let [path] = paths else {
            return Err(io::Error::other("Drop one fixture file"));
        };
        let source = root.join("incoming.txt");
        if !fs::symlink_metadata(path)?.is_file() || fs::canonicalize(path)? != source {
            return Err(io::Error::other("Drop requires the generated incoming.txt"));
        }
        let bytes = fs::read(source)?;
        let mut target = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join("dropped.txt"))?;
        target.write_all(&bytes)?;
        target.sync_all()?;
        println!("drop_committed,actual=copy,bytes={}", bytes.len());
        Ok(format!("Dropped {} bytes into dropped.txt", bytes.len()))
    })();
    result.unwrap_or_else(|error: io::Error| {
        eprintln!("drop_rejected,{error}");
        error.to_string()
    })
}

pub fn drag_out(window: &impl HasWindowHandle) -> String {
    use windows::{
        Win32::{
            System::{
                Com::{CoTaskMemFree, IBindCtx, IDataObject},
                Ole::{DROPEFFECT_COPY, IDropSource},
            },
            UI::Shell::{
                Common::ITEMIDLIST, IShellFolder, SHBindToParent, SHDoDragDrop, SHParseDisplayName,
            },
        },
        core::PCWSTR,
    };
    let result = (|| {
        let hwnd = WinHwnd(owner(window)?);
        let file = transfer_root()?.join("outgoing.txt");
        if !fs::symlink_metadata(&file)?.is_file() {
            return Err(io::Error::other("Fixture file missing"));
        }
        let physical = file.to_string_lossy();
        let physical = physical.strip_prefix(r"\\?\").unwrap_or(&physical);
        let wide: Vec<u16> = physical.encode_utf16().chain([0]).collect();
        let (_ole, _) = sta()?;
        // The absolute PIDL owns the storage for the leaf returned by SHBindToParent.
        struct Pidl(*mut ITEMIDLIST);
        impl Drop for Pidl {
            fn drop(&mut self) {
                unsafe { CoTaskMemFree(Some(self.0.cast())) };
            }
        }
        unsafe {
            let mut absolute = Pidl(null_mut());
            SHParseDisplayName(
                PCWSTR(wide.as_ptr()),
                None::<&IBindCtx>,
                &mut absolute.0,
                0,
                None,
            )
            .map_err(io::Error::other)?;
            let mut leaf = null_mut();
            let parent: IShellFolder =
                SHBindToParent(absolute.0, Some(&mut leaf)).map_err(io::Error::other)?;
            let data: IDataObject = parent
                .GetUIObjectOf(hwnd, &[leaf], None)
                .map_err(io::Error::other)?;
            println!("drag_start,allowed=copy");
            let effect = SHDoDragDrop(Some(hwnd), &data, None::<&IDropSource>, DROPEFFECT_COPY)
                .map_err(io::Error::other)?;
            println!("drag_completed,effect={}", effect.0);
            Ok(format!("OLE drag returned effect {}", effect.0))
        }
    })();
    result.unwrap_or_else(|error: io::Error| {
        eprintln!("drag_failed,{error}");
        error.to_string()
    })
}
