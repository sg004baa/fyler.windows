//! Read-only Shell namespace invalidation for the Recycle Bin. Do not
//! enumerate the bin, follow a PIDL, or mutate files in a window callback.
use anyhow::{Result, ensure};
use std::{
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Com::CoTaskMemFree,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            Shell::{
                DefSubclassProc, FOLDERID_RecycleBinFolder, GetWindowSubclass,
                RemoveWindowSubclass, SHCNE_DISKEVENTS, SHCNRF_NewDelivery, SHCNRF_ShellLevel,
                SHChangeNotification_Lock, SHChangeNotification_Unlock, SHChangeNotifyDeregister,
                SHChangeNotifyEntry, SHChangeNotifyRegister, SHGetKnownFolderIDList,
                SetWindowSubclass,
            },
            WindowsAndMessaging::{GetWindowThreadProcessId, WM_APP, WM_NCDESTROY},
        },
    },
    core::BOOL,
};

// Shell registration and shared-message protocol:
// https://learn.microsoft.com/windows/win32/api/shlobj_core/nf-shlobj_core-shchangenotifyregister
// Distinct from caption and native OLE callbacks.
const SUBCLASS: usize = 0x4659_5242;
const CHANGED: u32 = WM_APP + 0x42a;

struct State {
    dirty: AtomicBool,
    registration: std::cell::Cell<u32>,
    callback_ref: std::cell::Cell<bool>,
}

pub struct Watch {
    hwnd: HWND,
    state: Rc<State>,
}

impl Watch {
    pub fn attach(raw: usize) -> Result<Self> {
        let hwnd = HWND(raw as *mut _);
        let mut pid = 0;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        ensure!(
            tid != 0
                && tid == unsafe { GetCurrentThreadId() }
                && pid == unsafe { GetCurrentProcessId() },
            "Expected an owned GUI window",
        );
        ensure!(
            !unsafe { GetWindowSubclass(hwnd, Some(callback), SUBCLASS, None) }.as_bool(),
            "Recycle Bin notifications already registered for this window"
        );
        let state = Rc::new(State {
            dirty: AtomicBool::new(false),
            registration: std::cell::Cell::new(0),
            callback_ref: std::cell::Cell::new(false),
        });
        let data = Rc::into_raw(state.clone()) as usize;
        if !unsafe { SetWindowSubclass(hwnd, Some(callback), SUBCLASS, data) }.as_bool() {
            unsafe { drop(Rc::from_raw(data as *const State)) };
            anyhow::bail!("Could not watch Recycle Bin updates");
        }
        state.callback_ref.set(true);
        let watch = Self { hwnd, state };
        let pidl = unsafe { SHGetKnownFolderIDList(&FOLDERID_RecycleBinFolder, 0, None) }?;
        ensure!(!pidl.is_null(), "Missing Recycle Bin namespace");
        let entry = SHChangeNotifyEntry {
            pidl,
            fRecursive: BOOL(1),
        };
        let registration = unsafe {
            // Invalidation only. Rebind/validation always use the sandboxable
            // separate Shell reader, not data from the notification.
            let id = SHChangeNotifyRegister(
                hwnd,
                SHCNRF_ShellLevel | SHCNRF_NewDelivery,
                SHCNE_DISKEVENTS.0.cast_signed(),
                CHANGED,
                1,
                &entry,
            );
            CoTaskMemFree(Some(pidl.cast()));
            id
        };
        ensure!(registration != 0, "Could not register Recycle Bin changes");
        watch.state.registration.set(registration);
        Ok(watch)
    }

    pub fn take_change(&self) -> bool {
        self.state.dirty.swap(false, Ordering::Relaxed)
    }
}

fn deregister(state: &State) {
    let id = state.registration.replace(0);
    if id != 0 {
        let _ = unsafe { SHChangeNotifyDeregister(id) };
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        deregister(&self.state);
        if self.state.callback_ref.get()
            && unsafe { RemoveWindowSubclass(self.hwnd, Some(callback), SUBCLASS) }.as_bool()
        {
            self.state.callback_ref.set(false);
            // Drop the callback's one reference; the Watch retains its own.
            unsafe { drop(Rc::from_raw(Rc::as_ptr(&self.state))) };
        }
    }
}

unsafe extern "system" fn callback(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let state = unsafe { &*(data as *const State) };
    if message == CHANGED && state.registration.get() != 0 {
        let lock =
            unsafe { SHChangeNotification_Lock(HANDLE(w.0 as *mut _), l.0 as u32, None, None) };
        if !lock.is_invalid() {
            let _ = unsafe { SHChangeNotification_Unlock(lock) };
            state.dirty.store(true, Ordering::Relaxed);
        }
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        deregister(state);
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(callback), SUBCLASS) };
        if state.callback_ref.replace(false) {
            unsafe { drop(Rc::from_raw(data as *const State)) };
        }
    }
    unsafe { DefSubclassProc(hwnd, message, w, l) }
}
