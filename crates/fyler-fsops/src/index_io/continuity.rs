//! Process-local invalidation for notifications outside a watched directory.
//! No persisted revision, resume or media event proves missing changes safe.
use std::sync::atomic::{AtomicU64, Ordering};

static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

pub fn note_discontinuity() {
    REVISION.fetch_add(1, Ordering::AcqRel);
}

#[cfg(windows)]
pub use win::PowerNotifications;

#[cfg(windows)]
mod win {
    use std::{ffi::c_void, ptr::null_mut};
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, HANDLE},
        System::Power::{
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
            PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
        },
        UI::WindowsAndMessaging::{
            DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
        },
    };

    pub struct PowerNotifications {
        handle: HPOWERNOTIFY,
        // Keep the recipient pinned through unregistration; the callback
        // itself only uses a process-lifetime static and so may race teardown.
        _parameters: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    }

    unsafe extern "system" fn power(
        _context: *const c_void,
        event: u32,
        _unused: *const c_void,
    ) -> u32 {
        if matches!(
            event,
            PBT_APMSUSPEND | PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC
        ) {
            super::note_discontinuity();
        }
        0
    }

    impl PowerNotifications {
        pub fn register() -> anyhow::Result<Self> {
            let mut parameters = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(power),
                Context: null_mut(),
            });
            let mut handle = null_mut();
            let result = unsafe {
                PowerRegisterSuspendResumeNotification(
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE((&mut *parameters as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast()),
                    &mut handle,
                )
            };
            anyhow::ensure!(
                result == ERROR_SUCCESS && !handle.is_null(),
                "Windows power notifications unavailable ({})",
                result.0
            );
            Ok(Self {
                handle: HPOWERNOTIFY(handle as isize),
                _parameters: parameters,
            })
        }
    }

    impl Drop for PowerNotifications {
        fn drop(&mut self) {
            // Even an in-flight callback is safe: it never uses context
            // or dereferences any pointer to a retained worker.
            if unsafe { PowerUnregisterSuspendResumeNotification(self.handle) } != ERROR_SUCCESS {
                // Keep a stable recipient if OS unregistration was rejected.
                let _ = Box::into_raw(std::mem::take(&mut self._parameters));
            }
            super::note_discontinuity();
        }
    }
}
