//! Opt-in while-running fallback. Only one action, never a general key feed.
#[derive(Default)]
struct Press {
    down: bool,
    claimed: bool,
}

impl Press {
    fn update(&mut self, pressed: bool, exact: bool, submit: impl FnOnce() -> bool) -> bool {
        if !pressed {
            let claimed = self.claimed;
            *self = Self::default();
            return claimed;
        }
        if !self.down {
            self.down = true;
            self.claimed = exact && submit();
        }
        self.claimed
    }
}

#[cfg(windows)]
mod native {
    use super::Press;
    use std::cell::RefCell;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::{thread, time::Duration};

    use anyhow::Context;
    use windows::Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::{
                CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN,
                LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, MSG, PM_NOREMOVE, PeekMessageW,
                PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
                WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    };

    struct Active {
        live: Arc<AtomicBool>,
        press: Press,
        submit: Box<dyn FnMut() -> bool>,
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    }

    /// Dropping immediately disarms new presses and ends the process-local hook.
    /// Does not create registry state, elevated work or a keyboard event log.
    pub struct RunningWinE {
        live: Arc<AtomicBool>,
        thread: u32,
    }

    impl RunningWinE {
        pub fn start(submit: impl FnMut() -> bool + Send + 'static) -> anyhow::Result<Self> {
            let live = Arc::new(AtomicBool::new(true));
            let owned = live.clone();
            let (tx, rx) = mpsc::sync_channel(0);
            thread::Builder::new()
                .name("fyler-win-e".into())
                .spawn(move || {
                    let mut message = MSG::default();
                    // Ensure the thread queue exists before publishing its ID.
                    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
                    ACTIVE.with(|slot| {
                        *slot.borrow_mut() = Some(Active {
                            live: owned,
                            // A physically held key started before this registration;
                            // do not newly bind a repeat during window/idle handoff.
                            press: Press {
                                down: unsafe { GetAsyncKeyState(i32::from(b'E')) } < 0,
                                claimed: false,
                            },
                            submit: Box::new(submit),
                        })
                    });
                    let installation =
                        unsafe { GetModuleHandleW(None) }.and_then(|module| unsafe {
                            SetWindowsHookExW(
                                WH_KEYBOARD_LL,
                                Some(callback),
                                Some(module.into()),
                                0,
                            )
                        });
                    let hook = match installation {
                        Ok(hook) => hook,
                        Err(error) => {
                            let _ = tx.send(Err(error));
                            return;
                        }
                    };
                    if tx.send(Ok(unsafe { GetCurrentThreadId() })).is_ok() {
                        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}
                    }
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                })?;
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(result) => Ok(Self {
                    live,
                    thread: result.context("Install Win+E hook")?,
                }),
                Err(error) => {
                    live.store(false, Ordering::Release);
                    Err(error).context("Timed out installing Win+E hook")
                }
            }
        }
    }

    impl Drop for RunningWinE {
        fn drop(&mut self) {
            self.live.store(false, Ordering::Release);
            let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }

    unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        let pressed = match w.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if code == HC_ACTION as i32
            && let Some(pressed) = pressed
        {
            let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            if key.vkCode == u32::from(b'E')
                && (key.flags.0 & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED).0) == 0
            {
                let exact = || {
                    pressed
                        && (unsafe { GetAsyncKeyState(i32::from(VK_LWIN.0)) } < 0
                            || unsafe { GetAsyncKeyState(i32::from(VK_RWIN.0)) } < 0)
                        && unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } >= 0
                        && unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } >= 0
                        && unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) } >= 0
                        && (key.flags.0 & LLKHF_ALTDOWN.0) == 0
                };
                let suppress = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ACTIVE
                        .try_with(|slot| {
                            if let Some(state) = slot.borrow_mut().as_mut() {
                                state.press.update(
                                    pressed,
                                    state.live.load(Ordering::Acquire) && exact(),
                                    &mut state.submit,
                                )
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false)
                }))
                .unwrap_or(false);
                if suppress {
                    return LRESULT(1);
                }
            }
        }
        unsafe { CallNextHookEx(None, code, w, l) }
    }
}

#[cfg(windows)]
pub use native::RunningWinE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_only_one_accepted_exact_press_and_its_release() {
        let mut key = Press::default();
        assert!(key.update(true, true, || true));
        assert!(key.update(true, false, || panic!("repeat not dispatched")));
        assert!(key.update(false, false, || panic!("release not dispatched")));
        assert!(!key.update(true, false, || panic!("other chord not dispatched")));
        assert!(!key.update(true, true, || panic!("cannot capture a press midway")));
        assert!(!key.update(false, false, || unreachable!()));
        assert!(!key.update(true, true, || false)); // busy / no consumer: untouched
        assert!(!key.update(false, true, || unreachable!()));
        assert!(key.update(true, true, || true));
    }
}
