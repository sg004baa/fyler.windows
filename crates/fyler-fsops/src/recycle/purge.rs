//! Exact, approval-bound purge operations for Recycle Bin entries.

mod native;
mod target;

pub use target::PurgeTarget;

/// The observed result of attempting an approved purge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PurgeOutcome {
    Purged,
    Missing,
    Rejected(String),
    Unknown(String),
}

/// Purge one previously approved target and report only observed outcomes.
pub fn purge_approved(target: &PurgeTarget) -> PurgeOutcome {
    let _apartment = match crate::openwith::ComApartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => return PurgeOutcome::Rejected(error.to_string()),
    };

    let item = match target.rebind() {
        Ok(Some(item)) => item,
        Ok(None) => return PurgeOutcome::Missing,
        Err(error) => return PurgeOutcome::Rejected(error.to_string()),
    };

    if let Err(error) = native::delete(&item, target) {
        return PurgeOutcome::Unknown(error.to_string());
    }

    match target.confirm_removed() {
        Ok(()) => PurgeOutcome::Purged,
        Err(error) => PurgeOutcome::Unknown(error.to_string()),
    }
}

/// Preview one exact extant Shell entry in the isolated decoder process.
pub fn preview_approved(
    target: &PurgeTarget,
    page: u32,
    rotation: u8,
) -> anyhow::Result<crate::preview::Document> {
    let _apartment = crate::openwith::ComApartment::initialize()?;
    target.preview(page, rotation)
}

/// Unlike Undo's path-based lookup, restoration from the bin always binds
/// the specific Shell row. Never fall back to another deletion of that name.
pub fn restore_approved(target: &PurgeTarget) -> RestoreOutcome {
    let _apartment = match crate::openwith::ComApartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => return RestoreOutcome::Rejected(error.to_string()),
    };
    let item = match target.rebind() {
        Ok(Some(item)) => item,
        Ok(None) => return RestoreOutcome::Missing,
        Err(error) => return RestoreOutcome::Rejected(error.to_string()),
    };
    let _parent = match target.pin_restore_parent() {
        Ok(pin) => pin,
        Err(error) => return before_restore_failed(error),
    };
    let prepared = match native::prepare_restore(&item, target) {
        Ok(operation) => operation,
        Err(error) => return before_restore_failed(error),
    };
    if let Err(error) = target
        .verify_item(&item)
        .and_then(|()| target.restore_destination())
    {
        return before_restore_failed(error);
    }
    let exact = target.capture_restore_evidence().ok();
    match native::perform_restore(prepared).and_then(|()| target.confirm_restored()) {
        Ok(()) => match exact.filter(|evidence| evidence.validate().is_ok()) {
            Some(evidence) => RestoreOutcome::RestoredWithEvidence(Box::new(evidence)),
            None => RestoreOutcome::Restored,
        },
        Err(error) => RestoreOutcome::Unknown(error.to_string()),
    }
}

fn before_restore_failed(error: anyhow::Error) -> RestoreOutcome {
    if error.is::<target::RestoreSkip>() {
        RestoreOutcome::Skipped(error.to_string())
    } else {
        RestoreOutcome::Rejected(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    Restored,
    RestoredWithEvidence(Box<super::restore_evidence::RestoreEvidence>),
    Missing,
    Skipped(String),
    Rejected(String),
    Unknown(String),
}
