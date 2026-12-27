//! Windows OLE receiver for managed real-file transfers.

use std::cell::RefCell;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::Context;
use fyler_core::transfer::DropEffect;
use fyler_core::window::{NativeDropRequest, NativeFileDrop};
use windows::Win32::Foundation::{E_ABORT, HANDLE, HWND, POINT, POINTL, S_OK, WAIT_FAILED};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    CoWaitForMultipleHandles, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0,
    TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::Shell::IDataObjectAsyncCapability;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, WM_QUIT,
};
use windows::core::{Interface, Ref, implement, w};

use crate::clipboard::{decode_hdrop, win};

const CF_HDROP: u16 = 15;

#[derive(Default)]
struct State {
    id: u64,
    offered: DROPEFFECT,
    position: Option<(i32, i32)>,
    ready: Option<NativeDropRequest>,
    receipt: Option<(u64, Option<bool>)>,
    closed: bool,
}

struct Inbox {
    state: Mutex<State>,
    wake: OwnedHandle,
}

impl Inbox {
    fn event(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn signal(&self) {
        let _ = unsafe { SetEvent(self.event()) };
    }
}

struct Pending {
    id: u64,
    object: IDataObject,
    asynchronous: IDataObjectAsyncCapability,
    effect: DropEffect,
}

struct Registration {
    inbox: Arc<Inbox>,
    unregistered: mpsc::Receiver<()>,
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    inbox: Arc<Inbox>,
    asynchronous: Rc<RefCell<Option<Pending>>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

pub fn attach(
    hwnd: isize,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<Box<dyn NativeFileDrop>> {
    register(hwnd, repaint, false)
}

/// Replaces GPUI's existing OLE target with the managed file-drop target.
///
/// Call this on the window's owner STA after GPUI registers its target and
/// retain the returned registration until before the HWND is destroyed.
pub fn replace(
    hwnd: isize,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<Box<dyn NativeFileDrop>> {
    register(hwnd, repaint, true)
}

fn register(
    hwnd: isize,
    repaint: Arc<dyn Fn() + Send + Sync>,
    replace_existing: bool,
) -> anyhow::Result<Box<dyn NativeFileDrop>> {
    if replace_existing {
        unsafe { RevokeDragDrop(HWND(hwnd as *mut _)) }
            .context("Revoke GPUI's native drop target")?;
    }
    let wake =
        unsafe { CreateEventW(None, false, false, None) }.context("Create OLE wake event")?;
    let inbox = Arc::new(Inbox {
        state: Mutex::new(State::default()),
        wake: unsafe { OwnedHandle::from_raw_handle(wake.0) },
    });
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (stopped_tx, stopped_rx) = mpsc::sync_channel(1);
    let worker = Arc::clone(&inbox);
    std::thread::Builder::new()
        .name("fyler-drop-sta".into())
        .spawn(move || {
            let result = run_receiver(hwnd, worker, repaint, &started_tx, &stopped_tx);
            if let Err(error) = result {
                let _ = started_tx.send(Err(error));
            }
        })
        .context("Start OLE receiver apartment")?;
    started_rx
        .recv()
        .context("OLE receiver exited at startup")??;
    Ok(Box::new(Registration {
        inbox,
        unregistered: stopped_rx,
    }))
}

struct Ole;

impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn run_receiver(
    hwnd: isize,
    inbox: Arc<Inbox>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    started: &mpsc::SyncSender<anyhow::Result<()>>,
    stopped: &mpsc::SyncSender<()>,
) -> anyhow::Result<()> {
    unsafe { OleInitialize(None) }.context("Initialize OLE receiver apartment")?;
    let _ole = Ole;
    let hwnd = HWND(hwnd as *mut _);
    let asynchronous = Rc::new(RefCell::new(None));
    let target: IDropTarget = Target {
        hwnd,
        inbox: Arc::clone(&inbox),
        asynchronous: Rc::clone(&asynchronous),
        repaint,
    }
    .into();
    unsafe { RegisterDragDrop(hwnd, &target) }.context("Register the native drop target")?;
    if started.send(Ok(())).is_ok() {
        receiver_loop(&inbox, &asynchronous);
    }
    let _ = unsafe { RevokeDragDrop(hwnd) };
    let pending = asynchronous.borrow_mut().take();
    if let Some(pending) = pending {
        report(pending, false);
    }
    let _ = stopped.send(());
    Ok(())
}

fn receiver_loop(inbox: &Inbox, asynchronous: &RefCell<Option<Pending>>) {
    let handles = [inbox.event()];
    let mut message = MSG::default();
    loop {
        let (closed, receipt) = {
            let mut state = inbox.state.lock().unwrap();
            let receipt = state
                .receipt
                .and_then(|(id, result)| result.map(|result| (id, result)));
            if receipt.is_some() {
                state.receipt = None;
            }
            (state.closed, receipt)
        };
        if let Some((id, success)) = receipt {
            let pending = asynchronous.borrow_mut().take();
            if let Some(pending) = pending {
                debug_assert_eq!(id, pending.id);
                report(pending, success);
            }
        }
        if closed {
            return;
        }
        if unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        } == WAIT_FAILED
        {
            return;
        }
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                return;
            }
            unsafe { DispatchMessageW(&message) };
        }
    }
}

fn wait_for_copy(inbox: &Inbox, id: u64) -> windows::core::Result<bool> {
    loop {
        {
            let mut state = inbox.state.lock().unwrap();
            if let Some((receipt, Some(success))) = state.receipt {
                debug_assert_eq!(receipt, id);
                state.receipt = None;
                return Ok(success);
            }
            if state.closed {
                return Ok(false);
            }
        }
        // This is the receiver STA, not the GPUI thread. Its COM wait can
        // dispatch incoming calls while GPUI runs the approval and job UI.
        unsafe { CoWaitForMultipleHandles(0, INFINITE, &[inbox.event()]) }?;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.inbox.state.lock().unwrap().closed = true;
        self.inbox.signal();
        // A foreign data object's callback can stall its apartment. Never
        // let it indefinitely block the window's shutdown.
        let _ = self.unregistered.recv_timeout(Duration::from_millis(100));
    }
}

impl NativeFileDrop for Registration {
    fn client_position(&self) -> Option<(i32, i32)> {
        self.inbox.state.lock().unwrap().position
    }

    fn take_request(&mut self) -> Option<NativeDropRequest> {
        let mut state = self.inbox.state.lock().unwrap();
        let request = state.ready.take();
        if request.is_some() {
            state.position = None;
        }
        request
    }

    fn finish(&mut self, id: u64, success: bool) {
        let mut state = self.inbox.state.lock().unwrap();
        if state.receipt != Some((id, None)) {
            return;
        }
        state.ready = None;
        state.position = None;
        state.receipt = Some((id, Some(success)));
        drop(state);
        self.inbox.signal();
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        position: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let Some(effect) = (unsafe { effect.as_mut() }) else {
            return Ok(());
        };
        {
            let state = self.inbox.state.lock().unwrap();
            if state.closed || state.receipt.is_some() {
                *effect = DROPEFFECT_NONE;
                return Ok(());
            }
        }
        let offered = data.as_ref().map_or(DROPEFFECT_NONE, |object| {
            if unsafe { object.QueryGetData(&format(CF_HDROP)) }.is_err() {
                DROPEFFECT_NONE
            } else if async_mode(object).is_some() {
                *effect
            } else {
                synchronous_offer(*effect)
            }
        });
        let choice = negotiate(offered, keys);
        let position = choice.and_then(|_| client_position(self.hwnd, position));
        let mut state = self.inbox.state.lock().unwrap();
        if state.closed || state.receipt.is_some() {
            *effect = DROPEFFECT_NONE;
            return Ok(());
        }
        state.offered = offered;
        state.position = position;
        drop(state);
        *effect = choice.map_or(DROPEFFECT_NONE, native_effect);
        (self.repaint)();
        Ok(())
    }

    fn DragOver(
        &self,
        keys: MODIFIERKEYS_FLAGS,
        position: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let mut state = self.inbox.state.lock().unwrap();
        let choice = if state.closed || state.receipt.is_some() {
            None
        } else {
            negotiate(state.offered, keys)
        };
        if state.ready.is_none() {
            state.position = choice.and_then(|_| client_position(self.hwnd, position));
        }
        if let Some(effect) = unsafe { effect.as_mut() } {
            *effect = choice.map_or(DROPEFFECT_NONE, native_effect);
        }
        drop(state);
        (self.repaint)();
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        let mut state = self.inbox.state.lock().unwrap();
        state.offered = DROPEFFECT_NONE;
        if state.ready.is_none() {
            state.position = None;
        }
        drop(state);
        (self.repaint)();
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        position: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let Some(effect) = (unsafe { effect.as_mut() }) else {
            return Ok(());
        };
        let offered = {
            let mut state = self.inbox.state.lock().unwrap();
            if state.closed || state.receipt.is_some() {
                *effect = DROPEFFECT_NONE;
                return Ok(());
            }
            state.position = None;
            std::mem::replace(&mut state.offered, DROPEFFECT_NONE)
        };
        *effect = DROPEFFECT_NONE;
        (self.repaint)();
        let Some(choice) = negotiate(offered, keys) else {
            return Ok(());
        };
        let Some(position) = client_position(self.hwnd, position) else {
            return Ok(());
        };
        let Some(object) = data.as_ref() else {
            return Ok(());
        };
        let asynchronous = async_mode(object);
        if asynchronous.is_none() && choice != DropEffect::Copy {
            return Ok(());
        }
        let Ok(paths) = files(object) else {
            return Ok(());
        };
        let id = {
            let mut state = self.inbox.state.lock().unwrap();
            if state.closed || state.receipt.is_some() {
                return Ok(());
            }
            // Receipts are routed through a shared GUI event channel. Never
            // acknowledge another window's request on an equal local counter.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            state.id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            state.receipt = Some((state.id, None));
            state.id
        };
        let is_async = asynchronous.is_some();
        if let Some(asynchronous) = asynchronous {
            if unsafe { asynchronous.StartOperation(None) }.is_err() {
                self.inbox.state.lock().unwrap().receipt = None;
                return Ok(());
            }
            *self.asynchronous.borrow_mut() = Some(Pending {
                id,
                object: object.clone(),
                asynchronous,
                effect: choice,
            });
        }
        {
            let mut state = self.inbox.state.lock().unwrap();
            if state.closed {
                return Ok(());
            }
            state.position = Some(position);
            state.ready = Some(NativeDropRequest {
                id,
                position,
                paths,
                effect: choice,
            });
        }
        (self.repaint)();
        if is_async {
            // An optimized MOVE is carried out by the Host. Returning MOVE
            // here could ask a conventional source to delete the originals.
            if choice == DropEffect::Copy {
                *effect = DROPEFFECT_COPY;
            }
        } else if wait_for_copy(&self.inbox, id)? {
            *effect = DROPEFFECT_COPY;
        }
        Ok(())
    }
}

fn client_position(hwnd: HWND, screen: &POINTL) -> Option<(i32, i32)> {
    let mut point = POINT {
        x: screen.x,
        y: screen.y,
    };
    unsafe { ScreenToClient(hwnd, &mut point) }
        .as_bool()
        .then_some((point.x, point.y))
}

fn async_mode(object: &IDataObject) -> Option<IDataObjectAsyncCapability> {
    let asynchronous = object.cast::<IDataObjectAsyncCapability>().ok()?;
    unsafe { asynchronous.GetAsyncMode() }
        .ok()?
        .as_bool()
        .then_some(asynchronous)
}
fn synchronous_offer(offered: DROPEFFECT) -> DROPEFFECT {
    DROPEFFECT(offered.0 & DROPEFFECT_COPY.0)
}

fn negotiate(offered: DROPEFFECT, keys: MODIFIERKEYS_FLAGS) -> Option<DropEffect> {
    let control = keys.contains(MK_CONTROL);
    let shift = keys.contains(MK_SHIFT);
    if control && shift {
        return None;
    }
    if shift || (!control && offered.0 & DROPEFFECT_COPY.0 == 0) {
        (offered.0 & DROPEFFECT_MOVE.0 != 0).then_some(DropEffect::Move)
    } else {
        (offered.0 & DROPEFFECT_COPY.0 != 0).then_some(DropEffect::Copy)
    }
}

fn native_effect(effect: DropEffect) -> DROPEFFECT {
    match effect {
        DropEffect::Copy => DROPEFFECT_COPY,
        DropEffect::Move => DROPEFFECT_MOVE,
    }
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

fn files(object: &IDataObject) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut data = unsafe { object.GetData(&format(CF_HDROP)) }?;
    let result = if data.tymed == TYMED_HGLOBAL.0 as u32 {
        let handle = unsafe { data.u.hGlobal };
        if unsafe { windows::Win32::System::Memory::GlobalSize(handle) } > 1024 * 1024 {
            Err(anyhow::anyhow!("The file-drop selection exceeds 1 MiB"))
        } else {
            unsafe { win::read_hglobal_bytes(handle) }.and_then(|bytes| decode_hdrop(&bytes))
        }
    } else {
        Err(anyhow::anyhow!(
            "Windows data object did not supply real files"
        ))
    };
    unsafe { ReleaseStgMedium(&mut data) };
    let paths = result?;
    anyhow::ensure!(
        !paths.is_empty() && paths.iter().all(|path| path.is_absolute()),
        "Invalid drop paths"
    );
    Ok(paths)
}

fn report(pending: Pending, success: bool) {
    let logical = if success {
        native_effect(pending.effect)
    } else {
        DROPEFFECT_NONE
    };
    let performed = if success && pending.effect == DropEffect::Copy {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    };
    set_effect(
        &pending.object,
        unsafe { RegisterClipboardFormatW(w!("Performed DropEffect")) },
        performed,
    );
    set_effect(
        &pending.object,
        unsafe { RegisterClipboardFormatW(w!("Logical Performed DropEffect")) },
        logical,
    );
    let status = if success { S_OK } else { E_ABORT };
    // The performed effect is NONE for an optimized move: the app already moved
    // the originals. The logical effect separately reports MOVE to Explorer.
    let _ = unsafe { pending.asynchronous.EndOperation(status, None, performed.0) };
}

pub(crate) fn set_effect(object: &IDataObject, id: u32, effect: DROPEFFECT) -> bool {
    let Ok(id) = u16::try_from(id) else {
        return false;
    };
    if id == 0 {
        return false;
    }
    let Ok(handle) = win::alloc_hglobal_bytes(&effect.0.to_le_bytes()) else {
        return false;
    };
    let mut data = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: handle },
        ..Default::default()
    };
    if unsafe { object.SetData(&format(id), &data, true) }.is_err() {
        unsafe { ReleaseStgMedium(&mut data) };
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_can_be_released_and_reattached_to_the_same_window() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let window = TestWindow(
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("fyler OLE test"),
                    WINDOW_STYLE::default(),
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        );
        let handler = attach(window.0.0 as isize, Arc::new(|| {})).unwrap();
        assert!(handler.client_position().is_none());
        drop(handler);
        let handler = attach(window.0.0 as isize, Arc::new(|| {})).unwrap();
        assert!(handler.client_position().is_none());
    }

    #[test]
    fn requested_effect_must_be_allowed_by_the_source() {
        assert_eq!(negotiate(DROPEFFECT_COPY, MK_SHIFT), None);
        assert_eq!(negotiate(DROPEFFECT_MOVE, MK_CONTROL), None);
        assert_eq!(
            negotiate(DROPEFFECT_COPY | DROPEFFECT_MOVE, MK_SHIFT),
            Some(DropEffect::Move)
        );
        assert_eq!(
            negotiate(DROPEFFECT_COPY | DROPEFFECT_MOVE, MK_CONTROL),
            Some(DropEffect::Copy)
        );
        assert_eq!(
            negotiate(DROPEFFECT_COPY | DROPEFFECT_MOVE, MK_SHIFT | MK_CONTROL),
            None
        );
    }

    #[test]
    fn synchronous_drop_only_negotiates_copy() {
        let offered = synchronous_offer(DROPEFFECT_COPY | DROPEFFECT_MOVE);
        assert_eq!(negotiate(offered, MK_CONTROL), Some(DropEffect::Copy));
        assert_eq!(negotiate(offered, MK_SHIFT), None);
        assert_eq!(negotiate(offered, MK_SHIFT | MK_CONTROL), None);
        assert_eq!(
            negotiate(synchronous_offer(DROPEFFECT_MOVE), MK_CONTROL),
            None
        );
    }

    #[test]
    fn synchronous_receipt_survives_receiver_shutdown() {
        for (receipt, expected_copy) in [(Some(true), true), (Some(false), false), (None, false)] {
            let wake = unsafe { CreateEventW(None, false, false, None) }.unwrap();
            let inbox = Arc::new(Inbox {
                state: Mutex::new(State {
                    receipt: Some((1, None)),
                    ..State::default()
                }),
                wake: unsafe { OwnedHandle::from_raw_handle(wake.0) },
            });
            let (unregistered, stopped) = mpsc::channel();
            unregistered.send(()).unwrap();
            let mut registration = Registration {
                inbox: Arc::clone(&inbox),
                unregistered: stopped,
            };
            if let Some(success) = receipt {
                registration.finish(1, success);
            }
            drop(registration);
            assert_eq!(wait_for_copy(&inbox, 1).unwrap(), expected_copy);
        }
    }
}
