//! Isolated ExecuteCommand server for a selected Shell request, not the desktop.
use std::{
    cell::{Cell, RefCell},
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_NOAGGREGATION, E_ACCESSDENIED, E_FAIL, E_INVALIDARG, E_POINTER, POINT,
        },
        System::Com::{
            CLSCTX_LOCAL_SERVER, CoRegisterClassObject, CoRevokeClassObject, CoTaskMemFree,
            IClassFactory, IClassFactory_Impl, REGCLS_SINGLEUSE,
        },
        UI::{
            Shell::{
                IExecuteCommand, IExecuteCommand_Impl, IObjectWithSelection,
                IObjectWithSelection_Impl, IShellItem, IShellItemArray, SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::{
                DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
            },
        },
    },
    core::{BOOL, Error, GUID, IUnknown, Interface, PCWSTR, Ref, implement},
};

pub const CLSID: GUID = GUID::from_u128(0x912227ae_5e13_4fde_94f4_7171fa204104);
pub const CLSID_TEXT: &str = "{912227AE-5E13-4FDE-94F4-7171FA204104}";
const WAIT: Duration = Duration::from_secs(12);
const MAX_SELECTION: u32 = 256;

type Activation = Box<dyn Fn(&[OsString]) -> anyhow::Result<()>>;

struct State {
    identity: crate::host_pipe::Identity,
    finished: Cell<bool>,
    open_paths: Activation,
}

impl State {
    fn verify(&self) -> windows::core::Result<()> {
        self.identity
            .check_com_caller()
            .map_err(|_| Error::from_hresult(E_ACCESSDENIED))
    }
}

#[implement(IClassFactory)]
struct Factory(Rc<State>);

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        value: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if iid.is_null() || value.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { value.write(std::ptr::null_mut()) };
        if outer.as_ref().is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        self.0.verify()?;
        let object: IExecuteCommand = Selection {
            state: Rc::clone(&self.0),
            items: RefCell::new(None),
        }
        .into();
        unsafe { object.query(iid, value).ok() }
    }

    fn LockServer(&self, _: BOOL) -> windows::core::Result<()> {
        // This is a deliberately short-lived invocation server, not an
        // externally pinnable login service.
        self.0.verify()
    }
}

#[implement(IExecuteCommand, IObjectWithSelection)]
struct Selection {
    state: Rc<State>,
    items: RefCell<Option<IShellItemArray>>,
}

impl IObjectWithSelection_Impl for Selection_Impl {
    fn SetSelection(&self, items: Ref<IShellItemArray>) -> windows::core::Result<()> {
        self.state.verify()?;
        let selected = items.as_ref().ok_or(E_POINTER)?.clone();
        *self.items.try_borrow_mut().map_err(|_| E_FAIL)? = Some(selected);
        Ok(())
    }

    fn GetSelection(&self, iid: *const GUID, value: *mut *mut c_void) -> windows::core::Result<()> {
        if iid.is_null() || value.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { value.write(std::ptr::null_mut()) };
        self.state.verify()?;
        let selected = self
            .items
            .try_borrow()
            .map_err(|_| E_FAIL)?
            .clone()
            .ok_or(E_INVALIDARG)?;
        unsafe { selected.query(iid, value).ok() }
    }
}

impl IExecuteCommand_Impl for Selection_Impl {
    fn SetKeyState(&self, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetParameters(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetPosition(&self, _: &POINT) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetShowWindow(&self, _: i32) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetNoShowUI(&self, _: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetDirectory(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn Execute(&self) -> windows::core::Result<()> {
        self.state.verify()?;
        if self.state.finished.replace(true) {
            return Err(E_FAIL.into());
        }
        // Never interpret SetParameters as a command line or use a supplied
        // working directory. Only Explorer's actual selection is eligible.
        let items = self
            .items
            .try_borrow_mut()
            .map_err(|_| E_FAIL)?
            .take()
            .ok_or(E_INVALIDARG)?;
        invoke(&self.state, &items).map_err(|_| E_FAIL.into())
    }
}

fn filesystem_path(item: &IShellItem) -> anyhow::Result<Option<OsString>> {
    let Ok(path) = (unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }) else {
        return Ok(None);
    };
    ensure!(!path.0.is_null(), "Shell path unavailable");
    let units = unsafe { path.as_wide() };
    let file = if units.len() <= 32767 {
        Some(OsString::from_wide(units))
    } else {
        None
    };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(file)
}

fn invoke(state: &State, items: &IShellItemArray) -> anyhow::Result<()> {
    let count = unsafe { items.GetCount()? };
    ensure!(
        (1..=MAX_SELECTION).contains(&count),
        "Invalid Shell selection"
    );
    let mut paths = Vec::new();
    let mut virtual_items = Vec::new();
    for index in 0..count {
        let item = unsafe { items.GetItemAt(index)? };
        if let Some(path) = filesystem_path(&item)? {
            paths.push(path);
        } else {
            virtual_items.push(item);
        }
    }
    let opened = if paths.is_empty() {
        Ok(())
    } else {
        (state.open_paths)(&paths)
    };
    let mut delegated = Ok(());
    for item in virtual_items {
        if let Err(error) = crate::explorer_reveal::shell_item(&item) {
            delegated = Err(error);
        }
    }
    opened.and(delegated)
}

struct ClassCookie(u32);

impl Drop for ClassCookie {
    fn drop(&mut self) {
        let _ = unsafe { CoRevokeClassObject(self.0) };
    }
}

/// Runs only when the explicitly registered current-user class is activated.
/// Separate process, one selected invocation, bounded idle lifetime.
pub fn serve_once(
    open_paths: impl Fn(&[OsString]) -> anyhow::Result<()> + 'static,
) -> anyhow::Result<()> {
    ensure!(
        !crate::privilege::is_elevated()?,
        "Shell COM server requires standard user privileges"
    );
    let _apartment = crate::openwith::ComApartment::initialize()?;
    let state = Rc::new(State {
        identity: crate::host_pipe::Identity::process()?,
        finished: Cell::new(false),
        open_paths: Box::new(open_paths),
    });
    let factory: IClassFactory = Factory(Rc::clone(&state)).into();
    let _cookie = ClassCookie(
        unsafe { CoRegisterClassObject(&CLSID, &factory, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE) }
            .context("Register local fyler Shell class")?,
    );
    let deadline = Instant::now() + WAIT;
    let mut message = MSG::default();
    while !state.finished.get() && Instant::now() < deadline {
        if unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                break;
            }
            let _ = unsafe { TranslateMessage(&message) };
            unsafe { DispatchMessageW(&message) };
        } else {
            thread::sleep(Duration::from_millis(8));
        }
    }
    Ok(())
}
