use std::cell::Cell;

use anyhow::Context;

use super::target::PurgeTarget;
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_POINTER, S_OK},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::Shell::{
            COPYENGINE_S_DONT_PROCESS_CHILDREN, COPYENGINE_S_NOT_HANDLED, FOF_NO_UI, FileOperation,
            IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
            IShellItem,
        },
    },
    core::{ComObject, Error, HRESULT, Ref, Result, implement},
};

#[implement(IFileOperationProgressSink)]
struct DeleteSink {
    target: PurgeTarget,
    evidence: Cell<Evidence>,
    finish_result: Cell<Option<HRESULT>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Evidence {
    Pending,
    RootVerified,
    Delegated,
    Completed(HRESULT),
    Invalid(&'static str),
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for DeleteSink_Impl {
    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, result: HRESULT) -> Result<()> {
        self.finish_result.set(Some(result));
        Ok(())
    }
    fn PreRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, _: u32, item: Ref<'_, IShellItem>) -> Result<()> {
        let Some(item) = item.as_ref() else {
            self.evidence.set(Evidence::Invalid("missing delete item"));
            return Err(Error::from_hresult(E_POINTER));
        };
        let is_root = match self.target.is_root_callback(item) {
            Ok(is_root) => is_root,
            Err(error) => {
                self.evidence
                    .set(Evidence::Invalid("invalid callback scope"));
                return Err(Error::new(E_FAIL, error.to_string()));
            }
        };
        match (self.evidence.get(), is_root) {
            (Evidence::Pending, true) => {
                if let Err(error) = self.target.verify_item(item) {
                    self.evidence
                        .set(Evidence::Invalid("root verification failed"));
                    return Err(Error::new(E_FAIL, error.to_string()));
                }
                self.evidence.set(Evidence::RootVerified);
                Ok(())
            }
            (Evidence::RootVerified | Evidence::Delegated, false) => {
                if let Err(error) = self.target.verify_descendant(item) {
                    self.evidence
                        .set(Evidence::Invalid("descendant verification failed"));
                    return Err(Error::new(E_FAIL, error.to_string()));
                }
                Ok(())
            }
            _ => {
                self.evidence
                    .set(Evidence::Invalid("unexpected delete pre-callback"));
                Err(Error::from_hresult(E_FAIL))
            }
        }
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        item: Ref<'_, IShellItem>,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> Result<()> {
        let Some(item) = item.as_ref() else {
            self.evidence.set(Evidence::Invalid("missing delete item"));
            return Err(Error::from_hresult(E_POINTER));
        };
        let is_root = match self.target.is_root_callback(item) {
            Ok(is_root) => is_root,
            Err(error) => {
                self.evidence
                    .set(Evidence::Invalid("invalid callback scope"));
                return Err(Error::new(E_FAIL, error.to_string()));
            }
        };
        let evidence = self.evidence.get();
        if is_root && evidence == Evidence::RootVerified {
            self.evidence.set(if result == COPYENGINE_S_NOT_HANDLED {
                Evidence::Delegated
            } else {
                Evidence::Completed(result)
            });
        } else if is_root
            || !matches!(evidence, Evidence::RootVerified | Evidence::Delegated)
            || !matches!(
                result,
                S_OK | COPYENGINE_S_DONT_PROCESS_CHILDREN | COPYENGINE_S_NOT_HANDLED
            )
        {
            self.evidence
                .set(Evidence::Invalid("unexpected delete post-callback"));
        }
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &windows::core::PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &windows::core::PCWSTR,
        _: &windows::core::PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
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

pub(super) fn delete(item: &IShellItem, target: &PurgeTarget) -> anyhow::Result<()> {
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)? };
    // Suppress UI only after the caller has approved this exact target.
    unsafe { operation.SetOperationFlags(FOF_NO_UI)? };
    let sink = ComObject::new(DeleteSink {
        target: target.clone(),
        evidence: Cell::new(Evidence::Pending),
        finish_result: Cell::new(None),
    });
    let interface: IFileOperationProgressSink = sink.to_interface();
    let cookie = unsafe { operation.Advise(&interface)? };
    let queued = unsafe { operation.DeleteItem(item, None::<&IFileOperationProgressSink>) };
    let performed = queued.and_then(|()| unsafe { operation.PerformOperations() });
    let aborted = unsafe { operation.GetAnyOperationsAborted() };
    let unadvised = unsafe { operation.Unadvise(cookie) };
    performed.context("Shell deletion operation failed")?;
    let aborted = aborted.context("Failed to inspect Shell deletion abort status")?;
    unadvised.context("Failed to unregister Shell deletion sink")?;
    anyhow::ensure!(
        !aborted.as_bool(),
        "Shell aborted the approved recycle-bin deletion"
    );
    anyhow::ensure!(
        sink.finish_result.get() == Some(S_OK),
        "Shell did not finish the deletion successfully: {:?}",
        sink.finish_result.get()
    );
    anyhow::ensure!(
        matches!(
            sink.evidence.get(),
            Evidence::Completed(S_OK | COPYENGINE_S_DONT_PROCESS_CHILDREN) | Evidence::Delegated
        ),
        "Shell did not prove completion or delegation of exactly one verified deletion: {:?}",
        sink.evidence.get()
    );
    Ok(())
}
