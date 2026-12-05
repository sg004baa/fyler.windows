//! Windows OLE receiver for real files, with an asynchronous approval and result.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Context;
use fyler_core::transfer::DropEffect;
use fyler_core::window::{NativeDropRequest, NativeFileDrop};
use windows::Win32::Foundation::{E_ABORT, HWND, POINT, POINTL, S_OK};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::IDataObjectAsyncCapability;
use windows::core::{Interface, Ref, implement, w};

use crate::clipboard::{decode_hdrop, win};

const CF_HDROP: u16 = 15;

#[derive(Default)]
struct State {
    id: u64,
    offered: DROPEFFECT,
    position: Option<(i32, i32)>,
    ready: Option<NativeDropRequest>,
    pending: Option<Pending>,
}

struct Pending {
    id: u64,
    object: IDataObject,
    asynchronous: IDataObjectAsyncCapability,
    effect: DropEffect,
}

struct Registration {
    hwnd: HWND,
    state: Rc<RefCell<State>>,
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    state: Rc<RefCell<State>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

pub fn attach(
    hwnd: isize,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<Box<dyn NativeFileDrop>> {
    let hwnd = HWND(hwnd as *mut _);
    let state = Rc::new(RefCell::new(State::default()));
    unsafe { OleInitialize(None) }.context("Initialize OLE file drop")?;
    let target: IDropTarget = Target {
        hwnd,
        state: Rc::clone(&state),
        repaint,
    }
    .into();
    if let Err(error) = unsafe { RegisterDragDrop(hwnd, &target) } {
        unsafe { OleUninitialize() };
        return Err(error).context("Register the native drop target");
    }
    Ok(Box::new(Registration { hwnd, state }))
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = unsafe { RevokeDragDrop(self.hwnd) };
        let pending = self.state.borrow_mut().pending.take();
        if let Some(pending) = pending {
            report(pending, false);
        }
        unsafe { OleUninitialize() };
    }
}

impl NativeFileDrop for Registration {
    fn client_position(&self) -> Option<(i32, i32)> {
        self.state.borrow().position
    }

    fn take_request(&mut self) -> Option<NativeDropRequest> {
        let mut state = self.state.borrow_mut();
        let request = state.ready.take();
        if request.is_some() {
            state.position = None;
        }
        request
    }

    fn finish(&mut self, id: u64, success: bool) {
        let pending = {
            let mut state = self.state.borrow_mut();
            if state
                .pending
                .as_ref()
                .is_none_or(|pending| pending.id != id)
            {
                return;
            }
            state.ready = None;
            state.position = None;
            state.pending.take()
        };
        if let Some(pending) = pending {
            report(pending, success);
        }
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
        if self.state.borrow().pending.is_some() {
            *effect = DROPEFFECT_NONE;
            return Ok(());
        }
        let supported = data.as_ref().is_some_and(|object| {
            let files = unsafe { object.QueryGetData(&format(CF_HDROP)) }.is_ok();
            files && async_mode(object).is_some()
        });
        let offered = if supported { *effect } else { DROPEFFECT_NONE };
        let choice = negotiate(offered, keys);
        let position = choice.and_then(|_| client_position(self.hwnd, position));
        let mut state = self.state.borrow_mut();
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
        let mut state = self.state.borrow_mut();
        let choice = negotiate(state.offered, keys);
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
        let mut state = self.state.borrow_mut();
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
            let mut state = self.state.borrow_mut();
            if state.ready.is_none() {
                state.position = None;
            }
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
        let Some(asynchronous) = async_mode(object) else {
            return Ok(());
        };
        let Ok(paths) = files(object) else {
            return Ok(());
        };
        let busy = self.state.borrow().pending.is_some();
        if busy || unsafe { asynchronous.StartOperation(None) }.is_err() {
            return Ok(());
        }
        let mut state = self.state.borrow_mut();
        state.id = state.id.wrapping_add(1);
        let id = state.id;
        state.position = Some(position);
        state.ready = Some(NativeDropRequest {
            id,
            paths,
            effect: choice,
        });
        state.pending = Some(Pending {
            id,
            object: object.clone(),
            asynchronous,
            effect: choice,
        });
        // For an optimized MOVE, the target will move the originals after approval.
        // Returning MOVE here could prompt a conventional source-side deletion.
        if choice == DropEffect::Copy {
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
}
